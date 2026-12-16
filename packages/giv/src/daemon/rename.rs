//! Recover workspace attachments after the atomic ref batch commits.
use super::find_ws;
use crate::fs::Shared;
use crate::oid::Oid;
use crate::workspace::{read_optional_json, write_whole, Workspace, WorkspaceMeta};
use std::io;

const JOURNAL: &str = "ref_rename.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct Rename {
    old: String,
    new: String,
    oid: Oid,
    workspaces: Vec<String>,
}

fn finish(shared: &Shared) -> io::Result<()> {
    std::fs::remove_file(shared.state.join(JOURNAL))?;
    crate::store::sync_dir(&shared.state);
    Ok(())
}

fn attach(ws: &Workspace, old: &str, new: &str) -> io::Result<()> {
    let view = ws.view.read().unwrap();
    let mut target = ws.target_ref.write().unwrap();
    if target.as_deref() == Some(new) {
        return Ok(());
    }
    if target.as_deref() != Some(old) {
        return Err(io::Error::other(format!("workspace {} changed during rename", ws.name)));
    }
    let next = Some(new.to_owned());
    ws.save_head(view.base, view.root, view.generation, next.clone())?;
    *target = next;
    Ok(())
}

pub(super) fn recover(shared: &Shared) -> io::Result<()> {
    let Some(intent) = read_optional_json::<Rename>(&shared.state, JOURNAL)? else {
        return Ok(());
    };
    // The old ref disappears only when the complete batch is durable.
    // A pre-publication crash leaves every workspace untouched.
    match (shared.meta.get_ref(&intent.old), shared.meta.get_ref(&intent.new)) {
        (Some(old), _) if old == intent.oid => {}
        (None, Some(new)) if new == intent.oid => {
            for name in &intent.workspaces {
                let ws = find_ws(shared, name)?;
                attach(&ws, &intent.old, &intent.new)?;
            }
        }
        _ => {
            return Err(io::Error::other(
                "refs disagree with pending ref_rename.json; inspect before recovery",
            ))
        }
    }
    finish(shared)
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
    let durable = !workspaces.is_empty();
    if durable {
        let intent = Rename {
            old: old.to_owned(),
            new: new.to_owned(),
            oid,
            workspaces,
        };
        let data = serde_json::to_vec(&intent).map_err(io::Error::other)?;
        write_whole(&shared.state.join(JOURNAL), &data)?;
        guard.rename_pending = true;
    }
    let publication = shared.meta.rename_ref(old, new, force, actor);
    if let Err(error) = &publication {
        if durable
            && error
                .get_ref()
                .is_some_and(|e| e.is::<crate::meta::UncertainPublication>())
        {
            return publication;
        }
    } else {
        for ws in &attached {
            attach(ws, old, new).map_err(|e| {
                io::Error::other(format!(
                    "renamed {old} to {new}, failed to update workspace {}: {e}; restart givd to recover",
                    ws.name
                ))
            })?;
        }
    }
    if durable {
        finish(shared).map_err(|e| {
            io::Error::other(format!(
                "could not finalize rename journal: {e}; restart givd before writing"
            ))
        })?;
        guard.rename_pending = false;
    }
    publication
}
