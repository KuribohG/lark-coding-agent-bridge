//! Recover workspace attachments after the atomic ref batch commits.
use super::find_ws;
use crate::fs::Shared;
use crate::oid::Oid;
use crate::transaction::{self, Decision};
use crate::workspace::{read_optional_json, Workspace, WorkspaceMeta};
use std::io;
use std::sync::atomic::Ordering;

const JOURNAL: &str = "ref_rename.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct Rename {
    old: String,
    new: String,
    oid: Oid,
    workspaces: Vec<String>,
}

// Publication and attachment are separate durability boundaries. Keep this
// write on the explicit transaction path so a failed directory sync leaves
// the rename journal in place for restart recovery.
fn write_attachment(ws: &Workspace, view: &crate::workspace::View, target_ref: Option<String>) -> io::Result<()> {
    if !ws.persist {
        return Ok(());
    }
    let meta = WorkspaceMeta {
        name: ws.name.clone(),
        base: view.base,
        root: view.root,
        generation: view.generation,
        readonly: ws.readonly,
        human: ws.human,
        change_id: ws.change_id.read().unwrap().clone(),
        snapshot_id: ws.snapshot_id.read().unwrap().clone(),
        target_ref,
        token: Some(ws.token.clone()),
        upper_inventory: !ws.readonly,
    };
    let bytes = serde_json::to_vec(&meta).map_err(io::Error::other)?;
    transaction::write_record(&ws.dir.join("meta.json"), &bytes)
}

fn attach(ws: &Workspace, old: &str, new: &str) -> io::Result<()> {
    let view = ws.view.read().unwrap();
    let mut target = ws.target_ref.write().unwrap();
    if target.as_deref() == Some(new) {
        // A previous write may have replaced meta.json before its parent
        // directory sync failed. Persist that directory entry before the
        // caller removes the journal, even when the live value already names
        // the new branch.
        if ws.persist {
            if let Err(error) = transaction::sync_dir(&ws.dir) {
                ws.recovery_required.store(true, Ordering::Release);
                return Err(error);
            }
        }
        return Ok(());
    }
    if target.as_deref() != Some(old) {
        ws.recovery_required.store(true, Ordering::Release);
        return Err(io::Error::other(format!("workspace {} changed during rename", ws.name)));
    }
    let next = Some(new.to_owned());
    if let Err(error) = write_attachment(ws, &view, next.clone()) {
        // atomic_replace happens before the directory sync. If the new
        // attachment is already visible, expose it to concurrent readers,
        // but keep the workspace fenced and the journal present until a
        // retry proves the directory entry durable.
        if read_optional_json::<WorkspaceMeta>(&ws.dir, "meta.json")
            .ok()
            .flatten()
            .is_some_and(|meta| meta.target_ref.as_deref() == Some(new))
        {
            *target = next;
        }
        ws.recovery_required.store(true, Ordering::Release);
        return Err(error);
    }
    *target = next;
    Ok(())
}

pub(super) fn recover(shared: &Shared) -> io::Result<()> {
    let path = shared.state.join(JOURNAL);
    let Some(decision) = transaction::decision::<Rename>(&shared.meta, &path, None)? else {
        return Ok(());
    };
    let intent = match decision {
        Decision::Unpublished => return transaction::remove(&path),
        Decision::Published(intent) => intent,
        // Legacy plans have no receipt. Preserve the older rule only for them.
        Decision::Legacy(intent) => match (shared.meta.get_ref(&intent.old), shared.meta.get_ref(&intent.new)) {
            (Some(old), _) if old == intent.oid => return transaction::remove(&path),
            (None, Some(new)) if new == intent.oid => intent,
            _ => {
                return Err(io::Error::other(
                    "refs disagree with pending ref_rename.json; inspect before recovery",
                ))
            }
        },
    };
    for name in &intent.workspaces {
        let ws = find_ws(shared, name)?;
        attach(&ws, &intent.old, &intent.new)?;
    }
    transaction::remove(&path)
}

pub(super) fn rename(shared: &Shared, old: &str, new: &str, force: bool, actor: &str) -> io::Result<Oid> {
    let mut guard = shared.publication.write().unwrap();
    if guard.rename_pending {
        return Err(io::Error::other(
            "branch rename incomplete; restart givd before writing",
        ));
    }
    let oid = shared
        .meta
        .get_ref(old)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("ref `{old}` not found")))?;
    if old == new {
        return Ok(oid);
    }
    let attached: Vec<_> = shared
        .table
        .read()
        .unwrap()
        .by_slot
        .values()
        .filter(|ws| ws.target_ref.read().unwrap().as_deref() == Some(old))
        .cloned()
        .collect();
    let fence_attached = || {
        for ws in &attached {
            ws.recovery_required.store(true, Ordering::Release);
        }
    };
    let mut workspaces = Vec::new();
    for ws in &attached {
        ws.check_recovery()?;
        if ws.dir.join("rebase_state.json").try_exists()? {
            return Err(io::Error::other(format!(
                "finish rebase in {} before renaming {old}",
                ws.name
            )));
        }
        if ws.persist {
            let meta = read_optional_json::<WorkspaceMeta>(&ws.dir, "meta.json")?
                .ok_or_else(|| io::Error::other(format!("missing meta.json for {}", ws.name)))?;
            if meta.name != ws.name || meta.target_ref.as_deref() != Some(old) {
                return Err(io::Error::other(format!("inconsistent attachment for {}", ws.name)));
            }
            workspaces.push(ws.name.clone());
        }
    }
    let path = shared.state.join(JOURNAL);
    // Only a new record left by this attempt can require recovery. A
    // pre-existing obstruction must not disable writes after it is removed.
    if path.try_exists()? {
        return Err(io::Error::other(format!(
            "rename journal already exists: {}",
            path.display()
        )));
    }
    let receipt = if workspaces.is_empty() {
        None
    } else {
        let intent = Rename {
            old: old.to_owned(),
            new: new.to_owned(),
            oid,
            workspaces,
        };
        let proof = match transaction::prepare(&path, None, &intent) {
            Ok(proof) => proof,
            Err(error) => {
                if path.try_exists().unwrap_or(true) {
                    guard.rename_pending = true;
                    fence_attached();
                }
                return Err(error);
            }
        };
        guard.rename_pending = true;
        Some(proof)
    };
    let publication = shared.meta.rename_ref(old, new, force, actor, receipt.as_ref());
    if let Err(error) = &publication {
        if transaction::uncertain(error) {
            fence_attached();
            return publication;
        }
    } else {
        for ws in &attached {
            if let Err(error) = attach(ws, old, new) {
                fence_attached();
                return Err(io::Error::other(format!(
                    "renamed {old} to {new}, failed to update workspace {}: {error}; restart givd to recover",
                    ws.name,
                )));
            }
        }
    }
    if let Some(proof) = receipt {
        if let Err(error) = transaction::remove(&path) {
            fence_attached();
            return Err(io::Error::other(format!(
                "could not finalize rename journal: {error}; restart givd before writing"
            )));
        }
        shared.meta.installed(&proof);
        guard.rename_pending = false;
    }
    publication
}
