//! Install worktree edits, the index and operation state under one workspace gate.
use super::*;
use crate::workspace::{ConflictEntry, View};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct CherryPickState {
    pub oid: Oid,
    pub label: String,
    pub author: String,
    pub message: String,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) enum Operation {
    #[default]
    Keep,
    Merge {
        oid: Oid,
        label: String,
    },
    CherryPick(CherryPickState),
    Rebase(RebaseState),
    Clear,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct OverlayPlan {
    pub files: Vec<OverlayOp<Oid>>,
    pub index: Option<BTreeMap<String, StagedEntry>>,
    pub conflicts: Option<BTreeMap<String, ConflictEntry>>,
    pub operation: Operation,
    pub pop: Option<String>,
    // FUSE writes can race planning outside the exclusive gate. Only the
    // original execution checks this process-local counter, never replay.
    #[serde(skip)]
    epoch: Option<u64>,
    #[serde(skip)]
    pub protect_untracked: bool,
}

impl OverlayPlan {
    pub(crate) fn start(ws: &Workspace) -> Self {
        Self {
            epoch: Some(ws.dirty_epoch.load(Ordering::Relaxed)),
            ..Default::default()
        }
    }

    pub(crate) fn add(&mut self, store: &ObjectStore, op: OverlayOp) -> io::Result<()> {
        self.files.push(match op {
            OverlayOp::Write { path, kind, data } => OverlayOp::Write {
                path,
                kind,
                data: store.write_blob(&data)?,
            },
            OverlayOp::Delete { path } => OverlayOp::Delete { path },
            OverlayOp::RevertToLower { path } => OverlayOp::RevertToLower { path },
        });
        Ok(())
    }

    pub(super) fn materialize(&self, store: &ObjectStore) -> io::Result<Vec<OverlayOp>> {
        // A file becoming a directory must be unlinked before its children
        // can be created, regardless of snapshot or tree iteration order.
        let mut files = Vec::with_capacity(self.files.len());
        for op in &self.files {
            match op {
                OverlayOp::Write { path, kind, data } => {
                    let bytes = store.blob(data)?;
                    if !matches!(kind, EntryKind::File | EntryKind::Exec | EntryKind::Link)
                        || (*kind == EntryKind::Link && (bytes.is_empty() || bytes.contains(&0)))
                    {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid overlay file"));
                    }
                    files.push(OverlayOp::Write {
                        path: path.clone(),
                        kind: *kind,
                        data: bytes.to_vec(),
                    });
                }
                OverlayOp::Delete { path } => files.push(OverlayOp::Delete { path: path.clone() }),
                OverlayOp::RevertToLower { path } => files.push(OverlayOp::RevertToLower { path: path.clone() }),
            }
        }
        // Remove children before revealing a lower file at their parent.
        files.sort_by_key(|op| match op {
            OverlayOp::Write { .. } => std::cmp::Reverse(0),
            OverlayOp::Delete { path } | OverlayOp::RevertToLower { path } => std::cmp::Reverse(path.len()),
        });
        Ok(files)
    }

    pub(super) fn preflight(&self, store: &ObjectStore, ws: &Workspace, view: &View, root: &Oid) -> io::Result<()> {
        if self.epoch.is_some_and(|n| n != ws.dirty_epoch.load(Ordering::Relaxed)) {
            return Err(io::Error::other("workspace changed while preparing edits, retry"));
        }
        ws.check_writeback(false)?;
        validate_white_log(ws)?;
        let writes: HashSet<&[u8]> = self
            .files
            .iter()
            .filter_map(|op| match op {
                OverlayOp::Write { path, .. } => Some(path.as_slice()),
                _ => None,
            })
            .collect();
        let removes: HashSet<&[u8]> = self
            .files
            .iter()
            .filter_map(|op| match op {
                OverlayOp::Delete { path } | OverlayOp::RevertToLower { path } => Some(path.as_slice()),
                OverlayOp::Write { .. } => None,
            })
            .collect();
        for op in &self.files {
            let path = match op {
                OverlayOp::Write { path, .. } | OverlayOp::Delete { path } | OverlayOp::RevertToLower { path } => path,
            };
            if path.contains(&0)
                || path
                    .split(|b| *b == b'/')
                    .any(|c| c.is_empty() || c == b"." || c == b"..")
            {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid overlay path"));
            }
            if matches!(op, OverlayOp::RevertToLower { .. })
                && view.has_dir(path)
                && matches!(lookup_hit(store, root, path)?, Hit::Entry(low) if !low.kind.is_dir())
            {
                view.replaceable_dirs(path, &removes)?;
            }
            if !matches!(op, OverlayOp::Write { .. }) {
                continue;
            }
            if self.protect_untracked && view.has_upper(path) && lookup_hit(store, &view.root, path)? == Hit::None {
                return Err(io::Error::other(format!(
                    "untracked path would be overwritten: {:?}",
                    String::from_utf8_lossy(path)
                )));
            }
            if view.has_dir(path) {
                view.replaceable_dirs(path, &removes)?;
            }
            let mut parent = split(path).0;
            while !parent.is_empty() {
                if writes.contains(parent)
                    || (view.has_upper(parent) && !view.has_dir(parent) && !removes.contains(parent))
                {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        String::from_utf8_lossy(parent).into_owned(),
                    ));
                }
                parent = split(parent).0;
            }
        }
        Ok(())
    }

    // Called with a store write transaction held until the plan becomes a
    // GC root. The journal contains object IDs, including generated markers.
    pub(crate) fn publish(
        self,
        shared: &Shared,
        ws: &Workspace,
        target: Option<(Oid, Oid)>,
        publish: Option<Publish<'_>>,
    ) -> io::Result<()> {
        shared.store.sync_slab()?;
        let (base, root, mode) = match target {
            Some((base, root)) => (base, root, SyncMode::Reset),
            None => {
                let view = ws.view.read().unwrap();
                (view.base, view.root, SyncMode::Keep)
            }
        };
        let intent = PendingBase {
            base,
            root,
            mode,
            branch: None,
            checkout: None,
            install: None,
            generation: None,
            overlay: Some(Box::new(self)),
        };
        publish_intent(shared, ws, intent, true, publish)
    }

    pub(super) fn install_metadata(self, shared: &Shared, ws: &Workspace) -> io::Result<()> {
        if let Some(index) = self.index {
            ws.persist_index(&index)?;
            *ws.staged.write().unwrap() = index;
        }
        if let Some(conflicts) = self.conflicts {
            ws.persist_conflicts(&conflicts)?;
            *ws.conflicts.write().unwrap() = conflicts;
        }
        match self.operation {
            Operation::Keep => {}
            Operation::Merge { oid, label } => {
                let record = serde_json::json!({ "oid": oid, "label": label });
                write_whole(&ws.dir.join("merge_head.json"), record.to_string().as_bytes())?;
            }
            Operation::CherryPick(head) => {
                write_whole(
                    &ws.dir.join("cherry_pick_head.json"),
                    &serde_json::to_vec(&head).map_err(io::Error::other)?,
                )?;
            }
            Operation::Rebase(state) => state.save(ws)?,
            Operation::Clear => clear_markers(ws, &["merge_head.json", "cherry_pick_head.json", "rebase_state.json"])?,
        }
        // Drop by immutable ID only after all workspace data is installed.
        // If a retry finds it gone, it must not drop the next stash instead.
        if let Some(id) = self.pop {
            shared.meta.drop_stash(&id)?;
        }
        Ok(())
    }
}

