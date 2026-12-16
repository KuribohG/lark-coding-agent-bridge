//! Capture live roots before walking the object graph or rewriting packs.
use crate::oid::{ObjKind, Oid};
use crate::store::ObjectStore;
use std::collections::HashSet;
use std::io;
use std::path::Path;

#[derive(Default)]
pub(crate) struct Roots {
    pub commits: Vec<Oid>,
    pub trees: Vec<Oid>,
    pub blobs: HashSet<Oid>,
    pub snapshots: HashSet<String>,
}

impl Roots {
    // Walk outside the publication gate. The object store separately pins
    // writes and deduplication hits for the duration of an online scan.
    pub fn reachable(self, store: &ObjectStore) -> io::Result<HashSet<Oid>> {
        let mut keep = HashSet::new();
        let mut obj_q = self.commits;
        let mut tree_q = self.trees;
        obj_q.retain(|oid| store.has_in_slab(oid));
        tree_q.retain(|oid| store.has_in_slab(oid));
        while let Some(oid) = obj_q.pop() {
            if !keep.insert(oid) {
                continue;
            }
            let (kind, _) = store.object_header(&oid)?;
            match kind {
                ObjKind::Commit => {
                    let c = store.read_commit(&oid)?;
                    if store.has_in_slab(&c.tree) {
                        tree_q.push(c.tree);
                    }
                    for p in c.parents {
                        if store.has_in_slab(&p) && !keep.contains(&p) {
                            obj_q.push(p);
                        }
                    }
                }
                ObjKind::Tag => {
                    if let Some(target) = store.read_tag_target(&oid)? {
                        if store.has_in_slab(&target) && !keep.contains(&target) {
                            obj_q.push(target);
                        }
                    }
                }
                ObjKind::Tree => {
                    keep.remove(&oid);
                    tree_q.push(oid);
                }
                ObjKind::Blob => {}
            }
        }
        while let Some(tid) = tree_q.pop() {
            if !keep.insert(tid) {
                continue;
            }
            for (kind, child_oid) in store.read_raw_tree_entries(&tid)? {
                if kind == crate::store::EntryKind::Dir {
                    if store.has_in_slab(&child_oid) && !keep.contains(&child_oid) {
                        tree_q.push(child_oid);
                    }
                } else if store.has_in_slab(&child_oid) {
                    keep.insert(child_oid);
                }
            }
        }
        // Index and conflict records cannot mark a non-blob as already
        // traversed, even when a damaged record contains a tree or commit ID.
        keep.extend(self.blobs.into_iter().filter(|oid| store.has_in_slab(oid)));
        Ok(keep)
    }

