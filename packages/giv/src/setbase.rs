//! Instant O(changed) workspace base pointer moves (`set_base` / `sync`) with kernel cache invalidation.
//!
//! No Git index rewrite, no `index.lock`, no `git reset --hard`. Moving across thousands of commits
//! only touches files in the workspace's own small upper/whiteout overlay and notifies the kernel of
//! paths that changed between `old_root` and `new_root`.

mod overlay;
pub(crate) use overlay::{CherryPickState, Operation, OverlayOp, OverlayPlan};

use crate::fs::Shared;
use crate::meta::{Receipt, RefUpdate};
use crate::oid::Oid;
use crate::store::{EntryKind, ObjectStore};
use crate::transaction::{self, Decision};
use crate::workspace::{natural, split, Found, Low, Orphan, StagedEntry, Workspace, HASH_BITS};
use fuser::INodeNo;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingBase {
    pub base: Oid,
    pub root: Oid,
    pub mode: SyncMode,
    pub branch: Option<String>,
    // A local checkout changes the workspace's attachment without publishing
    // a ref. Keep this separate from the publication receipt above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<Checkout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<IndexPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<Box<OverlayPlan>>,
    // After a crash the unlinked names can already be absent. Replay must
    // still prune newly empty parents and sync surviving directories.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub cleanup_dirs: BTreeSet<Vec<u8>>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) enum Checkout {
    Attach(String),
    Detach,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct RebaseState {
    pub orig_head: Oid,
    pub orig_ref: Option<String>,
    pub onto: Oid,
    pub current_base: Oid,
    pub current_tree: Oid,
    pub todo: Vec<Oid>,
    pub current_commit: Option<Oid>,
    pub replayed: Vec<Oid>,
}

impl RebaseState {
    pub(crate) fn add_roots(&self, roots: &mut crate::gc::Roots) {
        roots.commits.extend([self.orig_head, self.onto, self.current_base]);
        roots.commits.extend(self.current_commit);
        roots.commits.extend(&self.todo);
        roots.commits.extend(&self.replayed);
        roots.trees.push(self.current_tree);
    }

    pub(crate) fn save(&self, ws: &Workspace) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        transaction::write_record(&ws.dir.join("rebase_state.json"), &bytes)
    }

    // A resolved or skipped pick moves the local base only. Record progress
    // with index cleanup so a retry cannot replay the old pick or lose its result.
    pub(crate) fn checkpoint(&self, shared: &Shared, ws: &Workspace, mode: SyncMode) -> io::Result<()> {
        let plan = IndexPlan {
            rebase: Some(Box::new(self.clone())),
            ..Default::default()
        };
        publish_move(
            shared,
            ws,
            self.current_base,
            self.current_tree,
            None,
            Move::Reset(mode, plan),
        )
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct IndexPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebase: Option<Box<RebaseState>>,
    pub commit: Option<CommitRecord>,
    pub index: BTreeMap<String, StagedEntry>,
    // After a hard reset installs the empty index, replay can no longer
    // distinguish staged additions from unrelated untracked files.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub reset_tracked: BTreeSet<String>,
    // Only lower paths whose contents must outlive the old base. Do not
    // duplicate blob payloads in the journal or overwrite later edits.
    pub preserve: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct CommitRecord {
    pub change_id: String,
    pub revision: u32,
    // Checked against the live overlay before publication. Replay must
    // install the already accepted tree without re-running this check.
    #[serde(skip)]
    pub incoming: crate::merge::Incoming,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncMode {
    /// Tracked changes are dropped to match target; untracked files (e.g. build/) survive.
    Reset,
    /// Local changes stay unless the new target already has the exact same content;
    /// refused with conflict list if target also modified the same path.
    Keep,
}

impl SyncMode {
    pub fn parse(s: &str) -> Option<SyncMode> {
        match s {
            "reset" => Some(SyncMode::Reset),
            "keep" => Some(SyncMode::Keep),
            _ => None,
        }
    }
}

pub struct SyncReport {
    pub dropped: usize,
    pub kept: usize,
    pub deleted: usize,
    pub told: usize,
    pub held: Duration,
}

pub enum SyncOutcome {
    Done(SyncReport),
    Conflicts(Vec<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    Entry(Low),
    Blocked,
    InSubmodule,
}

fn lookup_hit(store: &ObjectStore, root: &Oid, path: &[u8]) -> io::Result<Hit> {
    let mut tree = store.tree(root)?;
    let mut start = 0;
    loop {
        let end = path[start..]
            .iter()
            .position(|&b| b == b'/')
            .map_or(path.len(), |i| start + i);
        let Some(e) = tree.get(&path[start..end]) else {
            return Ok(Hit::None);
        };
        let low = Low::main(e.kind, e.oid, e.size);
        if end == path.len() {
            return Ok(Hit::Entry(low));
        }
        if low.kind == EntryKind::Module {
            return Ok(Hit::InSubmodule);
        }
        if low.kind != EntryKind::Dir {
            return Ok(Hit::Blocked);
        }
        tree = store.tree(&low.oid)?;
        start = end + 1;
    }
}

#[derive(Default)]
struct InvalChanges {
    paths: HashSet<Vec<u8>>,
    names: HashSet<Vec<u8>>,
    subtrees: HashSet<Vec<u8>>,
    /// Paths whose inode type (`S_IFMT`) or symlink target changed; their old cached FUSE inodes
    /// must be orphaned so the kernel allocates fresh inodes instead of hitting `make_bad_inode`/`EIO`.
    retyped: HashSet<Vec<u8>>,
}

impl InvalChanges {
    fn content(&mut self, p: &[u8]) {
        self.paths.insert(p.to_vec());
    }

    fn name(&mut self, p: &[u8], subtree: bool) {
        self.paths.insert(p.to_vec());
        self.names.insert(p.to_vec());
        if subtree {
            self.subtrees.insert(p.to_vec());
        }
    }

    fn retype(&mut self, p: &[u8], subtree: bool) {
        self.name(p, subtree);
        self.retyped.insert(p.to_vec());
    }

    fn below(&self, path: &[u8]) -> bool {
        self.subtrees
            .iter()
            .any(|dir| crate::workspace::within(path, dir))
    }
}

fn diff_trees_inval(
    store: &ObjectStore,
    old_root: &Oid,
    new_root: &Oid,
    prefix: &mut Vec<u8>,
    out: &mut InvalChanges,
    touched_files: &mut Vec<u64>,
) -> io::Result<()> {
    if old_root == new_root {
        return Ok(());
    }
    let old_t = store.tree(old_root)?;
    let new_t = store.tree(new_root)?;
    let (mut i, mut j) = (0, 0);
    while i < old_t.entries.len() || j < new_t.entries.len() {
        let cmp = match (old_t.entries.get(i), new_t.entries.get(j)) {
            (Some(a), Some(b)) => crate::store::git_tree_cmp(
                &a.name,
                a.kind == EntryKind::Dir,
                &b.name,
                b.kind == EntryKind::Dir,
            ),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => break,
        };
        let saved = prefix.len();
        match cmp {
            std::cmp::Ordering::Equal => {
                let a = &old_t.entries[i];
                let b = &new_t.entries[j];
                if a.oid != b.oid || a.kind != b.kind {
                    if !prefix.is_empty() {
                        prefix.push(b'/');
                    }
                    prefix.extend_from_slice(&a.name);
                    if a.kind == EntryKind::Dir && b.kind == EntryKind::Dir {
                        diff_trees_inval(store, &a.oid, &b.oid, prefix, out, touched_files)?;
                    } else if matches!(a.kind, EntryKind::File | EntryKind::Exec)
                        && matches!(b.kind, EntryKind::File | EntryKind::Exec)
                    {
                        out.content(prefix);
                        touched_files.push(natural(prefix));
                    } else {
                        // Either S_IFMT changed (file <-> dir <-> symlink), submodule commit changed, or symlink target changed
                        // (kernel caches symlinks with FUSE_CACHE_SYMLINKS): orphan old inode + inval_entry.
                        out.retype(prefix, a.kind == EntryKind::Dir || a.kind == EntryKind::Module);
                        if !b.kind.is_dir() {
                            touched_files.push(natural(prefix));
                        }
                    }
                    prefix.truncate(saved);
                }
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => {
                let a = &old_t.entries[i];
                if !prefix.is_empty() {
                    prefix.push(b'/');
                }
                prefix.extend_from_slice(&a.name);
                out.name(prefix, a.kind == EntryKind::Dir);
                prefix.truncate(saved);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                let b = &new_t.entries[j];
                if !prefix.is_empty() {
                    prefix.push(b'/');
                }
                prefix.extend_from_slice(&b.name);
                out.name(prefix, false);
                if b.kind == EntryKind::Dir {
                    collect_subtree_files(store, &b.oid, prefix, touched_files)?;
                } else if !b.kind.is_dir() {
                    touched_files.push(natural(prefix));
                }
                prefix.truncate(saved);
                j += 1;
            }
        }
    }
    Ok(())
}

fn collect_subtree_files(
    store: &ObjectStore,
    tree_oid: &Oid,
    prefix: &mut Vec<u8>,
    out: &mut Vec<u64>,
) -> io::Result<()> {
    let t = store.tree(tree_oid)?;
    for e in &t.entries {
        let saved = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(&e.name);
        if e.kind == EntryKind::Dir {
            collect_subtree_files(store, &e.oid, prefix, out)?;
        } else {
            out.push(natural(prefix));
        }
        prefix.truncate(saved);
    }
    Ok(())
}

fn tell_kernel(shared: &Shared, ws: &Workspace, changes: &InvalChanges, extra_inodes: &[u64]) -> usize {
    let Some(notifier) = shared.notifier.get() else {
        return 0;
    };
    let (nodes, names) = {
        let nodes = ws.nodes.lock().unwrap();
        let names: Vec<(u64, Vec<u8>)> = changes
            .names
            .iter()
            .filter_map(|p| {
                let (dir, name) = split(p);
                Some((nodes.peek(dir)?, name.to_vec()))
            })
            .collect();
        let mut touched: Vec<u64> = changes
            .paths
            .iter()
            .filter_map(|p| nodes.peek(p))
            .chain(names.iter().map(|(parent, _)| *parent))
            .chain(extra_inodes.iter().copied())
            .collect();
        if !changes.subtrees.is_empty() {
            touched.extend(nodes.select(|p| changes.below(p)).into_iter().map(|(id, _)| id));
        }
        touched.sort_unstable();
        touched.dedup();
        (touched, names)
    };
    for id in &nodes {
        let _ = notifier.inval_inode(INodeNo(*id), 0, 0);
    }
    for (parent, name) in &names {
        let _ = notifier.inval_entry(INodeNo(*parent), OsStr::from_bytes(name));
    }
    nodes.len() + names.len()
}

pub(crate) fn sync_base(
    shared: &Shared,
    ws: &Workspace,
    base: Oid,
    root: Oid,
    mode: SyncMode,
    overlay: Option<OverlayPlan>,
    checkout: Option<Checkout>,
) -> io::Result<SyncOutcome> {
    let redo = overlay.is_some();
    let intent = PendingBase {
        base,
        root,
        mode,
        branch: None,
        checkout,
        install: (mode == SyncMode::Reset).then(IndexPlan::default),
        generation: None,
        overlay: overlay.map(Box::new),
        cleanup_dirs: BTreeSet::new(),
    };
    set_base_inner(shared, ws, intent, redo, None, false)
}

pub(crate) struct Recovery {
    intent: PendingBase,
    verified: bool,
}

// A receipt verifies the exact plan, even if another workspace advanced
// the ref or a checkpoint pruned the closed change before startup.
pub(crate) fn recovery_plan(shared: &Shared, ws: &Workspace) -> io::Result<Option<Recovery>> {
    let prepared = ws.dir.join("prepared.json");
    let pending = ws.dir.join("pending.json");
    let read = |path: &std::path::Path| transaction::decision(&shared.meta, path, Some(ws.name.clone()));
    if let Some(decision) = read(&pending)? {
        if prepared.try_exists()? {
            return Err(io::Error::other(
                "both prepared.json and pending.json exist, inspect workspace before recovery",
            ));
        }
        return match decision {
            Decision::Published(intent) => Ok(Some(Recovery { intent, verified: true })),
            Decision::Legacy(intent) => Ok(Some(Recovery {
                intent,
                verified: false,
            })),
            Decision::Unpublished => Err(io::Error::other(format!(
                "missing publication receipt for {}",
                pending.display()
            ))),
        };
    }
    let Some(decision) = read(&prepared)? else {
        return Ok(None);
    };
    match decision {
        Decision::Published(intent) => {
            promote(ws)?;
            Ok(Some(Recovery { intent, verified: true }))
        }
        Decision::Legacy(_) | Decision::Unpublished => {
            if matches!(decision, Decision::Legacy(_)) {
                log::warn!("unconfirmed legacy publication for {}: keeping local state, compare HEAD and the branch before retrying", ws.name);
            }
            transaction::remove(&prepared)?;
            Ok(None)
        }
    }
}

fn promote(ws: &Workspace) -> io::Result<()> {
    fs::rename(ws.dir.join("prepared.json"), ws.dir.join("pending.json"))?;
    transaction::sync_dir(&ws.dir)
}

pub(crate) fn recover_base(shared: &Shared, ws: &Workspace, recovery: Recovery) -> io::Result<()> {
    let Recovery { intent, verified } = recovery;
    let pending = ws.dir.join("pending.json");
    // Legacy journals were written before CAS and had no separate receipt.
    if intent.generation.is_none() {
        if let Some(branch) = &intent.branch {
            if shared.meta.get_ref(branch) != Some(intent.base) {
                return transaction::remove(&pending);
            }
        }
    }
    if let Some(generation) = intent.generation {
        let view = ws.view.read().unwrap();
        if view.generation != generation {
            // A crash after saving meta.json but before unlinking the intent
            // must never replay a destructive reset on subsequent edits.
            if generation.checked_add(1) == Some(view.generation)
                && view.base == intent.base
                && view.root == intent.root
            {
                // A previous sync may have failed after the metadata rename.
                transaction::sync_dir(&ws.dir)?;
                return transaction::remove(&pending);
            }
            return Err(io::Error::other(format!("stale recovery record {}", pending.display())));
        }
    }
    if let Some(record) = intent
        .install
        .as_ref()
        .and_then(|plan| plan.commit.as_ref())
        .filter(|_| !verified)
    {
        let accepted = shared.meta.get_change(&record.change_id).is_some_and(|change| {
            change
                .revisions
                .iter()
                .any(|r| r.rev == record.revision && r.commit_oid == intent.base && r.tree_oid == intent.root)
        });
        if !accepted {
            if intent.branch.is_some() {
                return Err(io::Error::other(format!(
                    "missing published change for {}",
                    pending.display()
                )));
            }
            // A detached workspace has no ref. The revision is its receipt.
            return transaction::remove(&pending);
        }
    }
    set_base_inner(shared, ws, intent, true, None, true).map(|_| ())
}

pub(crate) fn publish_base(
    shared: &Shared,
    ws: &Workspace,
    to_commit: Oid,
    new_root: Oid,
    publication: Option<RefUpdate<'_>>,
) -> io::Result<()> {
    publish_move(shared, ws, to_commit, new_root, publication, Move::Advance)
}

pub(crate) enum Move {
    Advance,
    Reset(SyncMode, IndexPlan),
    FinishRebase(Checkout),
    Abort(Option<Checkout>),
}

pub(crate) fn publish_move(
    shared: &Shared,
    ws: &Workspace,
    to_commit: Oid,
    new_root: Oid,
    publication: Option<RefUpdate<'_>>,
    movement: Move,
) -> io::Result<()> {
    let (mode, mut install, checkout, allow_local_edits) = match movement {
        Move::Advance => (SyncMode::Keep, None, None, false),
        Move::Reset(mode, plan) => (mode, Some(plan), None, true),
        Move::FinishRebase(target) => (SyncMode::Keep, Some(IndexPlan::default()), Some(target), false),
        Move::Abort(target) => (SyncMode::Reset, Some(IndexPlan::default()), target, false),
    };
    // Staging is serialized by commit_lock. Hard reset and abort remove
    // staged additions. Plain sync --mode reset leaves them as local files.
    if let Some(plan) = install.as_mut().filter(|_| mode == SyncMode::Reset) {
        for (path, entry) in ws.staged.read().unwrap().iter() {
            if !matches!(entry, StagedEntry::Delete) {
                plan.reset_tracked.insert(path.clone());
            }
        }
    }
    let intent = PendingBase {
        base: to_commit,
        root: new_root,
        mode,
        branch: publication.as_ref().map(|p| p.branch.to_owned()),
        checkout,
        install,
        generation: None,
        overlay: None,
        cleanup_dirs: BTreeSet::new(),
    };
    let publish = publication.map(|p| {
        Box::new(move |receipt: &Receipt| shared.meta.publish_move(p, to_commit, &ws.name, receipt)) as Publish<'_>
    });
    publish_intent(shared, ws, intent, allow_local_edits, publish)
}

pub(crate) type Publish<'a> = Box<dyn FnOnce(&Receipt) -> io::Result<()> + 'a>;

pub(crate) fn publish_intent(
    shared: &Shared,
    ws: &Workspace,
    intent: PendingBase,
    allow_local_edits: bool,
    publish: Option<Publish<'_>>,
) -> io::Result<()> {
    let mut published = false;
    let to_commit = intent.base;
    let stash = intent.overlay.is_some();
    let change = intent
        .install
        .as_ref()
        .and_then(|p| p.commit.as_ref())
        .map(|r| r.change_id.clone());
    let outcome = set_base_inner(
        shared,
        ws,
        intent,
        allow_local_edits,
        publish.map(|p| (p, &mut published)),
        false,
    )
    .map_err(|e| {
        if published && stash {
            io::Error::new(e.kind(), format!("published stash but workspace installation failed: {e}. Restart givd before retrying"))
        } else if published {
            let target = match change {
                Some(id) => format!("commit {to_commit} (change {id})"),
                None => to_commit.to_string(),
            };
            io::Error::new(e.kind(), format!(
                "published {target} but workspace installation failed: {e}. Inspect HEAD and the published commit before retrying"
            ))
        } else {
            e
        }
    })?;
    match outcome {
        SyncOutcome::Done(_) => Ok(()),
        SyncOutcome::Conflicts(paths) => Err(io::Error::other(format!(
            "local files would be overwritten: {}",
            paths.join(", ")
        ))),
    }
}

// Runs under the exclusive workspace gate after all preflight checks.
// A local move starts as pending. Repository changes must pass through
// prepared and acquire a receipt in the durable event batch first.
fn begin_installation(
    ws: &Workspace,
    intent: &mut PendingBase,
    generation: u64,
    publication: Option<(Publish<'_>, &mut bool)>,
) -> io::Result<Option<Receipt>> {
    let pending = ws.dir.join("pending.json");
    let prepared = ws.dir.join("prepared.json");
    if pending.try_exists()? || prepared.try_exists()? {
        return Err(io::Error::other(
            "unfinished workspace transaction; restart givd before retrying",
        ));
    }
    intent.generation = Some(generation);
    let mut receipt = None;
    // A directory sync can fail after the new record becomes visible.
    let fence_if_visible = |path: &std::path::Path| {
        if path.try_exists().unwrap_or(true) {
            ws.recovery_required.store(true, Ordering::Release);
        }
    };
    if let Some((publish, published)) = publication {
        let proof = transaction::prepare(&prepared, Some(ws.name.clone()), intent)
            .inspect_err(|_| fence_if_visible(&prepared))?;
        if let Err(e) = publish(&proof) {
            if transaction::uncertain(&e) {
                ws.recovery_required.store(true, Ordering::Release);
                return Err(e);
            }
            if let Err(cleanup) = transaction::remove(&prepared) {
                ws.recovery_required.store(true, Ordering::Release);
                return Err(io::Error::other(format!(
                    "{e}; cannot discard prepared.json: {cleanup}; restart givd"
                )));
            }
            return Err(e);
        }
        *published = true;
        receipt = Some(proof);
    } else {
        transaction::write_record(&pending, &serde_json::to_vec(intent).map_err(io::Error::other)?)
            .inspect_err(|_| fence_if_visible(&pending))?;
    }

    // From here a failure must block new edits until the committed plan is replayed.
    ws.recovery_required.store(true, Ordering::Release);
    if receipt.is_some() {
        promote(ws)?;
    }
    Ok(receipt)
}

fn clear_markers(ws: &Workspace, markers: &[&str]) -> io::Result<()> {
    for name in markers {
        match fs::remove_file(ws.dir.join(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    Ok(())
}

impl IndexPlan {
    fn install(
        self,
        shared: &Shared,
        ws: &Workspace,
        view: &mut crate::workspace::View,
        preserve_edits: bool,
    ) -> io::Result<Vec<String>> {
        ws.persist_index(&self.index)?;
        *ws.staged.write().unwrap() = self.index;
        let markers: &[&str] = if let Some(record) = self.commit {
            *ws.change_id.write().unwrap() = Some(record.change_id);
            &["merge_head.json", "cherry_pick_head.json"]
        } else {
            ws.clear_conflicts()?;
            if let Some(state) = self.rebase {
                state.save(ws)?;
                &[]
            } else {
                &["merge_head.json", "cherry_pick_head.json", "rebase_state.json"]
            }
        };
        clear_markers(ws, markers)?;
        if preserve_edits {
            let ctx = shared.read_ctx();
            for path in &self.preserve {
                let path = path.as_bytes();
                if view.has_whited_ancestor(path) {
                    continue;
                }
                match view.find(&ctx, path)? {
                    Some(Found::Lower(low)) if !low.kind.is_dir() && low.kind != EntryKind::Module => {
                        ws.ensure_dirs_locked(view, split(path).0)?;
                        ws.materialize_rel(&ctx, &low, path, true, ws.modified(path))?;
                        view.add_upper(path, false);
                    }
                    None if !view.has_white(path)
                        && matches!(lookup_hit(&shared.store, &view.root, path)?, Hit::None) =>
                    {
                        ws.prepare_whiteouts(Some(path), None)?.commit(view);
                    }
                    _ => {}
                }
            }
            return Ok(self.preserve);
        }
        Ok(Vec::new())
    }
}

// Plan rmdir before publishing or unlinking anything. A parent can only
// disappear if every direct child is also being removed. Reverse byte order
// visits children before parents, including newly emptied ancestors.
fn plan_prunes(
    view: &crate::workspace::View,
    dropped: &[(Vec<u8>, bool)],
    mut candidates: BTreeMap<Vec<u8>, usize>,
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
        if view.upper_child_count(&dir) == removed {
            removing(&mut candidates, &dir);
            prunes.push(dir);
        }
    }
    prunes
}

fn set_base_inner(
    shared: &Shared,
    ws: &Workspace,
    mut intent: PendingBase,
    redo: bool,
    publication: Option<(Publish<'_>, &mut bool)>,
    recovering: bool,
) -> io::Result<SyncOutcome> {
    let (to_commit, new_root, mode) = (intent.base, intent.root, intent.mode);
    if intent.install.is_some() && intent.overlay.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "conflicting workspace installation plans",
        ));
    }
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let store = &shared.store;
    let overlay_only = intent.overlay.is_some() && mode == SyncMode::Keep && {
        let view = ws.view.read().unwrap();
        view.base == to_commit && view.root == new_root && intent.checkout.is_none()
    };
    if let Some(plan) = &mut intent.overlay {
        plan.prepare_files(store)?;
    }
    if !overlay_only {
        let sparse_hint = ws.view.read().unwrap().sparse.clone();
        store.load_trees_bounded(
            &new_root,
            crate::store::configured_preload_trees(),
            sparse_hint.as_ref(),
            shared.threads,
        )?;
    }

    let gate = ws.gate.write().unwrap();
    ws.check_recovery()?;
    let started = Instant::now();
    let mut view = ws.view.write().unwrap();
    ws.check_upper_dir(&view, b"")?;
    let old_root = view.root;
    if let Some(plan) = &intent.overlay {
        plan.preflight(store, ws, &view, &new_root)?;
    }

    if !recovering {
        if let Some(plan) = intent.install.as_mut() {
            if let Some(record) = &plan.commit {
                for p in ws.staged.read().unwrap().keys() {
                    if record.incoming.overlaps(p.as_bytes(), false) {
                        return Err(io::Error::other(format!(
                            "automatic merge conflicts with staged path {p:?}"
                        )));
                    }
                }
                // Preserve a later restore to the old lower or a new file
                // removed after capture. The latter has no whiteout yet.
                // Record both before installation changes the live view.
                let ctx = shared.read_ctx();
                let mut preserve = Vec::new();
                let mut checked = BTreeSet::new();
                for path in std::mem::take(&mut plan.preserve) {
                    match view.find(&ctx, path.as_bytes())? {
                        Some(Found::Lower(low)) if !low.kind.is_dir() && low.kind != EntryKind::Module => {
                            overlay::check_parent(ws, &view, path.as_bytes(), &mut checked)?;
                            preserve.push(path);
                        }
                        None if matches!(lookup_hit(store, &old_root, path.as_bytes())?, Hit::None) => {
                            preserve.push(path)
                        }
                        _ => {}
                    }
                }
                plan.preserve = preserve;
            }
        }
    }
    let incoming = intent
        .install
        .as_ref()
        .and_then(|plan| plan.commit.as_ref())
        .filter(|_| !recovering);

    let (mut dropped, mut kept, mut conflicts) = (Vec::new(), 0usize, Vec::new());
    let mut unchanged_times: Vec<(u64, u64)> = Vec::new();
    let mut live_upper = HashSet::new();
    let mut upper_dirs: Vec<Vec<u8>> = Vec::new();

    for (path, is_dir) in if overlay_only { Vec::new() } else { view.uppers() } {
        if incoming.is_some_and(|record| record.incoming.overlaps(&path, is_dir)) {
            return Err(io::Error::other(format!(
                "automatic merge conflicts with local path {:?}",
                String::from_utf8_lossy(&path)
            )));
        }
        if is_dir {
            upper_dirs.push(path);
            continue;
        }
        let old_hit = lookup_hit(store, &old_root, &path)?;
        let new_hit = lookup_hit(store, &new_root, &path)?;
        if old_hit == Hit::None && new_hit != Hit::None && intent.overlay.as_ref().is_some_and(|p| p.protect_untracked)
        {
            return Err(io::Error::other(format!(
                "untracked path would be overwritten: {:?}",
                String::from_utf8_lossy(&path)
            )));
        }
        let reset = mode == SyncMode::Reset;
        // The overwhelmingly common case during builds is an untracked
        // output in both trees. Do not stat these on every base move.
        let staged_addition = reset
            && old_hit == Hit::None
            && new_hit == Hit::None
            && intent
                .install
                .as_ref()
                .is_some_and(|plan| std::str::from_utf8(&path).is_ok_and(|p| plan.reset_tracked.contains(p)));
        if !staged_addition && matches!(old_hit, Hit::None | Hit::InSubmodule) && new_hit == old_hit {
            kept += 1;
            continue;
        }
        let (real, _hold) = ws.upper_path(&path)?;
        let meta = fs::symlink_metadata(&real)?;
        let same = match new_hit {
            Hit::Entry(low) if !low.kind.is_dir() && (reset || !view.has_whited_ancestor(&path)) => {
                let is_lfs = shared.lfs.rules_for_tree(store, &new_root)?.matches(&path);
                crate::workspace::same_blob_content_with_lfs(store, &real, &meta, low.kind, &low.oid, low.size, is_lfs)
                    .unwrap_or(false)
            }
            _ => false,
        };
        if !reset && meta.is_file() {
            // Keep mode preserves the existing regular file, including when
            // identical bytes move to lower. A linked file must stay in upper.
            live_upper.insert(path.clone());
        }
        let drop = if reset {
            staged_addition
                || !matches!(old_hit, Hit::None | Hit::InSubmodule)
                || !matches!(new_hit, Hit::None | Hit::InSubmodule)
        } else if same {
            meta.nlink() == 1
        } else {
            if !redo && new_hit != old_hit && new_hit != Hit::InSubmodule {
                conflicts.push(String::from_utf8_lossy(&path).into_owned());
            }
            false
        };
        if drop {
            if same {
                let at = (meta.mtime().max(0) as u64) * 1_000_000_000 + meta.mtime_nsec() as u64;
                unchanged_times.push((natural(&path), at));
            }
            dropped.push((path, matches!(new_hit, Hit::Entry(low) if !low.kind.is_dir())));
        } else {
            kept += 1;
        }
    }

    let gone: HashSet<&[u8]> = dropped.iter().map(|(p, _)| &p[..]).collect();
    let (mut restored, mut deleted) = (Vec::new(), 0usize);
    for path in if overlay_only { Vec::new() } else { view.whites() } {
        if incoming.is_some_and(|record| record.incoming.overlaps(&path, false)) {
            return Err(io::Error::other(format!(
                "automatic merge conflicts with local deletion {:?}",
                String::from_utf8_lossy(&path)
            )));
        }
        let new_hit = lookup_hit(store, &new_root, &path)?;
        let old_hit = lookup_hit(store, &old_root, &path)?;
        let keep = match mode {
            SyncMode::Reset => false,
            SyncMode::Keep if !matches!(new_hit, Hit::Entry(_)) || gone.contains(&path[..]) => false,
            SyncMode::Keep if redo || new_hit == old_hit => true,
            SyncMode::Keep => {
                conflicts.push(String::from_utf8_lossy(&path).into_owned());
                true
            }
        };
        if keep {
            deleted += 1;
        } else {
            restored.push(path);
        }
    }
    if !conflicts.is_empty() {
        conflicts.sort();
        return Ok(SyncOutcome::Conflicts(conflicts));
    }

    // Compute fallible tree diffs BEFORE mutating upper/white so an I/O error leaves workspace untouched.
    let mut changes = InvalChanges::default();
    let mut touched_files = Vec::new();
    diff_trees_inval(store, &old_root, &new_root, &mut Vec::new(), &mut changes, &mut touched_files)?;

    // Also identify any empty upper directories that should be pruned (either shadowed by a non-dir in
    // `new_root` or left empty in Reset mode when tracked in old/new trees).
    let mut candidate_empty_dirs = BTreeMap::new();
    for dir in &intent.cleanup_dirs {
        if !dir.is_empty() && view.has_dir(dir) {
            candidate_empty_dirs.insert(dir.clone(), 0);
        }
    }
    for dir in &upper_dirs {
        let new_hit = lookup_hit(store, &new_root, dir)?;
        let old_hit = lookup_hit(store, &old_root, dir)?;
        if mode == SyncMode::Keep && matches!(new_hit, Hit::Entry(low) if low.kind.is_dir()) {
            live_upper.insert(dir.clone());
        }
        let conflicts_with_file = matches!(new_hit, Hit::Blocked)
            || matches!(new_hit, Hit::Entry(low) if !low.kind.is_dir());
        let reset_tracked = mode == SyncMode::Reset
            && (!matches!(old_hit, Hit::None | Hit::InSubmodule)
                || !matches!(new_hit, Hit::None | Hit::InSubmodule));
        if conflicts_with_file || reset_tracked {
            candidate_empty_dirs.insert(dir.clone(), 0);
        }
    }

    let to_prune = plan_prunes(&view, &dropped, candidate_empty_dirs);
    for path in dropped.iter().map(|(p, _)| p).chain(&to_prune) {
        overlay::check_parent(ws, &view, path, &mut intent.cleanup_dirs)?;
    }
    let had_whites = mode == SyncMode::Reset && !view.whites().is_empty();
    let needs_overlay_mutation =
        !dropped.is_empty() || !restored.is_empty() || !to_prune.is_empty() || (mode == SyncMode::Reset && had_whites);

    let journal = recovering
        || needs_overlay_mutation
        || publication.is_some()
        || intent.install.is_some()
        || intent.overlay.is_some()
        || intent.checkout.is_some()
        || (ws.persist && (view.base != to_commit || old_root != new_root));
    let receipt = if recovering {
        ws.recovery_required.store(true, Ordering::Release);
        None
    } else if journal {
        begin_installation(ws, &mut intent, view.generation, publication)?
    } else {
        None
    };
    let preserved = match intent.install {
        Some(plan) => plan.install(shared, ws, &mut view, old_root != new_root && mode == SyncMode::Keep)?,
        None => Vec::new(),
    };

    let moved_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);

    // Even if cleanup fails partway through, invalidate every successful
    // edit before returning the error and leaving the workspace fenced.
    let cleanup = (|| -> io::Result<()> {
        for (path, still) in &dropped {
            crate::longpath::unlink(&ws.upper_dir, ws.upper_fd().raw(), path)?;
            view.remove_upper(path);
            ws.nodes.lock().unwrap().unlink_alias(path);
            touched_files.push(natural(path));
            if *still {
                changes.content(path);
            } else {
                changes.retype(path, false);
            }
        }
        for dir in to_prune {
            // Index installation may have materialized an edit under this directory.
            if view.has_dir(&dir) && view.upper_is_empty(&dir) {
                ws.remove_dir(&dir).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("cannot prune {:?}: {e}", String::from_utf8_lossy(&dir)),
                    )
                })?;
                view.remove_upper(&dir);
                match lookup_hit(store, &new_root, &dir).unwrap_or(Hit::None) {
                    Hit::Entry(low) if low.kind.is_dir() => changes.content(&dir),
                    _ => changes.retype(&dir, false),
                }
            }
        }
        for path in &restored {
            touched_files.push(natural(path));
            changes.name(path, false);
        }
        if had_whites {
            view.clear_whites();
        } else {
            for path in &restored {
                view.remove_white(path);
            }
        }
        if had_whites || !restored.is_empty() {
            ws.rewrite_whites(&view)?;
        }
        let mut time_updates: Vec<_> = touched_files.into_iter().map(|k| (k, moved_at)).collect();
        time_updates.extend(unchanged_times);
        ws.retime(&time_updates)
    })();

    // A base switch may change a lower inode's size/type. A kept regular
    // upper, however, still represents the same live file after publication.
    for path in &live_upper {
        changes.paths.remove(path);
        changes.names.remove(path);
        changes.retyped.remove(path);
    }
    if !overlay_only {
        let mut dirty = shared.dirty_mtime.lock().unwrap();
        dirty.retain(|id| (id >> HASH_BITS) != ws.slot);
    }
    let mut orphaned_inodes = Vec::new();
    if shared.writeback {
        let mut nodes = ws.nodes.lock().unwrap();
        let all_changed: Vec<Vec<u8>> = changes.paths.iter().cloned().collect();
        for p in &all_changed {
            changes.names.insert(p.clone());
            if let Some(id) = nodes.orphan(p, Orphan::Gone) {
                shared.files.close(id);
                orphaned_inodes.push(id);
            }
        }
    } else if !changes.retyped.is_empty() {
        let mut nodes = ws.nodes.lock().unwrap();
        for p in &changes.retyped {
            if let Some(id) = nodes.orphan(p, Orphan::Gone) {
                shared.files.close(id);
                orphaned_inodes.push(id);
            }
        }
    }
    if !overlay_only {
        shared.files.close_slot(ws.slot);
    }
    // A base reset (rewind or a paused rebase) and its overlay share one
    // generation. Notify the kernel even if only a prefix was installed.
    let result = (|| -> io::Result<()> {
        cleanup?;
        if let Some(plan) = &intent.overlay {
            overlay::apply_locked(
                shared,
                ws,
                &mut view,
                new_root,
                &plan.files,
                &mut changes,
                &mut orphaned_inodes,
            )?;
        }
        let files = intent.overlay.as_ref().map_or(&[][..], |plan| plan.files.as_slice());
        overlay::sync_files(ws, &view, files, &intent.cleanup_dirs, &preserved)?;
        if let Some(plan) = intent.overlay {
            plan.install_metadata(shared, ws)?;
        }
        if journal {
            // The generation is the replay cutoff. Persist metadata removals
            // as well as replacements before publishing that cutoff.
            transaction::sync_dir(&ws.dir)?;
        }
        // One meta.json replacement publishes the base and its branch together.
        // Keep the previous HEAD visible if the installation needs replay.
        {
            let mut branch = ws.target_ref.write().unwrap();
            let next = match intent.checkout {
                Some(Checkout::Attach(name)) => Some(name),
                Some(Checkout::Detach) => None,
                None => branch.clone(),
            };
            ws.save_head(to_commit, new_root, view.generation + 1, next.clone())?;
            *branch = next;
            view.base = to_commit;
            view.root = new_root;
            view.generation += 1;
        }
        if journal {
            transaction::remove(&ws.dir.join("pending.json"))?;
            if let Some(proof) = receipt {
                shared.meta.installed(&proof);
            }
            ws.recovery_required.store(false, Ordering::Release);
        }

        Ok(())
    })();
    let held = started.elapsed();
    drop(view);
    drop(gate);
    let told = tell_kernel(shared, ws, &changes, &orphaned_inodes);
    result?;
    Ok(SyncOutcome::Done(SyncReport {
        dropped: dropped.len(),
        kept,
        deleted,
        told,
        held,
    }))
}

/// Removes non-ignored untracked upper files directly inside `ws` (no FUSE re-entry through the mountpoint)
/// and invalidates their kernel dentries.
pub fn clean_untracked(shared: &Shared, ws: &Workspace) -> io::Result<usize> {
    if ws.readonly {
        return Ok(0);
    }
    // Sync cleans untracked files recursively, preserving pre-existing empty directories.
    let opts = CleanOpts {
        dirs: true,
        ..CleanOpts::default()
    };
    Ok(clean_workspace_inner(shared, ws, &opts, false)?.len())
}

#[derive(Default)]
pub struct CleanOpts {
    pub dry_run: bool,
    pub dirs: bool,
    pub include_ignored: bool,
    pub only_ignored: bool,
    pub git_paths: bool,
    pub nested_repos: bool,
    pub excludes: Vec<String>,
    pub prefix: String,
    pub paths: Vec<String>,
}

/// Workspace-scoped `git clean` / `giv clean`: lists (`dry_run=true`) or deletes untracked upper
/// files (and optionally untracked directories with `dirs=true`, ignored files with `include_ignored=true`),
/// never deleting files currently staged in `ws.staged`.
pub fn clean_workspace(shared: &Shared, ws: &Workspace, opts: &CleanOpts) -> io::Result<Vec<String>> {
    clean_workspace_inner(shared, ws, opts, opts.dirs)
}

fn clean_workspace_inner(
    shared: &Shared,
    ws: &Workspace,
    opts: &CleanOpts,
    include_empty_dirs: bool,
) -> io::Result<Vec<String>> {
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let gate = ws.gate.write().unwrap();
    ws.check_recovery()?;
    let mut view = ws.view.write().unwrap();
    let ig = crate::ignore::IgnoreRules::load_view(&shared.store, &view, Some(&ws.upper_dir))?;
    let mut staged_keys: HashSet<String> = ws.staged.read().unwrap().keys().cloned().collect();
    staged_keys.extend(ws.conflicts.read().unwrap().keys().cloned());

    let git_filter = crate::pathspec::Paths::query(&opts.paths, opts.git_paths)?;
    let mut excluded = crate::ignore::IgnoreRules::default();
    for rule in &opts.excludes {
        excluded.add_rules(&opts.prefix, rule);
    }
    let matches_filter = |rel: &str| -> bool {
        if opts.git_paths {
            return git_filter.matches(rel);
        }
        opts.paths.is_empty()
            || opts.paths.iter().any(|p| {
                let c = p.trim_matches('/');
                c.is_empty() || c == "." || rel == c || rel.starts_with(&format!("{c}/"))
            })
    };

    let mut removed_files: Vec<Vec<u8>> = Vec::new();
    let mut upper_dirs: Vec<Vec<u8>> = Vec::new();
    let uppers = view.uppers();
    // A nested checkout can have either a .git directory or a gitfile.
    // Protect both, including ignored metadata, unless Git received -ff.
    let mut protected = HashSet::new();
    if !opts.nested_repos {
        for (path, _) in &uppers {
            let (dir, name) = split(path);
            if name == b".git" {
                protected.insert(if dir.is_empty() { path.clone() } else { dir.to_vec() });
            }
        }
    }
    let in_repo = |mut path: &[u8]| {
        while !protected.is_empty() && !path.is_empty() {
            if protected.contains(path) {
                return true;
            }
            path = split(path).0;
        }
        false
    };
    for (path, is_dir) in uppers {
        if in_repo(&path) {
            continue;
        }
        if is_dir {
            upper_dirs.push(path);
            continue;
        }
        if lookup_hit(&shared.store, &view.root, &path)? != Hit::None {
            continue;
        }
        let rel = String::from_utf8_lossy(&path);
        if staged_keys.contains(rel.as_ref()) || excluded.is_ignored(&rel, false) {
            continue;
        }
        let is_ign = ig.is_ignored(&rel, false);
        if opts.only_ignored {
            if !is_ign {
                continue;
            }
        } else if !opts.include_ignored && is_ign {
            continue;
        }
        if !matches_filter(&rel) {
            continue;
        }
        if !opts.dirs {
            let parent = split(&path).0;
            if !parent.is_empty()
                && !matches!(lookup_hit(&shared.store, &view.root, parent)?, Hit::Entry(low) if low.kind.is_dir())
            {
                continue;
            }
        }
        removed_files.push(path);
    }

    // Track originally-empty untracked directories when `-d` is passed.
    let mut empty_untracked_dirs: Vec<Vec<u8>> = Vec::new();
    if include_empty_dirs {
        for dir in &upper_dirs {
            if lookup_hit(&shared.store, &view.root, dir)? != Hit::None {
                continue;
            }
            if !view.upper_is_empty(dir) {
                continue;
            }
            let rel = String::from_utf8_lossy(dir);
            if excluded.is_ignored(&rel, true) {
                continue;
            }
            let is_ign = ig.is_ignored(&rel, true);
            if opts.only_ignored {
                if !is_ign {
                    continue;
                }
            } else if !opts.include_ignored && is_ign {
                continue;
            }
            if !matches_filter(&rel) {
                continue;
            }
            empty_untracked_dirs.push(dir.clone());
        }
    }

    removed_files.sort();
    empty_untracked_dirs.sort();

    let mut reported: Vec<String> = removed_files
        .iter()
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    for d in &empty_untracked_dirs {
        reported.push(format!("{}/", String::from_utf8_lossy(d)));
    }
    reported.sort();

    if opts.dry_run || (removed_files.is_empty() && empty_untracked_dirs.is_empty()) {
        return Ok(reported);
    }

    let mut changes = InvalChanges::default();
    let mut emptied: BTreeMap<usize, HashSet<Vec<u8>>> = BTreeMap::new();
    let depth = |dir: &[u8]| dir.iter().filter(|&&b| b == b'/').count() + 1;

    // A partial clean must invalidate the successful removals even if a later
    // unlink fails. Never hide a failed removal from the live overlay.
    let mut invalidated = Vec::new();
    let result = (|| -> io::Result<()> {
        ws.check_upper_dir(&view, b"")?;
        let upper = ws.upper_fd();
        for path in &removed_files {
            crate::longpath::unlink(&ws.upper_dir, upper.raw(), path).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("cannot clean {:?}: {e}", String::from_utf8_lossy(path)),
                )
            })?;
            view.remove_upper(path);
            let mut nodes = ws.nodes.lock().unwrap();
            if let Some(id) = nodes.peek(path) {
                invalidated.push(id);
                if !nodes.unlink_alias(path) {
                    nodes.orphan(path, Orphan::Gone);
                    shared.files.close(id);
                }
            }
            changes.name(path, false);
            let dir = split(path).0;
            if !dir.is_empty() {
                emptied.entry(depth(dir)).or_default().insert(dir.to_vec());
            }
        }
        for dir in &empty_untracked_dirs {
            emptied.entry(depth(dir)).or_default().insert(dir.clone());
        }

        while let Some((_, level)) = emptied.pop_last() {
            for dir in level {
                let rel = String::from_utf8_lossy(&dir);
                if !matches_filter(&rel) || excluded.is_ignored(&rel, true) || rel == opts.prefix {
                    continue;
                }
                if view.has_dir(&dir) && view.upper_is_empty(&dir) {
                    let lower = lookup_hit(&shared.store, &view.root, &dir)?;
                    ws.remove_dir(&dir)
                        .map_err(|e| io::Error::new(e.kind(), format!("cannot clean {rel:?}: {e}")))?;
                    view.remove_upper(&dir);
                    let above = split(&dir).0;
                    if !above.is_empty() {
                        emptied.entry(depth(above)).or_default().insert(above.to_vec());
                    }
                    match lower {
                        Hit::Entry(low) if low.kind.is_dir() => changes.content(&dir),
                        _ => {
                            ws.nodes.lock().unwrap().orphan(&dir, Orphan::Gone);
                            changes.name(&dir, false);
                        }
                    }
                }
            }
        }
        Ok(())
    })();
    drop(view);
    drop(gate);
    tell_kernel(shared, ws, &changes, &invalidated);
    result?;
    Ok(reported)
}