/// Direct overlay mutation applied under `ws.gate.write()` with surgical FUSE cache invalidation.
#[derive(serde::Serialize, serde::Deserialize)]
pub enum OverlayOp<T = Vec<u8>> {
    Write { path: Vec<u8>, kind: EntryKind, data: T },
    Delete { path: Vec<u8> },
    RevertToLower { path: Vec<u8> },
}

pub fn apply_overlay_ops(shared: &Shared, ws: &Workspace, ops: &[OverlayOp]) -> io::Result<usize> {
    if ws.readonly {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "workspace is read-only",
        ));
    }
    if ops.is_empty() {
        return Ok(0);
    }
    let gate = ws.gate.write().unwrap();
    ws.check_recovery()?;
    let mut view = ws.view.write().unwrap();
    ws.check_upper_dir(&view, b"")?;
    let root = view.root;
    let mut changes = InvalChanges::default();
    let mut extra_inodes = Vec::new();

    validate_white_log(ws)?;
    // Only a preflighted, journaled plan may replace an upper directory.
    for op in ops {
        let path = match op {
            OverlayOp::Write { path, .. } | OverlayOp::Delete { path } | OverlayOp::RevertToLower { path } => path,
        };
        if view.has_dir(path) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                String::from_utf8_lossy(path).into_owned(),
            ));
        }
    }
    let result = apply_locked(shared, ws, &mut view, root, ops, &mut changes, &mut extra_inodes);
    drop(view);
    drop(gate);
    tell_kernel(shared, ws, &changes, &extra_inodes);
    result?;
    Ok(ops.len())
}