    #[cfg(not(unix))]
    pub fn offline(_state: &Path) -> io::Result<(std::fs::File, Self)> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "workspace GC requires Unix"))
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::daemon::{lock_state, ws_ops};
    use crate::fs::Shared;
    use crate::setbase::{Operation, OverlayOp, PendingBase};
    use crate::workspace::{read_optional_json, AutoSnapEntry, ConflictEntry, StagedEntry, WorkspaceMeta};
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::Ordering;

    type Index = BTreeMap<String, StagedEntry>;

    impl Roots {
        fn index(&mut self, index: &Index) {
            for entry in index.values() {
                if let StagedEntry::Set { oid, .. } = entry {
                    self.blobs.insert(*oid);
                }
            }
        }

        fn conflicts(&mut self, conflicts: &BTreeMap<String, ConflictEntry>) {
            for entry in conflicts.values() {
                self.blobs
                    .extend([entry.base, entry.ours, entry.theirs].into_iter().flatten());
            }
        }

        fn history(&mut self, snapshot: Option<String>, history: &[AutoSnapEntry]) {
            self.snapshots.extend(snapshot);
            for entry in history {
                self.snapshots.insert(entry.snapshot_id.clone());
                self.commits.push(entry.base_commit);
                self.trees.extend(entry.tree_oid);
            }
        }

        fn journals(&mut self, dir: &Path, recovery_required: bool) -> io::Result<()> {
            let mut found = false;
            for name in ["pending.json", "prepared.json"] {
                if let Some(intent) = read_optional_json::<PendingBase>(dir, name)? {
                    found = true;
                    self.commits.push(intent.base);
                    self.trees.push(intent.root);
                    if let Some(plan) = intent.install {
                        self.index(&plan.index);
                        if let Some(state) = plan.rebase {
                            state.add_roots(self);
                        }
                    }
                    if let Some(plan) = intent.overlay {
                        for op in plan.files {
                            if let OverlayOp::Write { data, .. } = op {
                                self.blobs.insert(data);
                            }
                        }
                        if let Some(index) = &plan.index {
                            self.index(index);
                        }
                        if let Some(conflicts) = &plan.conflicts {
                            self.conflicts(conflicts);
                        }
                        match plan.operation {
                            Operation::Merge { oid, .. } => self.commits.push(oid),
                            Operation::CherryPick(pick) => self.commits.push(pick.oid),
                            Operation::Rebase(state) => state.add_roots(self),
                            Operation::Keep | Operation::Clear => {}
                        }
                    }
                }
            }
            if recovery_required && !found {
                return Err(io::Error::other(format!(
                    "missing recovery record for {}",
                    dir.display()
                )));
            }
            ws_ops::operation_roots(dir, self)
        }

        // Do not reopen workspaces here. Startup can repair logs or consume journals.
        // The caller holds the returned lock through metadata and object replacement.
        pub fn offline(state: &Path) -> io::Result<(fs::File, Self)> {
            let lock = lock_state(state)?;
            let mut roots = Self::default();
            for entry in fs::read_dir(state.join("ws"))? {
                let entry = entry?;
                let dir = entry.path();
                if !entry.file_type()?.is_dir() {
                    return Err(io::Error::other(format!(
                        "unexpected entry in workspace directory: {}",
                        dir.display()
                    )));
                }
                roots
                    .read_workspace(&dir)
                    .map_err(|e| io::Error::new(e.kind(), format!("cannot scan {}: {e}", dir.display())))?;
            }
            Ok((lock, roots))
        }

        fn read_workspace(&mut self, dir: &Path) -> io::Result<()> {
            let meta = read_optional_json::<WorkspaceMeta>(dir, "meta.json")?
                .ok_or_else(|| io::Error::other("missing meta.json"))?;
            if dir.file_name() != Some(std::ffi::OsStr::new(&meta.name)) {
                return Err(io::Error::other("workspace name differs from meta.json"));
            }
            self.commits.push(meta.base);
            self.trees.push(meta.root);
            self.index(&read_optional_json(dir, "staged.json")?.unwrap_or_default());
            self.conflicts(&read_optional_json(dir, "conflicts.json")?.unwrap_or_default());
            let history = read_optional_json::<Vec<AutoSnapEntry>>(dir, "auto_snaps.json")?.unwrap_or_default();
            self.history(meta.snapshot_id, &history);
            self.journals(dir, false)
        }

        // Counting candidates is advisory. Capture again under the publication
        // lock before actually pruning, without scanning indexes and journals.
        pub fn snapshot_pins(shared: &Shared) -> HashSet<String> {
            let mut pins = HashSet::new();
            for ws in shared.table.read().unwrap().by_slot.values() {
                pins.extend(ws.snapshot_id.read().unwrap().clone());
                pins.extend(ws.auto_snaps.read().unwrap().iter().map(|e| e.snapshot_id.clone()));
            }
            pins
        }

        pub fn live(shared: &Shared) -> io::Result<Self> {
            let mut roots = Self::default();
            for ws in shared.table.read().unwrap().by_slot.values() {
                roots.history(ws.snapshot_id.read().unwrap().clone(), &ws.auto_snaps.read().unwrap());
                let view = ws.view.read().unwrap();
                roots.commits.push(view.base);
                roots.trees.push(view.root);
                roots.index(&ws.staged.read().unwrap());
                roots.conflicts(&ws.conflicts.read().unwrap());
                roots
                    .journals(&ws.dir, ws.recovery_required.load(Ordering::Acquire))
                    .map_err(|e| io::Error::new(e.kind(), format!("cannot scan workspace {}: {e}", ws.name)))?;
            }
            Ok(roots)
        }
    }
}
