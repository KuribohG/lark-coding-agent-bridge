//! Exchange committed Git history between independent daemons through an
//! offline, self-contained GIV repository on a lock-coherent shared filesystem.

use super::{bad, find_ws, flag, req_str, sanitize_author};
use crate::fs::Shared;
use crate::merge;
use crate::meta::{now_unix, MetaStore, RepoConfig};
use crate::oid::{ObjKind, Oid};
use crate::store::{CommitObj, EntryKind, ObjectStore};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io;

// Postorder is important: a retry after an interrupted transfer may see
// unpublished objects. A parent must never precede its dependencies.
fn transfer(src: &ObjectStore, dst: &ObjectStore, head: Oid) -> io::Result<u64> {
    let mut stack = vec![(head, ObjKind::Commit, false)];
    let mut seen = HashSet::new();
    let mut copied = 0;
    while let Some((oid, kind, expanded)) = stack.pop() {
        if !expanded {
            if !seen.insert((oid, kind)) {
                continue;
            }
            if dst.has_object(&oid)? {
                if dst.object_header(&oid)?.0 != kind {
                    return Err(bad(format!("unexpected object type for {oid}")));
                }
                continue;
            }
            if kind == ObjKind::Commit {
                let commit = src.read_commit(&oid)?;
                stack.push((oid, kind, true));
                stack.push((commit.tree, ObjKind::Tree, false));
                stack.extend(commit.parents.into_iter().map(|id| (id, ObjKind::Commit, false)));
                continue;
            }
            if kind == ObjKind::Tree {
                stack.push((oid, kind, true));
                for (entry, child) in src.read_raw_tree_entries(&oid)? {
                    match entry {
                        EntryKind::Module => continue,
                        EntryKind::Dir => stack.push((child, ObjKind::Tree, false)),
                        _ => stack.push((child, ObjKind::Blob, false)),
                    }
                }
                continue;
            }
        }
        if kind == ObjKind::Blob && dst.import_blocks(src, &oid)? {
            copied += 1;
            continue;
        }
        let (actual, bytes) = src.read_raw(&oid)?;
        if actual != kind || Oid::hash_git_object(kind, &bytes) != oid {
            return Err(bad(format!("invalid source object {oid}")));
        }
        dst.put_object_with_oid(kind, oid, &bytes)?;
        copied += 1;
    }
    Ok(copied)
}

fn reconcile(store: &ObjectStore, tip: Oid, head: Oid, push: bool, auto: bool) -> io::Result<Oid> {
    // A pair of negative ancestry queries can walk all the way back to
    // the root on every diverged push. Paint the DAG only once instead.
    let bases = merge::merge_bases(store, &tip, &head)?;
    let [base] = bases.as_slice() else {
        return Err(bad("share requires exactly one common merge base"));
    };
    if *base == tip {
        return Ok(head);
    }
    if !push {
        return Err(bad("shared branch was rewound or replaced; tracking ref unchanged"));
    }
    if *base == head {
        return Ok(tip);
    }
    if !auto {
        return Err(bad(
            "shared history diverged; pull and merge, or explicitly use --auto-merge",
        ));
    }
    let (tree, _) = merge::merge_disjoint(
        store,
        store.commit_tree(base)?,
        store.commit_tree(&head)?,
        store.commit_tree(&tip)?,
    )?;
    let author = sanitize_author("giv-share <share@giv.local>", now_unix());
    store.write_commit(&CommitObj {
        tree,
        parents: vec![tip, head],
        committer: author.clone(),
        author,
        message: format!("Merge {head} into shared history\n"),
        extra_headers: Vec::new(),
    })
}

pub(super) fn exchange(shared: &Shared, req: &Value, push: bool) -> io::Result<Value> {
    let auto = flag(req, "auto_merge");
    if !push && auto {
        return Err(bad("--auto-merge applies only to push"));
    }
    let branch = req_str(req, "branch")?;
    let remote_ref = format!("refs/heads/{branch}");
    if branch.starts_with('-')
        || branch.starts_with("refs/")
        || gix::validate::reference::branch_name(remote_ref.as_str().into()).is_err()
    {
        return Err(bad("expected a short Git branch name"));
    }
    let path = fs::canonicalize(req_str(req, "store")?)?;
    if path == fs::canonicalize(&shared.repo_dir)? || !path.join("objects").is_dir() || !path.join("meta").is_dir() {
        return Err(bad("share requires a separate initialized GIV repository"));
    }
    let cfg: RepoConfig = serde_json::from_slice(&fs::read(path.join("config.json"))?).map_err(io::Error::other)?;
    if cfg.base_git_dir.is_some() || cfg.format_version != 1 {
        return Err(bad("initialize a self-contained shared store with giv init --copy"));
    }
    // Queue short-lived peers, then take the normal non-blocking writer lock.
    // Never wait indefinitely behind a long-lived writable daemon.
    let queue = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.join(".giv-share.lock"))?;
    crate::sys::lock_exclusive(&queue)?;
    let remote = ObjectStore::open(&path.join("objects"), None)?;
    let meta = MetaStore::open(&path)?;
    let workspace = if push {
        Some(find_ws(shared, req_str(req, "name")?)?)
    } else {
        None
    };
    let _import = shared.store.begin_import();
    let guard = workspace.as_ref().map(|ws| ws.commit_lock.lock().unwrap());
    let (src, dst, target, name, head) = if let Some(ws) = &workspace {
        ws.check_recovery()?;
        let head = ws.view.read().unwrap().base;
        (&shared.store, &remote, &meta, remote_ref, head)
    } else {
        let head = meta
            .get_ref(&remote_ref)
            .ok_or_else(|| bad("shared branch does not exist"))?;
        (
            &remote,
            &shared.store,
            &shared.meta,
            format!("refs/remotes/shared/{branch}"),
            head,
        )
    };
    drop(guard);
    let old = target.get_ref(&name);
    let copied = transfer(src, dst, head)?;
    let tip = match old {
        Some(before) => reconcile(dst, before, head, push, auto)?,
        None => head,
    };
    dst.sync_slab()?;
    let details = json!({"source": head});
    match old {
        Some(before) if before == tip => {}
        Some(before) => {
            target.set_ref_cas(&name, Some(before), tip, "giv-share", "share", details)?;
        }
        None => {
            target.create_ref(&name, tip, "giv-share", details)?;
        }
    }
    Ok(
        json!({"ref": name, "before": old, "source": head, "tip": tip, "objects_copied": copied,
        "merged": tip != head && Some(tip) != old, "updated": Some(tip) != old}),
    )
}