fn validate_white_log(ws: &Workspace) -> io::Result<()> {
    // Reject broken metadata before removing the only working copy. Deletes
    // append their own records, so only a reveal needs a full log replacement.
    match ws.dir.join("white.log").symlink_metadata() {
        Ok(md) if !md.is_file() => return Err(io::Error::other("invalid white.log")),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    Ok(())
}

fn remove_empty_dirs(
    ws: &Workspace,
    view: &mut View,
    path: &[u8],
    changes: &mut InvalChanges,
    extra_inodes: &mut Vec<u64>,
) -> io::Result<()> {
    // Deletes have already run. Check again before removing empty
    // directories, including on a repeated recovery.
    for dir in view.replaceable_dirs(path, &HashSet::new())? {
        ws.remove_dir(&dir)?;
        view.remove_upper(&dir);
        changes.retype(&dir, true);
        if let Some(id) = ws.nodes.lock().unwrap().orphan(&dir, Orphan::Gone) {
            extra_inodes.push(id);
        }
    }
    Ok(())
}

pub(super) fn apply_locked(
    shared: &Shared,
    ws: &Workspace,
    view: &mut View,
    root: Oid,
    ops: &[OverlayOp],
    changes: &mut InvalChanges,
    extra_inodes: &mut Vec<u64>,
) -> io::Result<()> {
    let mut reveals = HashSet::new();
    let result = (|| -> io::Result<()> {
        for op in ops {
            let (path, replace_inode) = match op {
                OverlayOp::Write { path, kind, data } => {
                    if view.has_dir(path) {
                        remove_empty_dirs(ws, view, path, changes, extra_inodes)?;
                    }
                    ws.ensure_dirs_locked(view, split(path).0)?;
                    let (real, _parent) = ws.upper_path(path)?;
                    if *kind == EntryKind::Link {
                        let tmp = real.with_file_name(format!(".giv-tmp-o-{}", std::process::id()));
                        let _ = fs::remove_file(&tmp);
                        std::os::unix::fs::symlink(OsStr::from_bytes(data), &tmp)?;
                        if let Err(e) = fs::rename(&tmp, &real) {
                            let _ = fs::remove_file(tmp);
                            return Err(e);
                        }
                    } else {
                        let mode = if *kind == EntryKind::Exec { 0o755 } else { 0o644 };
                        crate::workspace::write_whole_mode(&real, data, Some(mode))?;
                    }
                    view.add_upper(path, false);
                    if view.remove_white(path) {
                        reveals.insert(path);
                    }
                    (path, *kind == EntryKind::Link)
                }
                OverlayOp::Delete { path } | OverlayOp::RevertToLower { path } => {
                    let delete = matches!(op, OverlayOp::Delete { .. });
                    let lower = lookup_hit(&shared.store, &root, path)?;
                    let covered = lower != Hit::None;
                    let white = ws.prepare_whiteouts(
                        (delete && covered && !view.has_white(path)).then_some(path.as_slice()),
                        None,
                    )?;
                    // A replayed delete can already have new children. Only a
                    // reveal of a lower file needs the directory itself gone.
                    if view.has_dir(path) {
                        if !delete && matches!(lower, Hit::Entry(low) if !low.kind.is_dir()) {
                            remove_empty_dirs(ws, view, path, changes, extra_inodes)?;
                        }
                    } else if view.has_upper(path) {
                        crate::longpath::unlink(&ws.upper_dir, ws.upper_fd().raw(), path)?;
                        view.remove_upper(path);
                    }
                    if delete {
                        white.commit(view);
                        reveals.remove(path);
                    } else if view.remove_white(path) {
                        reveals.insert(path);
                    }
                    (path, delete || !covered)
                }
            };
            changes.name(path, false);
            let mut nodes = ws.nodes.lock().unwrap();
            if let Some(id) = nodes.peek(path) {
                extra_inodes.push(id);
                if !nodes.unlink_alias(path) {
                    if replace_inode || shared.writeback {
                        nodes.orphan(path, Orphan::Gone);
                    }
                    shared.files.close(id);
                }
            }
        }
        Ok(())
    })();

    // Never leave old FUSE dentries cached for a successful prefix of a
    // failed batch. If the replacement fails, keep the in-memory log in sync.
    let persist = if reveals.is_empty() {
        Ok(())
    } else {
        ws.rewrite_whites(view).inspect_err(|_| {
            for path in reveals {
                view.add_white(path);
            }
        })
    };
    persist?;
    result
}
