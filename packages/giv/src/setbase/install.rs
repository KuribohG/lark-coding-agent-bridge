//! Preflight, apply and flush one workspace installation under its exclusive gate.
//! The persisted intent is the replay source. The in-memory file plan is rebuilt
//! from it and the surviving upper entries on every attempt.
use super::*;
use crate::workspace::View;

pub(super) struct Preflight<'a> {
    pub(super) ws: &'a Workspace,
    pub(super) view: &'a View,
    checked: HashSet<Vec<u8>>,
}

impl<'a> Preflight<'a> {
    pub(super) fn new(ws: &'a Workspace, view: &'a View) -> Self {
        Self {
            ws,
            view,
            checked: HashSet::new(),
        }
    }

    pub(super) fn check_parent(&mut self, path: &[u8]) -> io::Result<()> {
        let mut dir = split(path).0;
        while !dir.is_empty() && !self.view.has_dir(dir) {
            dir = split(dir).0;
        }
        if self.checked.contains(dir) {
            return Ok(());
        }
        self.ws.check_upper_dir(self.view, dir)?;
        self.checked.insert(dir.to_vec());
        let (path, _parent) = self.ws.upper_path(dir)?;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
        // Check the daemon's effective access, including ACLs. A later chmod
        // or storage error is still handled by the journal.
        // Directory fsync also needs a readable descriptor.
        let mode = libc::R_OK | libc::W_OK | libc::X_OK;
        if unsafe { libc::faccessat(libc::AT_FDCWD, name.as_ptr(), mode, libc::AT_EACCESS) } != 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(
                e.kind(),
                format!("cannot edit directory {:?}: {e}", String::from_utf8_lossy(dir)),
            ));
        }
        Ok(())
    }

    // Consuming the checks releases the read borrow before the first edit.
    pub(super) fn finish(
        mut self,
        intent: &mut PendingBase,
        dropped: Vec<(Vec<u8>, bool)>,
        restored: Vec<Vec<u8>>,
        mut candidates: BTreeMap<Vec<u8>, usize>,
    ) -> io::Result<FilePlan> {
        for dir in &intent.cleanup_dirs {
            if !dir.is_empty() && self.view.has_dir(dir) {
                candidates.insert(dir.clone(), 0);
            }
        }
        let prunes = plan_prunes(self.view, &dropped, candidates);
        for path in dropped.iter().map(|(p, _)| p).chain(&prunes) {
            self.check_parent(path)?;
            let parent = split(path).0;
            if !intent.cleanup_dirs.contains(parent) {
                intent.cleanup_dirs.insert(parent.to_vec());
            }
        }
        let mut plan = FilePlan {
            dropped,
            restored,
            prunes,
            parents: BTreeSet::new(),
            sync_whites: false,
            preserved: Vec::new(),
        };
        if let Some(overlay) = &intent.overlay {
            for op in &overlay.files {
                plan.sync_whites |= matches!(op, OverlayOp::Delete { .. });
                let path = match op {
                    OverlayOp::Write { path, .. }
                    | OverlayOp::Delete { path }
                    | OverlayOp::RevertToLower { path }
                    | OverlayOp::PruneEmptyDir { path } => path,
                };
                plan.include_parents(path);
            }
        }
        if let Some(index) = &intent.install {
            for path in &index.preserve {
                plan.include_parents(path.as_bytes());
            }
        }
        plan.parents.extend(intent.cleanup_dirs.iter().cloned());
        Ok(plan)
    }
}

// Plan rmdir before publishing or unlinking anything. A parent can only
// disappear if every direct child is also being removed. Reverse byte order
// visits children before parents, including newly emptied ancestors.
fn plan_prunes(view: &View, dropped: &[(Vec<u8>, bool)], candidates: BTreeMap<Vec<u8>, usize>) -> Vec<Vec<u8>> {
    plan_prunes_if(view, dropped, candidates, |_| true)
}

pub(super) fn plan_prunes_if(
    view: &View,
    dropped: &[(Vec<u8>, bool)],
    mut candidates: BTreeMap<Vec<u8>, usize>,
    allowed: impl Fn(&[u8]) -> bool,
) -> Vec<Vec<u8>> {
    fn removing(counts: &mut BTreeMap<Vec<u8>, usize>, path: &[u8]) {
        let parent = split(path).0;
        if !parent.is_empty() {
            *counts.entry(parent.to_vec()).or_default() += 1;
        }
    }
    for (path, _) in dropped {
        removing(&mut candidates, path);
    }
    let mut prunes = Vec::new();
    while let Some((dir, removed)) = candidates.pop_last() {
        if allowed(&dir) && view.upper_child_count(&dir) == removed {
            removing(&mut candidates, &dir);
            prunes.push(dir);
        }
    }
    prunes
}

pub(super) struct FilePlan {
    dropped: Vec<(Vec<u8>, bool)>,
    restored: Vec<Vec<u8>>,
    prunes: Vec<Vec<u8>>,
    parents: BTreeSet<Vec<u8>>,
    sync_whites: bool,
    preserved: Vec<String>,
}

impl FilePlan {
    fn include_parents(&mut self, path: &[u8]) {
        let mut dir = split(path).0;
        while !self.parents.contains(dir) {
            self.parents.insert(dir.to_vec());
            if dir.is_empty() {
                break;
            }
            dir = split(dir).0;
        }
    }

    pub(super) fn needs_cleanup(&self) -> bool {
        !self.dropped.is_empty() || !self.restored.is_empty() || !self.prunes.is_empty()
    }

    pub(super) fn dropped_count(&self) -> usize {
        self.dropped.len()
    }

    pub(super) fn cleanup(
        &mut self,
        shared: &Shared,
        ws: &Workspace,
        view: &mut View,
        intent: &mut PendingBase,
        changes: &mut InvalChanges,
        touched_files: &mut Vec<u64>,
    ) -> io::Result<()> {
        if let Some(index) = intent.install.take() {
            let keep_edits = view.root != intent.root && intent.mode == SyncMode::Keep;
            self.preserved = index.install(shared, ws, view, keep_edits)?;
        }
        for (path, still) in &self.dropped {
            ws.remove_upper_recorded(path, || {
                crate::longpath::unlink(&ws.upper_dir, ws.upper_fd().raw(), path)
            })?;
            view.remove_upper(path);
            ws.nodes.lock().unwrap().unlink_alias(path);
            touched_files.push(natural(path));
            if *still {
                changes.content(path);
            } else {
                changes.retype(path, false);
            }
        }
        for dir in &self.prunes {
            // Index installation may have materialized an edit under this directory.
            if view.has_dir(dir) && view.upper_is_empty(dir) {
                ws.remove_dir(dir).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("cannot prune {:?}: {e}", String::from_utf8_lossy(dir)),
                    )
                })?;
                view.remove_upper(dir);
                match lookup_hit(&shared.store, &intent.root, dir).unwrap_or(Hit::None) {
                    Hit::Entry(low) if low.kind.is_dir() => changes.content(dir),
                    _ => changes.retype(dir, false),
                }
            }
        }
        for path in &self.restored {
            touched_files.push(natural(path));
            changes.name(path, false);
        }
        if !self.restored.is_empty() {
            if intent.mode == SyncMode::Reset {
                view.clear_whites();
            } else {
                for path in &self.restored {
                    view.remove_white(path);
                }
            }
            ws.rewrite_whites(view)?;
        }
        Ok(())
    }

    // A file sync does not persist its directory entry. Flush changed parents
    // bottom-up once per batch, including ancestors created during this install.
    // Replay may already have unlinked a file or replaced its parent with a file.
    fn sync(&self, ws: &Workspace, view: &View) -> io::Result<()> {
        let mut sync_whites = self.sync_whites;
        // A snapshot commit can copy the old lower file into upper or keep a
        // later deletion. Replay must flush even an already materialized copy.
        for path in &self.preserved {
            let path = path.as_bytes();
            sync_whites |= view.has_white(path);
            if view.has_upper(path) && !view.has_dir(path) {
                let (real, _parent) = ws.upper_path(path)?;
                if fs::symlink_metadata(&real)?.is_file() {
                    fs::File::open(&real)?.sync_all()?;
                }
            }
        }
        for dir in self.parents.iter().rev() {
            if dir.is_empty() {
                transaction::sync_dir(&ws.upper_dir)?;
            } else if view.has_dir(dir) {
                let (path, _parent) = ws.upper_path(dir)?;
                transaction::sync_dir(&path)?;
            }
        }
        // Deletes append records, whereas reveals atomically replace white.log.
        if sync_whites {
            match fs::OpenOptions::new().write(true).open(ws.dir.join("white.log")) {
                Ok(file) => file.sync_data()?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub(super) fn install(
        self,
        shared: &Shared,
        ws: &Workspace,
        view: &mut View,
        intent: &mut PendingBase,
        changes: &mut InvalChanges,
        inodes: &mut Vec<u64>,
    ) -> io::Result<()> {
        if let Some(plan) = &intent.overlay {
            overlay::apply_locked(shared, ws, view, intent.root, &plan.files, changes, inodes)?;
        }
        self.sync(ws, view)?;
        if let Some(plan) = intent.overlay.take() {
            plan.install_metadata(shared, ws)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planned_prunes_match_every_interrupted_prefix() {
        // Vary which leaves are selected and where cleanup stopped. A
        // re-scan must never prune a surviving sibling or an unrelated dir.
        let leaves = ["a/x/one", "a/x/two", "a/y/three", "a/four", "ab/file"];
        for mask in 0..(1 << leaves.len()) {
            let selected: Vec<_> = leaves
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, p)| (p.as_bytes().to_vec(), false))
                .collect();
            let mut view = View::new(Oid::ZERO, Oid::ZERO, 1);
            for dir in ["a", "a/x", "a/y", "ab", "unrelated"] {
                view.add_upper(dir.as_bytes(), true);
            }
            for leaf in leaves {
                view.add_upper(leaf.as_bytes(), false);
            }
            let planned = plan_prunes(&view, &selected, BTreeMap::new());
            let parents: BTreeMap<_, _> = selected
                .iter()
                .map(|(p, _)| p)
                .chain(&planned)
                .map(|p| (split(p).0.to_vec(), 0))
                .filter(|(p, _)| !p.is_empty())
                .collect();
            for (i, (path, _)) in selected.iter().enumerate() {
                view.remove_upper(path);
                assert_eq!(plan_prunes(&view, &selected[i + 1..], parents.clone()), planned);
            }
            for (i, path) in planned.iter().enumerate() {
                assert!(view.has_dir(path) && view.upper_is_empty(path));
                view.remove_upper(path);
                let remaining = parents
                    .iter()
                    .filter(|(p, _)| view.has_dir(p))
                    .map(|(p, n)| (p.clone(), *n))
                    .collect();
                assert_eq!(plan_prunes(&view, &[], remaining), planned[i + 1..]);
            }
            for dir in ["a", "a/x", "a/y", "ab"] {
                let remains = leaves
                    .iter()
                    .enumerate()
                    .any(|(i, leaf)| leaf.starts_with(&format!("{dir}/")) && mask & (1 << i) == 0);
                assert_eq!(view.has_dir(dir.as_bytes()), remains, "dir={dir} mask={mask}");
            }
            assert!(view.has_dir(b"unrelated"));
        }
    }
}
