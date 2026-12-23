//! Workspace lifecycle, snapshot, commit, staging, restore, stash, interactive merge/cherry-pick,
//! and conflict-resolution RPC handlers.

use super::{
    bad, ensure_snapshot_tree, find_ws, flag, ms, normalize_branch_ref, opt_str, pin_ephemeral_root, req_str,
    resolve_rev_spec, sanitize_author, str_list, strip_invalid_rewritten_headers, validate_ws_name,
};
use crate::fs::Shared;
use crate::merge;
use crate::meta::{now_unix, ChangeRevision, RefUpdate, RevisionEdit, RevisionKind, SnapshotDelta, StashEntry};
use crate::oid::Oid;
use crate::setbase::{self, CherryPickState, Operation, OverlayOp, OverlayPlan, RebaseState, SyncMode, SyncOutcome};
use crate::store::{CommitObj, EntryKind, TreePatch};
use crate::workspace::{ConflictEntry, SnapshotPaths, StagedEntry, StatusKind, Workspace};
use fuser::INodeNo;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

#[cfg(test)]
mod change_tests;

fn kind_from_mode(mode: Option<u32>) -> EntryKind {
    match mode.unwrap_or(0o100644) {
        0o100755 => EntryKind::Exec,
        0o120000 => EntryKind::Link,
        0o160000 => EntryKind::Module,
        0o040000 => EntryKind::Dir,
        _ => EntryKind::File,
    }
}

#[derive(serde::Deserialize)]
struct MergeHead {
    oid: Oid,
}

fn read_merge_head(ws: &Workspace) -> io::Result<Option<Oid>> {
    Ok(crate::workspace::read_optional_json::<MergeHead>(&ws.dir, "merge_head.json")?.map(|head| head.oid))
}

fn read_cherry_pick_head(ws: &Workspace) -> io::Result<Option<CherryPickState>> {
    crate::workspace::read_optional_json(&ws.dir, "cherry_pick_head.json")
}

fn read_rebase_state(ws: &Workspace) -> io::Result<Option<RebaseState>> {
    crate::workspace::read_optional_json(&ws.dir, "rebase_state.json")
}

pub(super) fn validate_operation_state(ws: &Workspace) -> io::Result<()> {
    operation_roots(&ws.dir, &mut Default::default())
}

pub(crate) fn operation_roots(dir: &std::path::Path, roots: &mut crate::gc::Roots) -> io::Result<()> {
    use crate::workspace::read_optional_json;
    if let Some(head) = read_optional_json::<MergeHead>(dir, "merge_head.json")? {
        roots.commits.push(head.oid);
    }
    if let Some(head) = read_optional_json::<CherryPickState>(dir, "cherry_pick_head.json")? {
        roots.commits.push(head.oid);
    }
    if let Some(state) = read_optional_json::<RebaseState>(dir, "rebase_state.json")? {
        state.add_roots(roots);
    }
    Ok(())
}


fn read_live_ws_bytes(shared: &Shared, ws: &Workspace, root_tree: &Oid, path: &[u8]) -> io::Result<Option<(EntryKind, Vec<u8>)>> {
    let view = ws.view.read().unwrap();
    let ctx = shared.read_ctx();
    match view.find(&ctx, path)? {
        None | Some(crate::workspace::Found::GivMarker) | Some(crate::workspace::Found::GivVirtual { .. }) => Ok(None),
        Some(crate::workspace::Found::Upper { dir: true, .. }) => Ok(None),
        Some(crate::workspace::Found::Upper { dir: false, .. }) => {
            let real = ws.real(path);
            let md = fs::symlink_metadata(&real)?;
            if md.file_type().is_symlink() {
                let target = fs::read_link(&real)?;
                Ok(Some((EntryKind::Link, target.as_os_str().as_bytes().to_vec())))
            } else if md.is_file() {
                use std::os::unix::fs::MetadataExt;
                let kind = if (md.mode() & 0o100) != 0 {
                    EntryKind::Exec
                } else {
                    EntryKind::File
                };
                Ok(Some((kind, fs::read(&real)?)))
            } else {
                Ok(None)
            }
        }
        Some(crate::workspace::Found::Lower(low)) => {
            if low.kind.is_dir() || low.kind == EntryKind::Module {
                return Ok(None);
            }
            if low.lfs {
                let raw = ctx.blob(low.store_id, &low.oid)?;
                if let Some(ptr) = crate::lfs::parse_pointer(&raw) {
                    if let Some(p) = shared.lfs.object_path(&ptr.sha256) {
                        return Ok(Some((low.kind, fs::read(p)?)));
                    }
                }
            }
            let _ = root_tree;
            Ok(Some((low.kind, ctx.blob(low.store_id, &low.oid)?.to_vec())))
        }
    }
}

fn read_tree_blob(shared: &Shared, tree: Option<&Oid>, path: &[u8]) -> io::Result<Option<(EntryKind, Oid, Vec<u8>)>> {
    let Some(t) = tree else {
        return Ok(None);
    };
    let Some(e) = shared.store.lookup_path_shallow(t, path)? else {
        return Ok(None);
    };
    if e.kind.is_dir() || e.kind == EntryKind::Module {
        return Ok(None);
    }
    let data = shared.store.blob(&e.oid)?.to_vec();
    Ok(Some((e.kind, e.oid, data)))
}

/// Loads one side of a [`merge::MergeConflict`], preferring the tree lookup at `path` when the
/// OID matches (or wasn't specified) and falling back to loading the blob directly by OID for
/// rename / directory-rename conflicts whose source blob lived at a different path.
fn load_conflict_side(
    shared: &Shared,
    tree: Option<&Oid>,
    path: &[u8],
    oid_opt: Option<Oid>,
    kind_hint: Option<EntryKind>,
) -> io::Result<Option<(EntryKind, Oid, Vec<u8>)>> {
    if let Some(found) = read_tree_blob(shared, tree, path)? {
        if oid_opt.is_none() || oid_opt == Some(found.1) {
            return Ok(Some(found));
        }
    }
    let Some(oid) = oid_opt else {
        return Ok(None);
    };
    let (obj_kind, _) = shared.store.object_header(&oid)?;
    if obj_kind != crate::oid::ObjKind::Blob {
        return Ok(None);
    }
    let kind = kind_hint.unwrap_or(EntryKind::File);
    let data = shared.store.blob(&oid)?.to_vec();
    Ok(Some((kind, oid, data)))
}

/// Materializes a [`merge::MergeConflict`] into the workspace overlay without losing rename or
/// directory-rename conflict records (whose blobs may come from a different path than `c.path`).
#[allow(clippy::too_many_arguments)]
fn materialize_merge_conflict(
    shared: &Shared,
    c: &merge::MergeConflict,
    base_tree: Option<&Oid>,
    ours_tree: Option<&Oid>,
    theirs_tree: Option<&Oid>,
    ours_label: &str,
    theirs_label: &str,
) -> io::Result<(Option<OverlayOp>, ConflictEntry)> {
    let pb = c.path.as_bytes();
    let modes = [c.base_kind, c.ours_kind, c.theirs_kind].map(|k| k.map(EntryKind::git_mode));
    let ours_is_dir = ours_tree
        .and_then(|t| shared.store.lookup_path_shallow(t, pb).ok().flatten())
        .is_some_and(|e| e.kind.is_dir());
    if ours_is_dir || c.rename_targets.is_some() {
        return Ok((
            None,
            ConflictEntry {
                rename_targets: c.rename_targets.clone(),
                modes,
                path: c.path.clone(),
                reason: c.reason.clone(),
                base: c.base,
                ours: c.ours,
                theirs: c.theirs,
            },
        ));
    }

    let base = load_conflict_side(shared, base_tree, pb, c.base, c.base_kind)?;
    let ours = load_conflict_side(shared, ours_tree, pb, c.ours, c.ours_kind)?
        .map(|(k, id, b)| (k, Some(id), b));
    let theirs = load_conflict_side(shared, theirs_tree, pb, c.theirs, c.theirs_kind)?;
    let has_blob = ours.is_some() || theirs.is_some();
    let (op, ce_opt) = resolve_3way_path_to_overlay(shared, &c.path, base, ours, theirs, ours_label, theirs_label)?;
    let overlay_op = if has_blob || (c.ours.is_none() && c.theirs.is_none()) {
        Some(op)
    } else {
        None
    };
    let ce = match ce_opt {
        Some(mut entry) => {
            if !c.reason.is_empty() && c.reason != "content conflict" && c.reason != "add/add conflict" {
                entry.reason = c.reason.clone();
            }
            entry
        }
        None => ConflictEntry {
            rename_targets: None,
            modes,
            path: c.path.clone(),
            reason: c.reason.clone(),
            base: c.base,
            ours: c.ours,
            theirs: c.theirs,
        },
    };
    Ok((overlay_op, ce))
}

/// Computes `OverlayOp`s and optional `ConflictEntry` for a single 3-way conflicted path.
#[allow(clippy::too_many_arguments)]
fn resolve_3way_path_to_overlay(
    shared: &Shared,
    path: &str,
    base: Option<(EntryKind, Oid, Vec<u8>)>,
    ours: Option<(EntryKind, Option<Oid>, Vec<u8>)>,
    theirs: Option<(EntryKind, Oid, Vec<u8>)>,
    ours_label: &str,
    theirs_label: &str,
) -> io::Result<(OverlayOp, Option<ConflictEntry>)> {
    let path_bytes = path.as_bytes().to_vec();
    // An unchanged side cannot conflict with a deletion or a type change.
    // Compare the mode as well as the bytes before attempting a text merge.
    if let (Some((base_kind, _, original)), Some((kind, _, local))) = (&base, &ours) {
        if base_kind == kind && original == local {
            let op = match theirs {
                Some((kind, _, data)) => OverlayOp::Write {
                    path: path_bytes,
                    kind,
                    data,
                },
                None => OverlayOp::Delete { path: path_bytes },
            };
            return Ok((op, None));
        }
    }
    let modes = [
        base.as_ref().map(|e| e.0.git_mode()),
        ours.as_ref().map(|e| e.0.git_mode()),
        theirs.as_ref().map(|e| e.0.git_mode()),
    ];
    match (base, ours, theirs) {
        // Both sides deleted -> delete.
        (_, None, None) => Ok((OverlayOp::Delete { path: path_bytes }, None)),

        // Ours deleted, theirs modified -> modify/delete conflict (keep theirs bytes with conflict record).
        (Some((_, b_oid, _)), None, Some((t_kind, t_oid, t_bytes))) => {
            let ce = ConflictEntry {
                rename_targets: None,
                modes,
                path: path.to_string(),
                reason: "modify/delete (deleted locally, modified remotely)".into(),
                base: Some(b_oid),
                ours: None,
                theirs: Some(t_oid),
            };
            Ok((
                OverlayOp::Write {
                    path: path_bytes,
                    kind: t_kind,
                    data: t_bytes,
                },
                Some(ce),
            ))
        }

        // Ours modified, theirs deleted -> modify/delete conflict (keep ours bytes with conflict record).
        (Some((_, b_oid, _)), Some((o_kind, o_oid, o_bytes)), None) => {
            let stored_ours = match o_oid {
                Some(id) => Some(id),
                None => Some(shared.store.write_blob(&o_bytes)?),
            };
            let ce = ConflictEntry {
                rename_targets: None,
                modes,
                path: path.to_string(),
                reason: "modify/delete (modified locally, deleted remotely)".into(),
                base: Some(b_oid),
                ours: stored_ours,
                theirs: None,
            };
            Ok((
                OverlayOp::Write {
                    path: path_bytes,
                    kind: o_kind,
                    data: o_bytes,
                },
                Some(ce),
            ))
        }

        // Only theirs added (not in base or ours).
        (None, None, Some((t_kind, _, t_bytes))) => Ok((
            OverlayOp::Write {
                path: path_bytes,
                kind: t_kind,
                data: t_bytes,
            },
            None,
        )),

        // Only ours exists (not in base or theirs).
        (None, Some((o_kind, _, o_bytes)), None) => Ok((
            OverlayOp::Write {
                path: path_bytes,
                kind: o_kind,
                data: o_bytes,
            },
            None,
        )),

        // Both sides present (either modify/modify or add/add).
        (b_opt, Some((o_kind, o_oid, o_bytes)), Some((t_kind, t_oid, t_bytes))) => {
            if o_kind == t_kind && o_bytes == t_bytes {
                return Ok((
                    OverlayOp::Write {
                        path: path_bytes,
                        kind: o_kind,
                        data: o_bytes,
                    },
                    None,
                ));
            }
            let b_oid = b_opt.as_ref().map(|(_, id, _)| *id);
            let b_bytes = b_opt.as_ref().map(|(_, _, b)| b.as_slice()).unwrap_or(b"");
            if o_kind == EntryKind::Link || t_kind == EntryKind::Link {
                let stored_ours = match o_oid {
                    Some(id) => Some(id),
                    None => Some(shared.store.write_blob(&o_bytes)?),
                };
                let ce = ConflictEntry {
                    rename_targets: None,
                    modes,
                    path: path.to_string(),
                    reason: "symlink conflict".into(),
                    base: b_oid,
                    ours: stored_ours,
                    theirs: Some(t_oid),
                };
                return Ok((
                    OverlayOp::Write {
                        path: path_bytes,
                        kind: o_kind,
                        data: o_bytes,
                    },
                    Some(ce),
                ));
            }
            let (merged, conflicted) =
                merge::merge_blobs_3way_marked(b_bytes, &o_bytes, &t_bytes, ours_label, theirs_label);
            let kind = if o_kind == EntryKind::Exec || t_kind == EntryKind::Exec {
                EntryKind::Exec
            } else {
                EntryKind::File
            };
            let ce = if conflicted {
                let stored_ours = match o_oid {
                    Some(id) => Some(id),
                    None => Some(shared.store.write_blob(&o_bytes)?),
                };
                Some(ConflictEntry {
                    rename_targets: None,
                    modes,
                    path: path.to_string(),
                    reason: if b_oid.is_some() {
                        "content conflict".into()
                    } else {
                        "add/add conflict".into()
                    },
                    base: b_oid,
                    ours: stored_ours,
                    theirs: Some(t_oid),
                })
            } else {
                None
            };
            Ok((
                OverlayOp::Write {
                    path: path_bytes,
                    kind,
                    data: merged,
                },
                ce,
            ))
        }
    }
}

struct PendingNameGuard<'a> {
    shared: &'a Shared,
    name: String,
}

impl Drop for PendingNameGuard<'_> {
    fn drop(&mut self) {
        self.shared.table.write().unwrap().pending.remove(&self.name);
    }
}

fn copy_file_cow(src: &std::path::Path, dst: &std::path::Path) -> io::Result<bool> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let mut src_f = fs::File::open(src)?;
    let src_md = src_f.metadata()?;
    let mode = src_md.mode() & 0o7777;
    let mut dst_f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(dst)?;

    let mut reflinked = false;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // Linux FICLONE (`_IOW(0x94, 9, int)` = 0x40049409) for instant CoW reflink when supported.
        const FICLONE: libc::Ioctl = 0x4004_9409 as libc::Ioctl;
        let rc = unsafe { libc::ioctl(dst_f.as_raw_fd(), FICLONE, src_f.as_raw_fd()) };
        if rc == 0 {
            reflinked = true;
        }
    }
    if !reflinked {
        io::copy(&mut src_f, &mut dst_f)?;
    }
    dst_f.set_permissions(fs::Permissions::from_mode(mode))?;
    if let Ok(mtime) = src_md.modified() {
        let _ = dst_f.set_modified(mtime);
    }
    dst_f.sync_all()?;
    Ok(reflinked)
}

// Only complete workspaces enter ws/. Unacknowledged publication may survive
// a crash, but it must always be reopenable and reference an existing branch.
fn publish_workspace(shared: &Shared, mut ws: Workspace, final_dir: PathBuf) -> io::Result<Arc<Workspace>> {
    let physical = ws.persist || !ws.readonly;
    if physical {
        ws.sync_state()?;
        let source = ws.dir.strip_prefix(&shared.state).map_err(io::Error::other)?;
        let target = final_dir.strip_prefix(&shared.state).map_err(io::Error::other)?;
        crate::longpath::rename_rel(
            &shared.state,
            None,
            source.as_os_str().as_bytes(),
            target.as_os_str().as_bytes(),
            libc::RENAME_NOREPLACE,
        )?;
    }
    ws.dir = final_dir;
    ws.upper_dir = ws.dir.join("upper");
    let durable = || -> io::Result<()> {
        if physical {
            // The unpublished workspace was fully synced before rename and
            // has no writers. Only the moved directory and its two parents
            // changed; do not rescan and resync unchanged contents here.
            crate::transaction::sync_dir(&ws.dir)?;
            crate::transaction::sync_dir(ws.dir.parent().unwrap())?;
            crate::transaction::sync_dir(&shared.state.join(super::SCRATCH_ROOT))?;
        }
        Ok(())
    };
    let result = durable();
    if result.is_err() {
        // Keep visible publication registered and fenced, including its branch
        // attachment. Neither a retry nor ref deletion may reuse it before recovery.
        ws.recovery_required.store(true, Ordering::Release);
    }
    let ws = Arc::new(ws);
    {
        let mut tbl = shared.table.write().unwrap();
        tbl.by_name.insert(ws.name.clone(), ws.slot);
        tbl.by_token.insert(ws.token.clone(), ws.slot);
        tbl.by_slot.insert(ws.slot, ws.clone());
    }
    shared.changed_list();
    if let Some(n) = shared.notifier.get() {
        let _ = n.inval_entry(INodeNo(1), OsStr::new(&ws.name));
    }
    result?;
    Ok(ws)
}

pub(crate) fn op_ws_create(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    validate_ws_name(name)?;
    let scratch = flag(req, "scratch");
    let explicit_readonly = req.get("readonly").and_then(Value::as_bool);
    if shared.daemon_readonly && !scratch && explicit_readonly == Some(false) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "readonly givd refuses writable workspaces unless scratch=true",
        ));
    }
    let readonly = if shared.daemon_readonly && !scratch {
        true
    } else {
        explicit_readonly.unwrap_or(false)
    };
    let human = flag(req, "human") && !readonly && !shared.daemon_readonly;
    let persist = !shared.daemon_readonly && !scratch && req.get("persist").and_then(Value::as_bool).unwrap_or(true);
    let target_ref = opt_str(req, "target_ref")
        .or_else(|| opt_str(req, "branch"))
        .map(normalize_branch_ref);

    let (base, root, snap_id) = if let Some(sid) = opt_str(req, "snapshot") {
        let mut snap_opt = shared.meta.get_snapshot(sid);
        if snap_opt.is_none() && shared.daemon_readonly {
            let _ = shared.meta.refresh();
            let _ = shared.store.refresh();
            snap_opt = shared.meta.get_snapshot(sid);
        }
        let snap = snap_opt
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
        let tree = if shared.daemon_readonly {
            snap.tree_oid.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("snapshot `{sid}` has no materialized tree_oid"),
                )
            })?
        } else {
            ensure_snapshot_tree(shared, &snap)?
        };
        (snap.base_commit, tree, Some(snap.id))
    } else {
        let explicit_rev = opt_str(req, "base").or_else(|| opt_str(req, "rev"));
        let rev_spec = if let Some(r) = explicit_rev {
            r.to_string()
        } else if let Some(ref tr) = target_ref {
            if shared.meta.get_ref(tr).is_some() {
                tr.clone()
            } else {
                shared.meta.default_ref()
            }
        } else {
            shared.meta.default_ref()
        };
        let oid = match resolve_rev_spec(shared, None, &rev_spec) {
            Ok(o) => o,
            Err(_) if shared.daemon_readonly => {
                let _ = shared.meta.refresh();
                let _ = shared.store.refresh();
                resolve_rev_spec(shared, None, &rev_spec)?
            }
            Err(e) => return Err(e),
        };
        let tree = shared.store.commit_tree(&oid)?;
        (oid, tree, None)
    };

    let initial_sparse = {
        let include = str_list(req, "sparse_include").unwrap_or_default();
        let exclude = str_list(req, "sparse_exclude").unwrap_or_default();
        let sp = crate::workspace::SparseSpec { include, exclude }.normalized();
        sp.is_active().then_some(sp)
    };

    // Bounded breadth-first tree preload: warms small/medium repos (<= 256 dirs) or the active
    // sparse subtree in parallel, while keeping million-file monorepos O(1) at workspace creation
    // and decoding deeper subtrees lazily on demand through `ObjectStore::tree`.
    shared.store.load_trees_bounded(
        &root,
        crate::store::configured_preload_trees(),
        initial_sparse.as_ref(),
        shared.threads,
    )?;

    // Reserve name + slot under write lock before creating directory to eliminate TOCTOU duplicate creation.
    let (slot, ws_dir) = {
        let mut tbl = shared.table.write().unwrap();
        if tbl.by_name.contains_key(name) || tbl.pending.contains(name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("workspace `{name}` already exists"),
            ));
        }
        tbl.pending.insert(name.to_string());
        let slot = match tbl.alloc_slot() {
            Ok(s) => s,
            Err(e) => {
                tbl.pending.remove(name);
                return Err(e);
            }
        };
        let ws_dir = shared
            .state
            .join(if persist { "ws" } else { super::SCRATCH_ROOT })
            .join(name);
        (slot, ws_dir)
    };
    let _pending_guard = PendingNameGuard {
        shared,
        name: name.to_string(),
    };

    let token = crate::workspace::generate_token(name, slot);
    let marker = shared.marker_json(name, readonly, human, &token);
    let ws = Workspace::create(
        name.to_string(),
        slot,
        shared.state.join(super::SCRATCH_ROOT).join(format!(".create-{slot}")),
        base,
        root,
        readonly,
        human,
        persist,
        None,
        snap_id.clone(),
        target_ref.clone(),
        token,
        marker,
        shared.paths.clone(),
    )?;
    let initialize = || -> io::Result<()> {
        if let Some(ref sp) = initial_sparse {
            ws.view.write().unwrap().sparse = Some(sp.clone());
            ws.save_sparse(Some(sp))?;
        }
        if let Some(ref tr) = target_ref {
            if shared.meta.get_ref(tr).is_none() {
                if readonly || shared.daemon_readonly {
                    return Err(bad(format!("missing branch: {tr}")));
                }
                shared.meta.create_ref(tr, base, name, json!({ "workspace": name }))?;
            }
        }
        Ok(())
    };
    if let Err(e) = initialize() {
        if ws.persist || !ws.readonly {
            let _ = fs::remove_dir_all(&ws.dir);
        }
        return Err(e);
    }
    let ws = publish_workspace(shared, ws, ws_dir)?;
    if flag(req, "trace_reads") {
        ws.enable_trace(true, true);
    }

    Ok(json!({
        "name": name,
        "path": shared.mount.join(name),
        "base": base,
        "root": root,
        "readonly": readonly,
        "human": human,
        "target_ref": target_ref,
        "snapshot_id": snap_id,
        "ms": ms(started),
    }))
}

/// Zero-copy dirty workspace fork: shares the immutable pack-slab lower tree with `src` and
/// clones only dirty `upper/` files (preferring Linux `FICLONE` CoW reflinks), `white.log`,
/// `staged.json`, `conflicts.json`, `sparse.json`, and `times.log`.
///
/// The clone does NOT inherit `src`'s `change_id` (so committing in `dst` starts an independent CL)
/// and starts detached unless `--branch` / `target_ref` is explicitly requested.
pub(crate) fn op_ws_clone(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let src_name = opt_str(req, "src")
        .or_else(|| opt_str(req, "from"))
        .ok_or_else(|| bad("src workspace is required"))?;
    let dst_name = opt_str(req, "name")
        .or_else(|| opt_str(req, "dst"))
        .ok_or_else(|| bad("destination workspace name is required"))?;
    validate_ws_name(dst_name)?;
    if src_name == dst_name {
        return Err(bad("source and destination workspace cannot be the same"));
    }

    let readonly = flag(req, "readonly");
    if shared.daemon_readonly && !readonly {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "readonly givd refuses writable workspace clones unless readonly=true",
        ));
    }
    let exclude_ignored = flag(req, "exclude_ignored");
    let target_ref = opt_str(req, "target_ref")
        .or_else(|| opt_str(req, "branch"))
        .filter(|s| !s.is_empty())
        .map(normalize_branch_ref);

    let src_ws = find_ws(shared, src_name)?;
    let human = req
        .get("human")
        .and_then(Value::as_bool)
        .unwrap_or(src_ws.human)
        && !readonly
        && !shared.daemon_readonly;
    let persist = !shared.daemon_readonly && req.get("persist").and_then(Value::as_bool).unwrap_or(true);

    let _commit = src_ws.commit_lock.lock().unwrap();
    src_ws.check_recovery()?;
    src_ws.check_writeback(false)?;
    // Snapshot takes the source gate itself.
    let readonly_snap: Option<(Oid, Oid, Option<String>)> = if readonly {
        let (base, root, is_dirty) = {
            let v = src_ws.view.read().unwrap();
            let (f, _, w) = v.counts();
            (v.base, v.root, f > 0 || w > 0)
        };
        if is_dirty {
            if shared.daemon_readonly {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cannot snapshot dirty workspace on a --readonly givd",
                ));
            }
            let ctx = shared.read_ctx();
            let snap = src_ws.snapshot(&ctx, &shared.meta, Some(format!("clone:{dst_name}")), true)?;
            let tree = ensure_snapshot_tree(shared, &snap)?;
            Some((snap.base_commit, tree, Some(snap.id)))
        } else {
            Some((base, root, None))
        }
    } else {
        None
    };

    // Reserve destination name + slot atomically before touching disk.
    let (slot, ws_dir) = {
        let mut tbl = shared.table.write().unwrap();
        if tbl.by_name.contains_key(dst_name) || tbl.pending.contains(dst_name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("workspace `{dst_name}` already exists"),
            ));
        }
        tbl.pending.insert(dst_name.to_string());
        let slot = match tbl.alloc_slot() {
            Ok(s) => s,
            Err(e) => {
                tbl.pending.remove(dst_name);
                return Err(e);
            }
        };
        let ws_dir = shared
            .state
            .join(if persist { "ws" } else { super::SCRATCH_ROOT })
            .join(dst_name);
        (slot, ws_dir)
    };
    let _pending_guard = PendingNameGuard {
        shared,
        name: dst_name.to_string(),
    };

    let token = crate::workspace::generate_token(dst_name, slot);
    let marker = shared.marker_json(dst_name, readonly, human, &token);

    if let Some((base, root, snap_id)) = readonly_snap {
        let sparse = src_ws.view.read().unwrap().sparse.clone();
        let ws = Workspace::create(
            dst_name.to_string(),
            slot,
            shared.state.join(super::SCRATCH_ROOT).join(format!(".clone-{slot}")),
            base,
            root,
            true,
            false,
            persist,
            None,
            snap_id.clone(),
            None,
            token,
            marker,
            shared.paths.clone(),
        )?;
        if let Some(ref sp) = sparse {
            ws.view.write().unwrap().sparse = Some(sp.clone());
            ws.save_sparse(Some(sp))?;
        }
        publish_workspace(shared, ws, ws_dir)?;
        return Ok(json!({
            "name": dst_name,
            "cloned_from": src_name,
            "path": shared.mount.join(dst_name),
            "base": base,
            "root": root,
            "readonly": true,
            "human": false,
            "target_ref": null,
            "snapshot_id": snap_id,
            "upper_files": 0,
            "reflinked_files": 0,
            "whiteouts": 0,
            "staged_count": 0,
            "ms": ms(started),
        }));
    }

    // FUSE mutations take the shared gate. Exclude them through the last copy.
    let _src_gate = src_ws.gate.write().unwrap();
    src_ws.check_recovery()?;
    src_ws.check_writeback(false)?;

    let (base, root, sparse, mut uppers, whites, ignore_rules) = {
        let v = src_ws.view.read().unwrap();
        src_ws.check_upper_dir(&v, b"")?;
        let ig = if exclude_ignored {
            Some(crate::ignore::IgnoreRules::load_view(
                &shared.store,
                &v,
                Some(&src_ws.upper_dir),
            )?)
        } else {
            None
        };
        (v.base, v.root, v.sparse.clone(), v.uppers(), v.whites(), ig)
    };
    let staged = src_ws.staged.read().unwrap().clone();
    let conflicts = src_ws.conflicts.read().unwrap().clone();
    let times_snapshot: Vec<(u64, u64)> = src_ws.times.read().unwrap().iter().map(|(&k, &v)| (k, v)).collect();
    let staged_count = staged.len();
    let whites_count = whites.len();

    // A crash during population must never publish a partial persistent clone.
    let temporary = format!("{}/.clone-{slot}", super::SCRATCH_ROOT);
    let dst_ws = Workspace::create(
        dst_name.to_string(),
        slot,
        shared.state.join(&temporary),
        base,
        root,
        false,
        human,
        persist,
        None,
        None,
        target_ref.clone(),
        token,
        marker,
        shared.paths.clone(),
    )?;

    let populate = || -> io::Result<(usize, usize)> {
        let mut dst_view = dst_ws.view.write().unwrap();
        if let Some(ref sp) = sparse {
            dst_view.sparse = Some(sp.clone());
            dst_ws.save_sparse(Some(sp))?;
        }

        // Process directories (shallowest first) before files/symlinks.
        uppers.sort_by(|(pa, da), (pb, db)| {
            db.cmp(da)
                .then_with(|| pa.len().cmp(&pb.len()))
                .then_with(|| pa.cmp(pb))
        });

        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut dir_modes = Vec::new();
        let mut protected = HashSet::new();
        if exclude_ignored {
            for path in staged.keys().chain(conflicts.keys()) {
                let mut rel = path.as_bytes();
                while !rel.is_empty() {
                    protected.insert(rel.to_vec());
                    rel = crate::workspace::split(rel).0;
                }
            }
        }
        let mut skipped_dirs: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        let mut copied_files = 0usize;
        let mut reflinked_files = 0usize;

        for (rel_path, is_dir) in &uppers {
            if crate::workspace::split(rel_path)
                .1
                .starts_with(crate::workspace::HIDDEN)
            {
                continue;
            }
            if let Some(ref ig) = ignore_rules {
                let under_skipped = skipped_dirs
                    .iter()
                    .any(|sd| crate::workspace::within(rel_path, sd));
                if under_skipped {
                    continue;
                }
                let p_str = String::from_utf8_lossy(rel_path);
                if !protected.contains(rel_path)
                    && ig.is_ignored(&p_str, *is_dir)
                    && shared.store.lookup_path_shallow(&root, rel_path)?.is_none()
                {
                    if *is_dir {
                        skipped_dirs.insert(rel_path.clone());
                    }
                    continue;
                }
            }

            let (src_real, _src_parent) = src_ws.upper_path(rel_path)?;
            let md = fs::symlink_metadata(&src_real).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("cannot clone upper path {:?}: {e}", String::from_utf8_lossy(rel_path)),
                )
            })?;
            if md.is_dir() != *is_dir {
                return Err(bad(format!(
                    "upper path changed type: {:?}",
                    String::from_utf8_lossy(rel_path)
                )));
            }
            let (dst_real, _dst_parent) = dst_ws.upper_path(rel_path)?;
            if *is_dir {
                fs::create_dir(&dst_real)?;
                dir_modes.push((rel_path.as_slice(), md.mode() & 0o7777));
            } else {
                if md.file_type().is_symlink() {
                    std::os::unix::fs::symlink(fs::read_link(&src_real)?, &dst_real)?;
                } else if md.is_file() {
                    if copy_file_cow(&src_real, &dst_real)? {
                        reflinked_files += 1;
                    }
                } else {
                    return Err(bad(format!(
                        "cannot clone special file {:?}",
                        String::from_utf8_lossy(rel_path)
                    )));
                }
                copied_files += 1;
            }
            dst_view.add_upper(rel_path, *is_dir);
        }

        // Set restrictive modes only after all descendants have been populated.
        for (rel, mode) in dir_modes.into_iter().rev() {
            let (real, _parent) = dst_ws.upper_path(rel)?;
            fs::set_permissions(&real, fs::Permissions::from_mode(mode))?;
            crate::transaction::sync_dir(&real)?;
        }
        for w in &whites {
            dst_view.add_white(w);
        }
        if !whites.is_empty() {
            dst_ws.rewrite_whites(&dst_view)?;
        }
        dst_ws.inventory_from_view(&dst_view)?;
        drop(dst_view);

        if !staged.is_empty() {
            *dst_ws.staged.write().unwrap() = staged;
            dst_ws.save_staged()?;
        }
        if !conflicts.is_empty() {
            *dst_ws.conflicts.write().unwrap() = conflicts;
            dst_ws.save_conflicts()?;
        }
        if !times_snapshot.is_empty() {
            dst_ws.retime(&times_snapshot)?;
        }
        Ok((copied_files, reflinked_files))
    };

    let result = populate();
    drop(_src_gate);
    drop(_commit);
    let (copied_files, reflinked_files) = match result {
        Ok(counts) => counts,
        Err(e) => {
            if let Err(cleanup) = super::remove_disposable(&dst_ws.dir) {
                log::warn!("clone cleanup deferred until restart: {cleanup}");
            }
            return Err(e);
        }
    };
    if let Some(ref tr) = target_ref {
        if !shared.daemon_readonly && shared.meta.get_ref(tr).is_none() {
            shared.meta.create_ref(
                tr,
                base,
                dst_name,
                json!({ "workspace": dst_name, "cloned_from": src_name }),
            )?;
        }
    }
    publish_workspace(shared, dst_ws, ws_dir)?;

    Ok(json!({
        "name": dst_name,
        "cloned_from": src_name,
        "path": shared.mount.join(dst_name),
        "base": base,
        "root": root,
        "readonly": false,
        "human": human,
        "target_ref": target_ref,
        "upper_files": copied_files,
        "reflinked_files": reflinked_files,
        "whiteouts": whites_count,
        "staged_count": staged_count,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_remove(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    remove_with_io(
        shared,
        req,
        |from, to| fs::rename(from, to),
        crate::transaction::sync_dir,
    )
}

pub(super) fn remove_with_io(
    shared: &Arc<Shared>,
    req: &Value,
    mut rename: impl FnMut(&std::path::Path, &std::path::Path) -> io::Result<()>,
    mut sync: impl FnMut(&std::path::Path) -> io::Result<()>,
) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let abandon_changes = flag(req, "abandon_changes");
    let ws = find_ws(shared, name)?;
    let _commit = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    let _gate = ws.gate.write().unwrap();
    let retired = shared
        .state
        .join(super::SCRATCH_ROOT)
        .join(format!(".removed-{}", ws.slot));
    let has_directory = ws.persist || !ws.readonly;
    let mut sync_move = |from: &std::path::Path, to: &std::path::Path| -> io::Result<()> {
        if ws.persist {
            sync(to)?;
            sync(to.parent().unwrap())?;
            sync(from.parent().unwrap())?;
        }
        Ok(())
    };
    {
        let mut tbl = shared.table.write().unwrap();
        if tbl.by_name.get(name) != Some(&ws.slot) {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("no workspace `{name}`")));
        }
        // Keep the original registration and GC roots until retirement is durable.
        let original = has_directory.then(|| ws.dir.symlink_metadata()).transpose()?;
        let journal = if abandon_changes && !shared.daemon_readonly {
            super::remove_changes::prepare(&shared.meta, &shared.state, name, &ws.token, &ws.dir)?
        } else {
            None
        };
        let fence = |detail: String| {
            ws.recovery_required.store(true, Ordering::Release);
            io::Error::other(format!("could not remove `{name}`: {detail}; restart givd to recover"))
        };
        let clear_intent = || -> io::Result<()> {
            if let Some(path) = &journal {
                crate::transaction::remove(path).map_err(|e| fence(format!("cannot finalize removal intent: {e}")))?;
            }
            Ok(())
        };
        let moved = if let Some(original) = original {
            use std::os::unix::fs::MetadataExt;
            let same = |m: &fs::Metadata| (m.dev(), m.ino()) == (original.dev(), original.ino());
            match rename(&ws.dir, &retired) {
                Ok(()) => sync_move(&ws.dir, &retired),
                Err(error) => {
                    // EIO need not mean the rename was never applied. Only
                    // restore a positively identified directory into a free name.
                    match ws.dir.symlink_metadata() {
                        Ok(meta) if same(&meta) => {
                            clear_intent()?;
                            return Err(error);
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::NotFound
                                && retired.symlink_metadata().as_ref().is_ok_and(same) =>
                        {
                            Err(error)
                        }
                        _ => return Err(fence(format!("uncertain rename: {error}"))),
                    }
                }
            }
        } else {
            Ok(())
        };
        let result = moved.and_then(|()| match &journal {
            Some(path) => super::remove_changes::abandon_removed(&shared.meta, path),
            None => Ok(()),
        });
        if let Err(error) = result {
            if crate::transaction::uncertain(&error) {
                // Restoring the directory could expose a workspace whose
                // changes are already abandoned in the durable journal.
                return Err(fence(format!("uncertain Change publication: {error}")));
            }
            if has_directory {
                if let Err(rollback) = rename(&retired, &ws.dir).and_then(|_| sync_move(&retired, &ws.dir)) {
                    return Err(fence(format!("{error}; rollback uncertain: {rollback}")));
                }
            }
            clear_intent()?;
            return Err(error);
        }
        clear_intent()?;
        ws.gone.store(true, Ordering::Relaxed);
        tbl.by_name.remove(name);
        tbl.by_slot.remove(&ws.slot);
        tbl.by_token.remove(&ws.token);
        tbl.pending.insert(name.to_string());
    }
    let _pending_guard = PendingNameGuard {
        shared,
        name: name.to_string(),
    };
    shared.files.close_slot(ws.slot);
    if has_directory {
        if let Err(e) = super::remove_disposable(&retired) {
            log::warn!("cleanup of {} deferred until restart: {e}", retired.display());
        }
    }
    shared.changed_list();
    if let Some(n) = shared.notifier.get() {
        let _ = n.inval_entry(INodeNo(1), OsStr::new(name));
    }
    Ok(json!({ "removed": name }))
}

pub(crate) fn op_ws_list(shared: &Shared) -> io::Result<Value> {
    let tbl = shared.table.read().unwrap();
    let mut list = Vec::with_capacity(tbl.by_slot.len());
    for ws in tbl.by_slot.values() {
        let v = ws.view.read().unwrap();
        let (up_files, up_dirs, whites) = v.counts();
        list.push(json!({
            "name": ws.name,
            "path": shared.mount.join(&ws.name),
            "base": v.base,
            "root": v.root,
            "generation": v.visible_generation(),
            "readonly": ws.readonly,
            "recovery_required": ws.recovery_required.load(Ordering::Acquire),
            "human": ws.human,
            "target_ref": ws.target_ref.read().unwrap().clone(),
            "change_id": ws.change_id.read().unwrap().clone(),
            "snapshot_id": ws.snapshot_id.read().unwrap().clone(),
            "staged_count": ws.staged.read().unwrap().len(),
            "conflict_count": ws.conflicts.read().unwrap().len(),
            "upper_files": up_files,
            "upper_dirs": up_dirs,
            "whiteouts": whites,
        }));
    }
    list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(json!({ "workspaces": list }))
}

pub(crate) fn op_ws_sync(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let ws = find_ws(shared, name)?;
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let target_spec = opt_str(req, "target")
        .or_else(|| opt_str(req, "rev"))
        .map(str::to_string)
        .unwrap_or_else(|| {
            ws.target_ref
                .read()
                .unwrap()
                .clone()
                .unwrap_or_else(|| shared.meta.default_ref())
        });
    let mode_str = opt_str(req, "mode").unwrap_or("keep");
    let clean_untracked = flag(req, "clean_untracked");
    let detach = flag(req, "detach");
    let new_target_ref = opt_str(req, "target_ref")
        .or_else(|| opt_str(req, "branch"))
        .map(normalize_branch_ref);

    if let Some(branch) = &new_target_ref {
        if shared.meta.get_ref(branch).is_none() {
            return Err(bad(format!("cannot attach to missing branch {branch}")));
        }
    }

    let (to_commit, new_root) = if let Some(sid) = opt_str(req, "snapshot") {
        let mut snap_opt = shared.meta.get_snapshot(sid);
        if snap_opt.is_none() && shared.daemon_readonly {
            let _ = shared.meta.refresh();
            let _ = shared.store.refresh();
            snap_opt = shared.meta.get_snapshot(sid);
        }
        let snap = snap_opt
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
        let tree = if shared.daemon_readonly {
            snap.tree_oid.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("snapshot `{sid}` has no materialized tree_oid"),
                )
            })?
        } else {
            ensure_snapshot_tree(shared, &snap)?
        };
        (snap.base_commit, tree)
    } else {
        let to_commit = resolve_rev_spec(shared, Some(name), &target_spec)?;
        let new_root = shared.store.commit_tree(&to_commit)?;
        (to_commit, new_root)
    };
    let old_root = ws.view.read().unwrap().root;

    // CitC-style safety snapshot before mutating base/overlay if workspace is dirty.
    take_auto_snapshot(shared, &ws, &format!("auto:pre-sync-{mode_str}"), false)?;
    let checkout = if detach {
        Some(setbase::Checkout::Detach)
    } else {
        new_target_ref.map(setbase::Checkout::Attach)
    };
    let sync = |mode, plan| setbase::sync_base(shared, &ws, to_commit, new_root, mode, plan, checkout.clone());

    let mut merge_conflicts: Vec<ConflictEntry> = Vec::new();
    let rep = if mode_str == "merge" {
        let mut plan = OverlayPlan::start(&ws);
        match sync(SyncMode::Keep, None)? {
            SyncOutcome::Done(r) => r,
            SyncOutcome::Conflicts(paths) => {
                let _tx = shared.store.begin_write_tx();
                plan.files.reserve(paths.len());
                for p in &paths {
                    let pb = p.as_bytes();
                    let base = read_tree_blob(shared, Some(&old_root), pb)?;
                    let theirs = read_tree_blob(shared, Some(&new_root), pb)?;
                    let ours = read_live_ws_bytes(shared, &ws, &old_root, pb)?
                        .map(|(k, b)| (k, None, b));
                    let (op, ce) = resolve_3way_path_to_overlay(
                        shared,
                        p,
                        base,
                        ours,
                        theirs,
                        "local changes",
                        &target_spec,
                    )?;
                    plan.add(&shared.store, op)?;
                    if let Some(c) = ce {
                        merge_conflicts.push(c);
                    }
                }
                shared.store.sync_slab()?;
                if !merge_conflicts.is_empty() {
                    let mut cmap = ws.conflicts.read().unwrap().clone();
                    for c in &merge_conflicts {
                        cmap.insert(c.path.clone(), c.clone());
                    }
                    plan.conflicts = Some(cmap);
                }
                match sync(SyncMode::Keep, Some(plan))? {
                    SyncOutcome::Done(r) => r,
                    SyncOutcome::Conflicts(left) => {
                        return Ok(json!({ "synced": false, "conflicts": left, "ms": ms(started) }));
                    }
                }
            }
        }
    } else {
        let mode = SyncMode::parse(mode_str)
            .ok_or_else(|| bad(format!("invalid mode `{mode_str}` (expected reset, keep, or merge)")))?;
        match sync(mode, None)? {
            SyncOutcome::Done(r) => r,
            SyncOutcome::Conflicts(conflicts) => {
                return Ok(json!({ "synced": false, "conflicts": conflicts, "ms": ms(started) }));
            }
        }
    };

    let cleaned = if clean_untracked {
        setbase::clean_untracked(shared, &ws)?
    } else {
        0
    };

    Ok(json!({
        "synced": merge_conflicts.is_empty(),
        "base": to_commit,
        "root": new_root,
        "target_ref": ws.target_ref.read().unwrap().clone(),
        "dropped": rep.dropped,
        "kept": rep.kept,
        "deleted": rep.deleted,
        "cleaned": cleaned,
        "told": rep.told,
        "conflicts": merge_conflicts,
        "held_ms": (rep.held.as_micros() as f64) / 1000.0,
        "ms": ms(started),
    }))
}

/// Git-aligned `reset --soft | --mixed | --hard <rev>`:
/// - `--hard`: resets base, overlay, index, and branch ref to `<rev>`.
/// - `--mixed` (default): moves base & branch ref to `<rev>`, preserves working tree (materializing
///   the `<rev>..HEAD` delta into `upper/`/`white.log`), and clears staged index.
/// - `--soft`: moves base & branch ref to `<rev>`, preserves working tree, and stages the
///   `<rev>..HEAD` delta (plus any previously staged entries) so a follow-up commit recreates HEAD.
pub(crate) fn op_ws_reset(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let mode = opt_str(req, "mode").unwrap_or("mixed");
    let target_spec = opt_str(req, "target")
        .or_else(|| opt_str(req, "rev"))
        .unwrap_or("HEAD");
    if !matches!(mode, "hard" | "soft" | "mixed") {
        return Err(bad(format!("invalid reset mode `{mode}` (expected soft, mixed, or hard)")));
    }
    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    let target_oid = resolve_rev_spec(shared, Some(name), target_spec)?;
    let target_tree = shared.store.commit_tree(&target_oid)?;
    let (old_head, old_root) = {
        let v = ws.view.read().unwrap();
        (v.base, v.root)
    };
    check_attached_head(shared, &ws, old_head)?;
    take_auto_snapshot(shared, &ws, &format!("auto:pre-reset-{mode}"), false)?;

    let mut preserve = Vec::new();
    let mut new_staged = BTreeMap::new();
    if mode != "hard" {
        let delta_entries = merge::diff_trees(&shared.store, Some(&target_tree), Some(&old_root))?;
        {
            let view = ws.view.read().unwrap();
            let upper: HashSet<Vec<u8>> = view.uppers().into_iter().map(|(p, _)| p).collect();
            for d in &delta_entries {
                let path = d.path.as_bytes();
                if !upper.contains(path) && !view.has_whited_ancestor(path) {
                    preserve.push(d.path.clone());
                }
            }
        }
        if mode == "soft" {
            let old_staged = ws.staged.read().unwrap().clone();
            // Stage every path that differed between `target_tree` and `old_root`.
            for d in &delta_entries {
                match d.new_oid {
                    Some(oid) => {
                        let kind = kind_from_mode(d.new_mode);
                        if kind == EntryKind::Module {
                            continue;
                        }
                        let size = shared.store.blob(&oid)?.len() as u64;
                        new_staged.insert(
                            d.path.clone(),
                            StagedEntry::Set {
                                oid,
                                size,
                                executable: kind == EntryKind::Exec,
                                symlink: kind == EntryKind::Link,
                            },
                        );
                    }
                    None => {
                        new_staged.insert(d.path.clone(), StagedEntry::Delete);
                    }
                }
            }
            // Re-apply prior explicit staged entries on top, dropping any that now match `target_tree`.
            for (path, se) in old_staged {
                let target_e = shared
                    .store
                    .lookup_path_shallow(&target_tree, path.as_bytes())?;
                match (&se, target_e) {
                    (StagedEntry::Delete, None) => {
                        new_staged.remove(&path);
                    }
                    (StagedEntry::Set { oid, .. }, Some(te))
                        if Some(te.kind) == se.kind() && te.oid == *oid =>
                    {
                        new_staged.remove(&path);
                    }
                    _ => {
                        new_staged.insert(path, se);
                    }
                }
            }
        }
    }

    let target_ref = ws.target_ref.read().unwrap().clone();
    let kind = format!("reset_{mode}");
    let sync = if mode == "hard" {
        SyncMode::Reset
    } else {
        SyncMode::Keep
    };
    setbase::publish_move(
        shared,
        &ws,
        target_oid,
        target_tree,
        target_ref
            .as_deref()
            .map(|branch| RefUpdate::cas(branch, old_head, &kind, json!({ "from": old_head, "to": target_oid }))),
        setbase::Move::Reset(
            sync,
            setbase::IndexPlan {
                index: new_staged,
                preserve,
                ..Default::default()
            },
        ),
    )?;

    Ok(json!({
        "reset": true,
        "mode": mode,
        "from": old_head,
        "base": target_oid,
        "root": target_tree,
        "target_ref": target_ref,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_status(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let include_ignored = flag(req, "include_ignored");
    let ws = find_ws(shared, name)?;
    let ctx = shared.read_ctx();
    let entries = ws.status(&ctx, include_ignored)?;
    let ignored_build_config = ws.ignored_build_configs(&ctx)?;
    let (base, root, gen) = {
        let v = ws.view.read().unwrap();
        (v.base, v.root, v.visible_generation())
    };
    let staged: Vec<String> = ws.staged.read().unwrap().keys().cloned().collect();
    let conflicts = ws.list_conflicts();
    let rebase_onto = read_rebase_state(&ws)?.map(|s| s.onto);
    Ok(json!({
        "name": name,
        "base": base,
        "root": root,
        "generation": gen,
        "human": ws.human,
        "target_ref": ws.target_ref.read().unwrap().clone(),
        "change_id": ws.change_id.read().unwrap().clone(),
        "staged": staged,
        "conflicts": conflicts,
        "rebasing": rebase_onto,
        "ignored_build_config": ignored_build_config,
        "entries": entries,
    }))
}

pub(crate) fn op_ws_snap(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let label = opt_str(req, "label").map(str::to_string);
    let compute_tree = req.get("compute_tree").and_then(Value::as_bool).unwrap_or(true);
    let ws = find_ws(shared, name)?;
    let ctx = shared.read_ctx();
    let snap = ws.snapshot(&ctx, &shared.meta, label, compute_tree)?;
    Ok(json!({ "snapshot": snap, "ms": ms(started) }))
}

fn check_attached_head(shared: &Shared, ws: &Workspace, head: Oid) -> io::Result<()> {
    if let Some(tr) = ws.target_ref.read().unwrap().as_deref() {
        if shared.meta.get_ref(tr) != Some(head) {
            return Err(bad(format!("branch {tr} moved or was deleted; expected {head}. Run giv sync --mode keep and inspect your changes before retrying")));
        }
    }
    Ok(())
}

// commit -a constructs an ephemeral index. Restore the exact staged blobs on any
// pre-publication error, including a competing commit after the initial check.
struct TemporaryIndex<'a>(&'a Workspace, Option<BTreeMap<String, StagedEntry>>);
impl Drop for TemporaryIndex<'_> {
    fn drop(&mut self) {
        if let Some(index) = self.1.take() {
            *self.0.staged.write().unwrap() = index;
        }
    }
}

pub(crate) fn op_ws_commit(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let amend = flag(req, "amend");
    let all = flag(req, "all");
    let allow_empty = flag(req, "allow_empty") || amend;
    let new_change = flag(req, "new_change");
    let ignore_submodules = flag(req, "ignore_submodules");
    let explicit_paths = str_list(req, "paths").filter(|v| !v.is_empty());

    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.has_conflicts() {
        let cpaths: Vec<String> = ws.list_conflicts().into_iter().map(|c| c.path).collect();
        return Err(bad(format!(
            "cannot commit with unresolved conflicts: {} (fix markers and run `giv resolve`)",
            cpaths.join(", ")
        )));
    }

    let ts = now_unix();
    let raw_author = opt_str(req, "author").unwrap_or("giv-agent <agent@giv.local>");
    let author = sanitize_author(raw_author, ts);
    let require_staged = req
        .get("require_staged")
        .and_then(Value::as_bool)
        .unwrap_or(ws.human);

    let _tx = shared.store.begin_write_tx();
    let ctx = shared.read_ctx();
    let merge_head = read_merge_head(&ws)?;
    let target_ref = ws.target_ref.read().unwrap().clone();
    ws.check_writeback(true)?;
    let initial_head = ws.view.read().unwrap().base;
    let captured = opt_str(req, "op") == Some("ws_commit_captured");
    let auto_merge = captured && flag(req, "auto_merge");
    let snapshot = opt_str(req, "snapshot").filter(|_| captured);
    if captured {
        if !auto_merge && snapshot.is_none() {
            return Err(bad("expected --snapshot or --auto-merge"));
        }
        if amend || merge_head.is_some() || read_cherry_pick_head(&ws)?.is_some() || read_rebase_state(&ws)?.is_some() {
            return Err(bad(
                "finish the merge, cherry-pick or rebase first; capture cannot amend",
            ));
        }
        if snapshot.is_some() && (all || explicit_paths.is_some() || !ws.staged.read().unwrap().is_empty()) {
            return Err(bad("--snapshot requires an empty index and cannot select paths or -a"));
        }
    }
    if !auto_merge {
        check_attached_head(shared, &ws, initial_head)?;
    }
    let staged_was_nonempty = !ws.staged.read().unwrap().is_empty();
    let mut rollback = TemporaryIndex(&ws, None);

    enum CommitSource {
        MessageOnlyAmend,
        ExplicitPaths(Vec<String>),
        StagedIndex,
        FullWorkspace,
    }

    let source = if snapshot.is_some() {
        CommitSource::FullWorkspace
    } else if let Some(ep) = explicit_paths {
        CommitSource::ExplicitPaths(ep)
    } else if all {
        if require_staged {
            // Match `git commit -a`: stage all tracked modified/deleted files in-memory + keep
            // already-staged new files, avoiding redundant intermediate slab/staged.json fsyncs.
            rollback.1 = Some(ws.staged.read().unwrap().clone());
            ws.stage_tracked_for_commit(&ctx)?;
            CommitSource::StagedIndex
        } else {
            CommitSource::FullWorkspace
        }
    } else if amend && !staged_was_nonempty && require_staged {
        CommitSource::MessageOnlyAmend
    } else if staged_was_nonempty {
        CommitSource::StagedIndex
    } else if require_staged {
        if merge_head.is_some() || allow_empty {
            CommitSource::MessageOnlyAmend
        } else {
            return Err(bad(
                "nothing staged to commit (use `git add <file>` / `giv add <file>`, or pass `-a` to commit tracked changes)",
            ));
        }
    } else {
        CommitSource::FullWorkspace
    };

    let (base_commit, tree_oid, pending_snap, changed_paths, clear_all_staged, committed_explicit) = match source {
        CommitSource::MessageOnlyAmend => {
            let v = ws.view.read().unwrap();
            (v.base, v.root, None, Vec::new(), false, None)
        }
        CommitSource::StagedIndex => {
            let snap = ws.build_snapshot_staged_in_tx(&ctx, Some("commit".into()))?;
            if snap.changes.is_empty() && !allow_empty && merge_head.is_none() {
                return Err(bad("nothing staged to commit"));
            }
            let cp: Vec<String> = snap
                .changes
                .iter()
                .map(|d| match d {
                    SnapshotDelta::Set { path, .. } | SnapshotDelta::Delete { path } => path.clone(),
                })
                .collect();
            let base_c = snap.base_commit;
            let tree = snap.tree_oid.expect("staged snapshot always has tree");
            (base_c, tree, Some(snap), cp, true, None)
        }
        CommitSource::ExplicitPaths(ep) => {
            let snap = ws.build_snapshot_filtered_in_tx(
                &ctx,
                Some("commit".into()),
                true,
                Some(if flag(req, "exact_paths") {
                    SnapshotPaths::CommitFiles(ep.iter().map(String::as_str).collect())
                } else {
                    SnapshotPaths::Prefixes(&ep)
                }),
                ignore_submodules,
            )?;
            if snap.changes.is_empty() && !allow_empty && merge_head.is_none() {
                return Err(bad("nothing to commit in specified paths"));
            }
            let cp: Vec<String> = snap
                .changes
                .iter()
                .map(|d| match d {
                    SnapshotDelta::Set { path, .. } | SnapshotDelta::Delete { path } => path.clone(),
                })
                .collect();
            let base_c = snap.base_commit;
            let tree = snap.tree_oid.expect("compute_tree=true");
            (base_c, tree, Some(snap), cp, false, Some(ep))
        }
        CommitSource::FullWorkspace => {
            let snap = if let Some(id) = snapshot {
                let mut snap = shared.meta.get_snapshot(id).ok_or_else(|| bad("unknown snapshot"))?;
                let view = ws.view.read().unwrap();
                if snap.workspace != name || snap.base_commit != view.base || snap.base_tree != view.root {
                    return Err(bad("snapshot does not belong to this workspace and base"));
                }
                if snap.tree_oid.is_none() {
                    return Err(bad(
                        "commit needs a materialized snapshot; run giv snap without --no-tree",
                    ));
                }
                snap.id.clear();
                crate::meta::MetaStore::assign_snapshot_id(&mut snap);
                snap
            } else {
                ws.build_snapshot_filtered_in_tx(&ctx, Some("commit".into()), true, None, ignore_submodules)?
            };
            if snap.changes.is_empty() && !allow_empty && merge_head.is_none() {
                return Err(bad("nothing to commit (workspace is clean)"));
            }
            let cp: Vec<String> = snap
                .changes
                .iter()
                .map(|d| match d {
                    SnapshotDelta::Set { path, .. } | SnapshotDelta::Delete { path } => path.clone(),
                })
                .collect();
            let base_c = snap.base_commit;
            let tree = snap.tree_oid.expect("compute_tree=true");
            (base_c, tree, Some(snap), cp, true, None)
        }
    };
    // Capture can run in parallel. Serialize only final publication among
    // cooperating writers. The ledger CAS also covers ordinary ref updates.
    let captured_base = base_commit;
    let mut pending_snap = pending_snap;
    let mut incoming = merge::Incoming::default();
    let mut tree_oid = tree_oid;
    let mut base_commit = base_commit;
    let _publisher = if auto_merge {
        let branch = target_ref
            .as_deref()
            .ok_or_else(|| bad("--auto-merge requires an attached branch"))?;
        let slot = crate::workspace::natural(branch.as_bytes()) as usize % shared.publish_locks.len();
        let guard = shared.publish_locks[slot].lock().unwrap();
        let tip = shared.meta.get_ref(branch).ok_or_else(|| bad("branch was deleted"))?;
        if tip != base_commit {
            let old = shared.store.read_commit(&base_commit)?.tree;
            if old != ws.view.read().unwrap().root || !merge::is_ancestor(&shared.store, &base_commit, &tip)? {
                return Err(bad("automatic merge requires a fast-forward of the original base"));
            }
            let new = shared.store.read_commit(&tip)?.tree;
            (tree_oid, incoming) = merge::merge_disjoint(&shared.store, old, tree_oid, new)?;
            base_commit = tip;
            if let Some(snap) = pending_snap.as_mut() {
                snap.base_commit = tip;
                snap.base_tree = new;
                snap.tree_oid = Some(tree_oid);
                snap.id.clear();
                crate::meta::MetaStore::assign_snapshot_id(snap);
            }
        }
        Some(guard)
    } else {
        None
    };
    let snap_id = pending_snap.as_ref().map(|s| s.id.clone());

    let head_commit = shared.store.read_commit(&base_commit)?;
    let raw_msg = opt_str(req, "message")
        .filter(|m| !m.trim().is_empty())
        .map(str::to_string)
        .or_else(|| if amend { Some(head_commit.message.clone()) } else { None })
        .ok_or_else(|| bad("message is required"))?;

    let existing = if new_change {
        None
    } else {
        ws.change_id
            .read()
            .unwrap()
            .as_deref()
            .and_then(|cid| shared.meta.open_revision(cid))
    };
    let change_id = existing.as_ref().map(|ch| ch.id.clone()).unwrap_or_else(|| {
        crate::oid::make_id(
            "chg",
            &[
                name.as_bytes(),
                tree_oid.as_bytes(),
                crate::meta::unique_suffix().as_bytes(),
            ],
        )
    });

    let msg_with_trailer = crate::meta::with_change_id(&raw_msg, &change_id);

    let parents = if amend {
        head_commit.parents.clone()
    } else if let Some(mh) = merge_head {
        vec![base_commit, mh]
    } else {
        vec![base_commit]
    };

    let commit_obj = CommitObj {
        tree: tree_oid,
        parents,
        author: author.clone(),
        committer: author.clone(),
        message: msg_with_trailer,
        extra_headers: vec![],
    };
    let commit_oid = shared.store.write_commit(&commit_obj)?;
    shared.store.sync_slab()?;
    let _ = shared.path_index.index_commit(&shared.store, &commit_oid);

    let mut update = existing.unwrap_or_else(|| RevisionEdit::new(change_id.clone(), name.to_string()));
    if let Some(pc) = opt_str(req, "parent_change") {
        update.parent_change_id = Some(pc.to_owned());
    }
    let rev_base_commit = if amend {
        head_commit.parents.first().copied().unwrap_or(base_commit)
    } else {
        base_commit
    };
    let rev_no = update.next_number()?;
    let revision = ChangeRevision {
        rev: rev_no,
        base_commit: rev_base_commit,
        commit_oid,
        tree_oid,
        snapshot_id: snap_id.clone(),
        changed_paths: changed_paths.clone(),
        message: commit_obj.message.clone(),
        author,
        created_at: ts,
    };

    let mut index = ws.staged.read().unwrap().clone();
    if clear_all_staged {
        index.retain(|_, entry| matches!(entry, StagedEntry::Intent { .. }));
    } else if let Some(paths) = committed_explicit {
        for path in &changed_paths {
            index.remove(path);
        }
        for path in paths {
            index.remove(path.trim_matches('/'));
        }
    }
    let intent = setbase::PendingBase {
        base: commit_oid,
        root: tree_oid,
        mode: SyncMode::Keep,
        branch: target_ref.clone(),
        checkout: None,
        generation: None,
        overlay: None,
        cleanup_dirs: Default::default(),
        install: Some(setbase::IndexPlan {
            commit: Some(setbase::CommitRecord {
                change_id: change_id.clone(),
                revision: rev_no,
                incoming,
            }),
            index,
            // Resolve later deletions and restores against the live view
            // under the installation gate.
            preserve: changed_paths.clone(),
            ..Default::default()
        }),
    };
    setbase::publish_intent(
        shared,
        &ws,
        intent,
        true,
        Some(Box::new(|receipt| {
            ws.check_writeback(true)?;
            shared.meta.commit_snapshot_and_change(
                pending_snap,
                update,
                revision,
                target_ref.as_deref().map(|tr| (tr, base_commit)),
                if amend {
                    RevisionKind::Amend
                } else {
                    RevisionKind::Commit
                },
                Some(receipt),
            )?;
            rollback.1 = None;
            Ok(())
        })),
    )?;

    Ok(json!({
        "change_id": change_id,
        "rev": rev_no,
        "commit_oid": commit_oid,
        "tree_oid": tree_oid,
        "snapshot_id": snap_id,
        "target_ref": target_ref,
        "amend": amend,
        "captured_base": captured_base,
        "merged": captured_base != base_commit,
        "source_snapshot": snapshot,
        "changed_files": changed_paths,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_stage(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let all = flag(req, "all");
    let update_only = flag(req, "update");
    let force = flag(req, "force");
    let rm_cached = flag(req, "rm_cached");
    let paths = str_list(req, "paths").unwrap_or_default();
    let ws = find_ws(shared, name)?;
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let _tx = shared.store.begin_write_tx();
    let ctx = shared.read_ctx();
    let added = if let Some(from) = opt_str(req, "rename_from") {
        let to = req_str(req, "rename_to")?;
        let _gate = ws.gate.read().unwrap();
        let root = ws.view.read().unwrap().root;
        let mut index = ws.staged.write().unwrap();
        let mut next = index.clone();
        for path in &paths {
            let suffix = path
                .strip_prefix(from)
                .filter(|s| s.is_empty() || s.starts_with('/'))
                .ok_or_else(|| bad("invalid rename source"))?;
            let base = shared.store.lookup_path(&root, path.as_bytes())?;
            // Rename the index entry, never the newer bytes in the worktree.
            let entry = match (index.get(path), &base) {
                (Some(e @ (StagedEntry::Intent { .. } | StagedEntry::Set { .. })), _) => e.clone(),
                (None, Some(e)) if matches!(e.kind, EntryKind::File | EntryKind::Link | EntryKind::Exec) => {
                    StagedEntry::Set {
                        oid: e.oid,
                        size: e.size,
                        executable: e.kind == EntryKind::Exec,
                        symlink: e.kind == EntryKind::Link,
                    }
                }
                _ => return Err(bad(format!("not tracked: {path}"))),
            };
            if base.is_some() {
                next.insert(path.clone(), StagedEntry::Delete);
            } else {
                next.remove(path);
            }
            next.insert(format!("{to}{suffix}"), entry);
        }
        ws.persist_index_update(&mut index, next)?;
        paths
    } else if rm_cached {
        ws.stage_delete_cached(&ctx, &paths)?
    } else {
        let git_paths = opt_str(req, "op") == Some("git_stage");
        let intent = flag(req, "intent");
        let options = crate::workspace::StageOptions {
            force,
            intent,
            git_paths,
            resolve: git_paths && !intent,
            dry_run: git_paths && flag(req, "dry_run"),
        };
        let gate = ws.gate.write().unwrap();
        let result = ws.plan_stage_locked(&ctx, all, update_only, &paths, options)?;
        if let Some(index) = result.index {
            if result.resolved.is_empty() {
                shared.store.sync_slab()?;
                let mut current = ws.staged.write().unwrap();
                ws.persist_index_update(&mut current, index)?;
            } else {
                // Git add also resolves conflicts. Never expose one side of
                // that update without a recovery record for the other.
                let mut plan = OverlayPlan::start(&ws);
                plan.index = Some(index);
                let mut remaining = ws.conflicts.read().unwrap().clone();
                remaining.retain(|path, _| !result.resolved.contains(path));
                plan.conflicts = Some(remaining);
                drop(gate);
                plan.publish_selection(shared, &ws)?;
            }
        }
        if git_paths {
            return Ok(json!({ "ignored": result.ignored }));
        }
        result.added
    };
    let all_staged: Vec<String> = ws.staged.read().unwrap().keys().cloned().collect();
    Ok(json!({ "added": added, "staged": all_staged }))
}

pub(crate) fn op_ws_unstage(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let all = flag(req, "all");
    let paths = str_list(req, "paths").unwrap_or_default();
    let filter = crate::pathspec::Paths::query(&paths, flag(req, "git_paths"))?;
    let ws = find_ws(shared, name)?;
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    {
        let root = ws.view.read().unwrap().root;
        let mut index = ws.staged.write().unwrap();
        let mut staged = index.clone();
        if all || paths.is_empty() {
            staged.clear();
        } else {
            let mut restored = Vec::new();
            staged.retain(|s, _| {
                let selected = filter.matches(s);
                if selected {
                    restored.push(s.clone());
                }
                !selected
            });
            if !staged.is_empty() {
                StagedEntry::reconcile_files(&shared.store, &root, &mut staged, restored.iter().map(String::as_str))?;
            }
        }
        ws.persist_index_update(&mut index, staged)?;
    }
    let remaining: Vec<String> = ws.staged.read().unwrap().keys().cloned().collect();
    Ok(json!({ "staged": remaining }))
}

type RestoreTree = BTreeMap<String, (EntryKind, Oid)>;

// Resolve literal paths directly. Only broad pathspecs need a whole-tree walk.
fn restore_tree(
    shared: &Shared,
    view: &crate::workspace::View,
    root: Oid,
    paths: &[String],
) -> io::Result<RestoreTree> {
    let mut files = Vec::new();
    if paths
        .iter()
        .any(|p| p.is_empty() || p == "." || p.starts_with(':') || p.contains(['*', '?', '[', '\\']))
    {
        shared.store.list_files_shallow(&root, b"", &mut files)?;
    } else {
        for path in paths {
            let rel = path.trim_end_matches('/').as_bytes();
            if let Some(entry) = shared.store.lookup_path_shallow(&root, rel)? {
                if entry.kind.is_dir() {
                    shared.store.list_files_shallow(&entry.oid, rel, &mut files)?;
                } else {
                    files.push((rel.to_vec(), entry));
                }
            }
        }
    }
    let mut tree = BTreeMap::new();
    for (path, entry) in files {
        if entry.kind != EntryKind::Module && view.sparse_allows(&path, false) {
            let name = String::from_utf8(path).map_err(|_| bad("non-UTF-8 path in restore tree"))?;
            tree.insert(name, (entry.kind, entry.oid));
        }
    }
    Ok(tree)
}

// Restore and side selection already know the exact object. Build the
// index from it without re-reading a changed working file through the mount.
fn stage_choice(
    shared: &Shared,
    index: &mut BTreeMap<String, StagedEntry>,
    path: &str,
    base: Option<(EntryKind, Oid)>,
    wanted: Option<(EntryKind, Oid)>,
) -> io::Result<()> {
    index.remove(path);
    if wanted != base {
        let entry = match wanted {
            None => StagedEntry::Delete,
            Some((kind, oid)) => StagedEntry::Set {
                oid,
                size: shared.store.blob(&oid)?.len() as u64,
                executable: kind == EntryKind::Exec,
                symlink: kind == EntryKind::Link,
            },
        };
        index.insert(path.to_owned(), entry);
    }
    Ok(())
}

pub(crate) fn op_ws_restore(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let git = opt_str(req, "op") == Some("git_restore");
    let staged = flag(req, "staged");
    let worktree = req.get("worktree").and_then(Value::as_bool).unwrap_or(!staged);
    let source = opt_str(req, "source");
    let from_index = source.is_none() && !staged;
    let mut paths = str_list(req, "paths").unwrap_or_default();
    if paths.is_empty() || !(staged || worktree) {
        return Err(bad("restore requires one or more paths and a destination"));
    }
    if !git {
        for p in &mut paths {
            if p.is_empty() || p.starts_with('/') {
                return Err(bad("empty or absolute restore path"));
            }
            *p = p.trim_matches('/').to_owned();
            if p == "." {
                p.clear();
            }
        }
    }
    let filter = crate::pathspec::Paths::query(&paths, git)?;
    let ws = find_ws(shared, name)?;
    let _commit = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let mut plan = OverlayPlan::start(&ws);
    let source_tree = match source {
        None | Some("HEAD" | "@") => None,
        Some(spec) => Some(
            resolve_rev_spec(shared, Some(name), spec)
                .and_then(|oid| shared.store.commit_tree(&oid))
                .map_err(super::reference_error)?,
        ),
    };
    let view = ws.view.read().unwrap();
    let head = restore_tree(shared, &view, view.root, &paths)?;
    let original = ws.staged.read().unwrap().clone();
    let mut index = head.clone();
    for (path, entry) in &original {
        if !view.sparse_allows(path.as_bytes(), false) {
            continue;
        }
        match entry {
            StagedEntry::Delete => {
                index.remove(path);
            }
            StagedEntry::Set { oid, .. } => {
                index.insert(path.clone(), (entry.kind().unwrap(), *oid));
            }
            StagedEntry::Intent { .. } => {
                index.insert(path.clone(), (entry.kind().unwrap(), Oid::ZERO));
            }
        }
    }
    let other;
    let target = if from_index {
        &index
    } else if let Some(tree) = source_tree {
        other = restore_tree(shared, &view, tree, &paths)?;
        &other
    } else {
        &head
    };

    // Checkout overlays the named tree. Restore also removes index paths
    // absent from the source. A working-tree-only name is never a Git target.
    let mut candidates: BTreeSet<&str> = target.keys().map(String::as_str).collect();
    if !from_index && !flag(req, "overlay") {
        candidates.extend(index.keys().map(String::as_str));
    }
    if (git && !flag(req, "reset_paths")) || (!git && source.is_some()) {
        if let Some(missing) = filter.unmatched_names(candidates.iter().copied()) {
            return Err(bad(format!("pathspec '{missing}' did not match any files")));
        }
    }
    let mut selected: BTreeSet<String> = candidates
        .into_iter()
        .filter(|p| filter.matches(p))
        .map(str::to_owned)
        .collect();
    if !git && from_index {
        // Native giv restore also accepts explicitly named untracked files.
        for p in &paths {
            if view.has_upper(p.as_bytes()) && !view.has_dir(p.as_bytes()) {
                selected.insert(p.clone());
            }
        }
    }
    let mut next = original.clone();
    let conflicts = ws.conflicts.read().unwrap();
    for path in &selected {
        if from_index && conflicts.contains_key(path) {
            return Err(bad(format!("path '{path}' is unmerged")));
        }
        let pb = path.as_bytes();
        let base = head.get(path);
        let wanted = target.get(path);
        let hidden_parent = view.has_whited_ancestor(pb);
        if staged {
            stage_choice(shared, &mut next, path, base.copied(), wanted.copied())?;
        }
        if !worktree {
            continue;
        }
        if wanted == base && !hidden_parent {
            if view.has_upper(pb) || view.has_white(pb) {
                plan.files.push(OverlayOp::RevertToLower { path: pb.to_vec() });
            }
        } else if let Some(&(kind, oid)) = wanted {
            if oid == Oid::ZERO {
                return Err(bad(format!("no staged content for {path}")));
            }
            plan.files.push(OverlayOp::Write {
                path: pb.to_vec(),
                kind,
                data: oid,
            });
        } else {
            plan.files.push(OverlayOp::Delete { path: pb.to_vec() });
        }
    }
    if staged && !next.is_empty() && next != original {
        StagedEntry::reconcile_files(
            &shared.store,
            &view.root,
            &mut next,
            selected.iter().filter(|p| target.contains_key(*p)).map(String::as_str),
        )?;
    }
    if staged && selected.iter().any(|p| conflicts.contains_key(p)) {
        let mut remaining = conflicts.clone();
        remaining.retain(|path, _| !selected.contains(path));
        plan.conflicts = Some(remaining);
    }
    drop(conflicts);
    drop(view);
    if next != original {
        plan.index = Some(next);
    }
    if !plan.files.is_empty() {
        take_auto_snapshot(shared, &ws, "auto:pre-restore", false)?;
    }
    let _tx = shared.store.begin_write_tx();
    plan.publish_selection(shared, &ws)?;
    // The shim only needs success or failure, even for a repository-wide restore.
    if git {
        return Ok(json!({ "count": selected.len() }));
    }
    Ok(json!({ "restored": selected, "staged": ws.staged.read().unwrap().keys().cloned().collect::<Vec<_>>() }))
}

// The same staged tree and conflict sides must survive whether an interactive
// merge stops at a conflict or the caller explicitly requested --no-commit.
struct MergeInputs<'a> {
    base: Option<Oid>,
    ours: Oid,
    theirs: Oid,
    label: &'a str,
}

fn install_merge(
    shared: &Shared,
    ws: &Workspace,
    mut plan: OverlayPlan,
    merge: &merge::TreeMergeResult,
    inputs: MergeInputs<'_>,
    operation: Operation,
) -> io::Result<Vec<ConflictEntry>> {
    let target = match &operation {
        Operation::Rebase(state) => Some((state.current_base, state.current_tree)),
        _ => None,
    };
    let mut staged = if target.is_some() {
        BTreeMap::new()
    } else {
        ws.staged.read().unwrap().clone()
    };
    let conflicted: HashSet<&str> = merge.conflicts.iter().map(|c| c.path.as_str()).collect();
    for diff in merge::diff_trees(&shared.store, Some(&inputs.ours), Some(&merge.tree_oid))? {
        if conflicted.contains(diff.path.as_str()) {
            continue;
        }
        let path = diff.path;
        let (entry, edit) = match diff.new_oid {
            Some(oid) => {
                let kind = kind_from_mode(diff.new_mode);
                if kind == EntryKind::Module {
                    continue;
                }
                let (_, size) = shared.store.object_header(&oid)?;
                let entry = StagedEntry::Set {
                    oid,
                    size,
                    executable: kind == EntryKind::Exec,
                    symlink: kind == EntryKind::Link,
                };
                (
                    entry,
                    OverlayOp::Write {
                        path: path.as_bytes().to_vec(),
                        kind,
                        data: oid,
                    },
                )
            }
            None => (
                StagedEntry::Delete,
                OverlayOp::Delete {
                    path: path.as_bytes().to_vec(),
                },
            ),
        };
        staged.insert(path, entry);
        plan.files.push(edit);
    }
    let mut entries = Vec::with_capacity(merge.conflicts.len());
    for conflict in &merge.conflicts {
        // A destination occupied on the opposite side has a second
        // conflict. Do not install one-sided stages over that entry.
        if let Some([ours, theirs]) = &conflict.rename_targets {
            for (root, destination) in [(inputs.theirs, ours), (inputs.ours, theirs)] {
                if shared
                    .store
                    .lookup_path_shallow(&root, destination.as_bytes())?
                    .is_some()
                    || merge::has_non_dir_ancestor(&shared.store, &root, destination)?
                {
                    return Err(bad(format!(
                        "rename/rename destination {destination:?} overlaps another path"
                    )));
                }
            }
        }
        let (op, entry) = materialize_merge_conflict(
            shared,
            conflict,
            inputs.base.as_ref(),
            Some(&inputs.ours),
            Some(&inputs.theirs),
            "HEAD",
            inputs.label,
        )?;
        if let Some(op) = op {
            plan.add(&shared.store, op)?;
        }
        entries.push(entry);
    }
    plan.protect_untracked = true;
    plan.index = Some(staged);
    plan.conflicts = Some(entries.iter().map(|e| (e.path.clone(), e.clone())).collect());
    plan.operation = operation;
    plan.publish(shared, ws, target, None)?;
    Ok(entries)
}

pub(crate) fn op_ws_merge(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let action = opt_str(req, "action").unwrap_or("start");
    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }

    if action == "abort" {
        let _commit_guard = ws.commit_lock.lock().unwrap();
        ws.check_recovery()?;
        if read_merge_head(&ws)?.is_none() {
            return Err(bad("There is no merge to abort (MERGE_HEAD missing)"));
        }
        let (head_oid, head_tree) = {
            let v = ws.view.read().unwrap();
            (v.base, v.root)
        };
        take_auto_snapshot(shared, &ws, "auto:pre-merge-abort", false)?;
        setbase::publish_move(shared, &ws, head_oid, head_tree, None, setbase::Move::Abort(None))?;
        return Ok(json!({
            "merged": false,
            "aborted": true,
            "status": "aborted",
            "head": head_oid,
            "ms": ms(started),
        }));
    }

    if action == "continue" {
        if read_merge_head(&ws)?.is_none() {
            return Err(bad("There is no merge in progress (MERGE_HEAD missing)"));
        }
        if ws.has_conflicts() {
            return Err(bad("cannot continue merge with unresolved conflicts; resolve and `git add` first"));
        }
        let mut creq = json!({
            "op": "ws_commit",
            "name": name,
            "message": opt_str(req, "message").unwrap_or("Merge branch"),
            "author": opt_str(req, "author").unwrap_or("giv-human <human@giv.local>"),
        });
        if let Some(m) = opt_str(req, "message") {
            creq["message"] = json!(m);
        }
        let cv = op_ws_commit(shared, &creq)?;
        return Ok(json!({
            "merged": true,
            "status": "merged",
            "commit_oid": cv["commit_oid"],
            "tree_oid": cv["tree_oid"],
            "conflicts": [],
            "ms": ms(started),
        }));
    }

    let rev = req_str(req, "rev")?;
    let no_commit = flag(req, "no_commit");
    let ff_only = flag(req, "ff_only");
    let _commit_guard = ws.commit_lock.lock().unwrap();
    let plan = OverlayPlan::start(&ws);
    ws.check_recovery()?;
    if ws.has_conflicts() {
        return Err(bad("workspace already has unresolved conflicts; run `giv resolve` first"));
    }
    let ctx = shared.read_ctx();
    let dirty_tracked: Vec<String> = ws
        .status(&ctx, false)?
        .into_iter()
        .filter(|e| matches!(e.kind, StatusKind::Modified | StatusKind::Deleted | StatusKind::Added))
        .map(|e| e.path)
        .collect();
    if !dirty_tracked.is_empty() {
        return Err(bad(format!(
            "cannot merge with uncommitted changes ({}); commit or `giv stash push` first",
            dirty_tracked.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
        )));
    }

    let (head_oid, head_tree) = {
        let v = ws.view.read().unwrap();
        (v.base, v.root)
    };
    check_attached_head(shared, &ws, head_oid)?;
    let theirs_oid = resolve_rev_spec(shared, Some(name), rev)?;
    let theirs_tree = shared.store.commit_tree(&theirs_oid)?;

    if merge::is_ancestor(&shared.store, &theirs_oid, &head_oid)? {
        return Ok(json!({
            "merged": true,
            "status": "up_to_date",
            "commit_oid": head_oid,
            "tree_oid": head_tree,
            "conflicts": [],
            "ms": ms(started),
        }));
    }

    if merge::is_ancestor(&shared.store, &head_oid, &theirs_oid)? {
        let target_ref = ws.target_ref.read().unwrap().clone();
        setbase::publish_base(
            shared,
            &ws,
            theirs_oid,
            theirs_tree,
            target_ref.as_deref().map(|branch| {
                RefUpdate::cas(
                    branch,
                    head_oid,
                    "merge_ff",
                    json!({ "from": head_oid, "to": theirs_oid }),
                )
            }),
        )?;
        return Ok(json!({
            "merged": true,
            "status": "fast_forward",
            "commit_oid": theirs_oid,
            "tree_oid": theirs_tree,
            "target_ref": target_ref,
            "conflicts": [],
            "ms": ms(started),
        }));
    }

    if ff_only {
        return Err(bad("not possible to fast-forward; aborting"));
    }

    let _tx = shared.store.begin_write_tx();
    let base_oid = merge::merge_base(&shared.store, &head_oid, &theirs_oid)?;
    let base_tree = merge::resolve_merge_base_tree(&shared.store, &head_oid, &theirs_oid)?;
    let merge_opts = merge::MergeOptions::for_branch_merge(
        merge::commit_timestamp(&shared.store, &head_oid),
        merge::commit_timestamp(&shared.store, &theirs_oid),
    );
    let res = merge::merge_trees_with_options(
        &shared.store,
        base_tree,
        Some(head_tree),
        Some(theirs_tree),
        merge_opts,
    )?;

    if res.conflicts.is_empty() {
        if no_commit {
            install_merge(
                shared,
                &ws,
                plan,
                &res,
                MergeInputs {
                    base: base_tree,
                    ours: head_tree,
                    theirs: theirs_tree,
                    label: rev,
                },
                Operation::Merge {
                    oid: theirs_oid,
                    label: rev.to_owned(),
                },
            )?;
            return Ok(json!({
                "merged": true,
                "status": "no_commit",
                "tree_oid": res.tree_oid,
                "conflicts": [],
                "notices": res.notices,
                "ms": ms(started),
            }));
        }

        let ts = now_unix();
        let author = sanitize_author(opt_str(req, "author").unwrap_or("giv-human <human@giv.local>"), ts);
        let msg = opt_str(req, "message")
            .map(str::to_string)
            .unwrap_or_else(|| format!("Merge '{rev}' into {}\n", ws.target_ref.read().unwrap().as_deref().unwrap_or(name)));
        let msg = if msg.ends_with('\n') { msg } else { format!("{msg}\n") };
        let merge_c = CommitObj {
            tree: res.tree_oid,
            parents: vec![head_oid, theirs_oid],
            author: author.clone(),
            committer: author,
            message: msg,
            extra_headers: vec![],
        };
        let merge_oid = shared.store.write_commit(&merge_c)?;
        shared.store.sync_slab()?;
        let target_ref = ws.target_ref.read().unwrap().clone();
        setbase::publish_base(
            shared,
            &ws,
            merge_oid,
            res.tree_oid,
            target_ref.as_deref().map(|branch| {
                RefUpdate::cas(
                    branch,
                    head_oid,
                    "merge",
                    json!({ "ours": head_oid, "theirs": theirs_oid }),
                )
            }),
        )?;
        return Ok(json!({
            "merged": true,
            "status": "merged",
            "commit_oid": merge_oid,
            "tree_oid": res.tree_oid,
            "target_ref": target_ref,
            "conflicts": [],
            "notices": res.notices,
            "ms": ms(started),
        }));
    }

    let conflict_entries = install_merge(
        shared,
        &ws,
        plan,
        &res,
        MergeInputs {
            base: base_tree,
            ours: head_tree,
            theirs: theirs_tree,
            label: rev,
        },
        Operation::Merge {
            oid: theirs_oid,
            label: rev.to_owned(),
        },
    )?;

    Ok(json!({
        "merged": false,
        "status": "conflicts",
        "base": base_oid,
        "ours": head_oid,
        "theirs": theirs_oid,
        "conflicts": conflict_entries,
        "notices": res.notices,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_cherry_pick(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let action = opt_str(req, "action").unwrap_or("start");
    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }

    if action == "abort" {
        let _commit_guard = ws.commit_lock.lock().unwrap();
        ws.check_recovery()?;
        if read_cherry_pick_head(&ws)?.is_none() {
            return Err(bad("no cherry-pick in progress"));
        }
        let (head_oid, head_tree) = {
            let v = ws.view.read().unwrap();
            (v.base, v.root)
        };
        take_auto_snapshot(shared, &ws, "auto:pre-cherry_pick-abort", false)?;
        setbase::publish_move(shared, &ws, head_oid, head_tree, None, setbase::Move::Abort(None))?;
        return Ok(json!({
            "cherry_picked": false,
            "aborted": true,
            "status": "aborted",
            "head": head_oid,
            "ms": ms(started),
        }));
    }

    if action == "continue" {
        let cp = read_cherry_pick_head(&ws)?.ok_or_else(|| bad("no cherry-pick in progress"))?;
        if ws.has_conflicts() {
            return Err(bad("cannot continue cherry-pick with unresolved conflicts; resolve and `git add` first"));
        }
        let creq = json!({
            "op": "ws_commit",
            "name": name,
            "message": cp.message,
            "author": opt_str(req, "author").unwrap_or(&cp.author),
        });
        let cv = op_ws_commit(shared, &creq)?;
        return Ok(json!({
            "cherry_picked": true,
            "picked": cp.oid,
            "commit_oid": cv["commit_oid"],
            "tree_oid": cv["tree_oid"],
            "conflicts": [],
            "ms": ms(started),
        }));
    }

    let rev = req_str(req, "rev")?;
    let no_commit = flag(req, "no_commit");
    let _commit_guard = ws.commit_lock.lock().unwrap();
    let plan = OverlayPlan::start(&ws);
    ws.check_recovery()?;
    if ws.has_conflicts() {
        return Err(bad("workspace already has unresolved conflicts; run `giv resolve` first"));
    }
    let ctx = shared.read_ctx();
    let dirty_tracked: Vec<String> = ws
        .status(&ctx, false)?
        .into_iter()
        .filter(|e| matches!(e.kind, StatusKind::Modified | StatusKind::Deleted | StatusKind::Added))
        .map(|e| e.path)
        .collect();
    if !dirty_tracked.is_empty() {
        return Err(bad(format!(
            "cannot cherry-pick with uncommitted changes ({}); commit or stash first",
            dirty_tracked.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
        )));
    }

    let pick_oid = resolve_rev_spec(shared, Some(name), rev)?;
    let pick_c = shared.store.read_commit(&pick_oid)?;
    let parent_tree = match pick_c.parents.first() {
        Some(p) => shared.store.commit_tree(p)?,
        None => shared.store.empty_tree_oid()?,
    };
    let (head_oid, head_tree) = {
        let v = ws.view.read().unwrap();
        (v.base, v.root)
    };
    check_attached_head(shared, &ws, head_oid)?;

    let _tx = shared.store.begin_write_tx();
    let merge_opts = merge::MergeOptions::for_commit_replay(
        merge::commit_timestamp(&shared.store, &head_oid),
        merge::parse_git_timestamp(&pick_c.committer),
    );
    let res = merge::merge_trees_with_options(
        &shared.store,
        Some(parent_tree),
        Some(head_tree),
        Some(pick_c.tree),
        merge_opts,
    )?;

    if res.conflicts.is_empty() {
        if no_commit {
            install_merge(
                shared,
                &ws,
                plan,
                &res,
                MergeInputs {
                    base: Some(parent_tree),
                    ours: head_tree,
                    theirs: pick_c.tree,
                    label: &format!("{} ({})", pick_oid.short(8), pick_c.subject()),
                },
                Operation::Keep,
            )?;
            return Ok(json!({
                "cherry_picked": true,
                "status": "no_commit",
                "picked": pick_oid,
                "tree_oid": res.tree_oid,
                "conflicts": [],
                "notices": res.notices,
                "ms": ms(started),
            }));
        }

        let ts = now_unix();
        let committer = sanitize_author(opt_str(req, "author").unwrap_or(&pick_c.committer), ts);
        let new_c = CommitObj {
            tree: res.tree_oid,
            parents: vec![head_oid],
            author: pick_c.author.clone(),
            committer,
            message: pick_c.message.clone(),
            extra_headers: strip_invalid_rewritten_headers(pick_c.extra_headers),
        };
        let new_oid = shared.store.write_commit(&new_c)?;
        shared.store.sync_slab()?;
        let target_ref = ws.target_ref.read().unwrap().clone();
        setbase::publish_base(
            shared,
            &ws,
            new_oid,
            res.tree_oid,
            target_ref
                .as_deref()
                .map(|branch| RefUpdate::cas(branch, head_oid, "cherry_pick", json!({ "picked": pick_oid }))),
        )?;
        return Ok(json!({
            "cherry_picked": true,
            "picked": pick_oid,
            "commit_oid": new_oid,
            "tree_oid": res.tree_oid,
            "target_ref": target_ref,
            "conflicts": [],
            "notices": res.notices,
            "ms": ms(started),
        }));
    }

    let label = format!("{} ({})", pick_oid.short(8), pick_c.subject());
    let conflict_entries = install_merge(
        shared,
        &ws,
        plan,
        &res,
        MergeInputs {
            base: Some(parent_tree),
            ours: head_tree,
            theirs: pick_c.tree,
            label: &label,
        },
        Operation::CherryPick(CherryPickState {
            oid: pick_oid,
            label: label.clone(),
            author: pick_c.author.clone(),
            message: pick_c.message.clone(),
        }),
    )?;

    Ok(json!({
        "cherry_picked": false,
        "picked": pick_oid,
        "conflicts": conflict_entries,
        "notices": res.notices,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_resolve(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let ws = find_ws(shared, name)?;
    let _commit = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let list_only = flag(req, "list");
    let all = flag(req, "all");
    let force = flag(req, "force");
    let side = opt_str(req, "side"); // None / "merged" | "ours" | "theirs"
    let paths = str_list(req, "paths").unwrap_or_default();

    if list_only || (paths.is_empty() && !all) {
        return Ok(json!({ "conflicts": ws.list_conflicts() }));
    }

    let _tx = shared.store.begin_write_tx();
    let mut plan = OverlayPlan::start(&ws);
    let mut remaining = ws.conflicts.read().unwrap().clone();
    let mut targets = Vec::new();
    // Choosing either side at the source or a destination selects the
    // whole rename. Manual and directory selections stay path-limited.
    let mut linked = HashSet::new();
    if !all && matches!(side, Some("ours" | "theirs")) {
        let explicit: HashSet<_> = paths.iter().map(|p| p.trim_matches('/')).collect();
        for entry in remaining.values() {
            if let Some(names) = &entry.rename_targets {
                if explicit.contains(entry.path.as_str()) || names.iter().any(|name| explicit.contains(name.as_str())) {
                    linked.insert(entry.path.clone());
                    linked.extend(names.iter().cloned());
                }
            }
        }
    }
    // A directory and one of its children can both be specified. Resolve
    // each conflict once, without interpreting literal names as pathspecs.
    remaining.retain(|path, entry| {
        let selected = all
            || paths.iter().any(|p| {
                let p = p.trim_matches('/');
                path == p || path.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
            });
        if selected {
            linked.remove(path);
        }
        let resolve = selected || linked.contains(path);
        if resolve {
            targets.push(entry.clone());
        }
        !resolve
    });
    if targets.is_empty() {
        return Ok(json!({ "resolved": [], "remaining": ws.list_conflicts() }));
    }

    let resolved: Vec<_> = targets.iter().map(|c| c.path.clone()).collect();
    let stage = ws.human || !ws.staged.read().unwrap().is_empty();
    match side {
        Some("ours" | "theirs") => {
            let root = ws.view.read().unwrap().root;
            let mut index = stage.then(|| ws.staged.read().unwrap().clone());
            for ce in targets {
                if ce.rename_targets.is_some() {
                    // Both sides deleted the source. It is only an index
                    // conflict, and a new untracked file may now live here.
                    continue;
                }
                if ce.base.is_some()
                    && ce.ours.is_some()
                    && ce.theirs.is_some()
                    && ce.reason.starts_with("rename/rename conflict: ours->")
                {
                    return Err(bad(
                        "legacy rename/rename conflict lacks destination stages; abort and retry the merge",
                    ));
                }
                if linked.contains(&ce.path) && !force {
                    let live = read_live_ws_bytes(shared, &ws, &root, ce.path.as_bytes())?;
                    let unchanged = live.is_some_and(|(kind, bytes)| {
                        Some(kind.git_mode()) == ce.modes[1].or(ce.modes[2])
                            && Some(Oid::hash_git_object(crate::oid::ObjKind::Blob, &bytes)) == ce.ours.or(ce.theirs)
                    });
                    if !unchanged {
                        return Err(bad(format!(
                            "rename destination {:?} changed; resolve it explicitly",
                            ce.path
                        )));
                    }
                }
                let (oid, mode) = if side == Some("ours") {
                    (ce.ours, ce.modes[1])
                } else {
                    (ce.theirs, ce.modes[2])
                };
                let path = ce.path.as_bytes().to_vec();
                let wanted = oid.map(|oid| (kind_from_mode(mode), oid));
                if let Some(index) = &mut index {
                    let base = shared
                        .store
                        .lookup_path_shallow(&root, &path)?
                        .map(|e| (e.kind, e.oid));
                    stage_choice(shared, index, &ce.path, base, wanted)?;
                }
                plan.files.push(match wanted {
                    Some((kind, data)) => OverlayOp::Write { path, kind, data },
                    None => OverlayOp::Delete { path },
                });
            }
            plan.index = index;
        }
        None | Some("merged") => {
            plan.index = ws.plan_manual_resolution(&shared.read_ctx(), &resolved, force, stage)?;
        }
        Some(other) => {
            return Err(bad(format!(
                "unknown resolve side `{other}` (expected ours, theirs, or merged)"
            )))
        }
    }
    plan.conflicts = Some(remaining);
    plan.publish_selection(shared, &ws)?;

    Ok(json!({ "resolved": resolved, "remaining": ws.list_conflicts() }))
}

pub(crate) fn op_ws_stash_push(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.has_conflicts() {
        return Err(bad("cannot stash while workspace has unresolved conflicts"));
    }
    let mut plan = OverlayPlan::start(&ws);
    let paths = str_list(req, "paths").filter(|v| !v.is_empty());
    let message = opt_str(req, "message")
        .filter(|m| !m.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let base = ws.view.read().unwrap().base;
            format!("WIP on {name} at {}", base.short(8))
        });

    let _tx = shared.store.begin_write_tx();
    let ctx = shared.read_ctx();
    let selected = paths.as_deref().unwrap_or_default();
    let filter = crate::pathspec::Paths::query(selected, opt_str(req, "op") == Some("git_stash_push"))?;
    let staged = ws.staged.read().unwrap().clone();
    let status = ws.status(&ctx, false)?;
    if opt_str(req, "op") == Some("git_stash_push") && paths.is_some() {
        let root = ws.view.read().unwrap().root;
        let mut files = Vec::new();
        shared.store.list_files_shallow(&root, b"", &mut files)?;
        let mut known: BTreeSet<String> = files
            .into_iter()
            .map(|(path, _)| String::from_utf8_lossy(&path).into_owned())
            .collect();
        for (path, entry) in &staged {
            if matches!(entry, StagedEntry::Delete) {
                known.remove(path);
            } else {
                known.insert(path.clone());
            }
        }
        if !flag(req, "tracked_only") {
            known.extend(status.iter().filter(|e| !e.ignored).map(|e| e.path.clone()));
        }
        if let Some(missing) = filter.unmatched_names(known.iter().map(String::as_str)) {
            if !flag(req, "tracked_only") && !known.iter().any(|path| filter.matches(path)) {
                return Ok(json!({ "stashed": false, "message": "no local changes to save" }));
            }
            return Err(bad(format!(
                "pathspec '{missing}' did not match any files known to git"
            )));
        }
    }
    // Expand once in the daemon. The epoch captured above prevents a FUSE
    // edit between this selection and publication from changing its meaning.
    let selected_work: HashSet<&str> = status
        .iter()
        .filter(|e| !e.ignored && (!flag(req, "tracked_only") || e.kind != StatusKind::Untracked))
        .filter(|e| filter.matches(&e.path))
        .map(|e| e.path.as_str())
        .collect();
    if selected_work.is_empty() {
        return Ok(json!({ "stashed": false, "message": "no local changes to save" }));
    }
    // A live intent-to-add cannot be represented in the complete saved
    // index, even outside the pathspec. A deleted intent has no bytes to
    // save and is omitted from that tree, as in Git's temporary index.
    let mut missing_intents = BTreeSet::new();
    {
        let _gate = ws.gate.read().unwrap();
        let view = ws.view.read().unwrap();
        for (path, se) in &staged {
            if matches!(se, StagedEntry::Intent { .. }) {
                if view.find_shallow(&ctx, path.as_bytes())?.is_some() {
                    return Err(bad("cannot stash intent-to-add entries; stage or unstage them first"));
                }
                missing_intents.insert(path.clone());
            }
        }
    }
    let empty_patch = paths.is_some() && selected_work.iter().all(|p| missing_intents.contains(*p));
    let work_paths = Some(SnapshotPaths::TrackedChanges(selected_work));
    let mut snap = ws.build_snapshot_filtered_in_tx(&ctx, Some(format!("stash: {message}")), true, work_paths, true)?;
    let index = ws.build_snapshot_staged_in_tx(&ctx, Some(format!("stash index: {message}")))?;
    if snap.changes.is_empty() && !staged.keys().any(|p| filter.matches(p)) {
        return Ok(json!({
            "stashed": false,
            "message": "no local changes to save",
            "ms": ms(started),
        }));
    }

    // Git skips checkout of an empty index after resetting to HEAD. The
    // saved index still records every deletion for a later pop --index.
    let keep_index = flag(req, "keep_index")
        && !(paths.is_none()
            && flag(req, "skip_empty_index")
            && index.tree_oid == Some(Oid::hash_git_object(crate::oid::ObjKind::Tree, b"")));
    let mut staged = ws.staged.read().unwrap().clone();
    let mut changed_paths: BTreeSet<String> = snap
        .changes
        .iter()
        .map(|d| match d {
            SnapshotDelta::Set { path, .. } | SnapshotDelta::Delete { path } => path.clone(),
        })
        .collect();
    changed_paths.extend(staged.keys().filter(|p| filter.matches(p)).cloned());
    plan.files.reserve(changed_paths.len());
    for p in &changed_paths {
        let path = p.as_bytes().to_vec();
        let op = match staged.get(p).filter(|_| keep_index) {
            Some(se @ StagedEntry::Set { oid, .. }) => OverlayOp::Write {
                path,
                kind: se.kind().unwrap(),
                data: *oid,
            },
            Some(StagedEntry::Intent { .. }) => OverlayOp::Delete { path },
            Some(StagedEntry::Delete) => OverlayOp::Delete { path },
            None => OverlayOp::RevertToLower { path },
        };
        plan.files.push(op);
        if !keep_index || missing_intents.contains(p) {
            staged.remove(p);
        }
    }
    if !keep_index || missing_intents.iter().any(|p| filter.matches(p)) {
        plan.index = Some(staged);
    }
    // Overlay the selected captured paths onto the full index, in that
    // order: an excluded staged parent must not hide a selected child.
    let selected_tree = snap.tree_oid.expect("computed stash tree");
    let mut index_worktree_parents = Vec::new();
    if index.changes.iter().any(|d| {
        let (SnapshotDelta::Set { path, .. } | SnapshotDelta::Delete { path }) = d;
        !filter.matches(path)
    }) {
        for (path, value) in &*ws.staged.read().unwrap() {
            if !filter.matches(path)
                && matches!(value, StagedEntry::Set { .. })
                && shared
                    .store
                    .lookup_path_shallow(&selected_tree, path.as_bytes())?
                    .is_some_and(|e| e.kind.is_dir())
                && changed_paths.iter().any(|p| p.starts_with(&format!("{path}/")))
            {
                // Git keeps this tracked parent in its worktree tree and
                // the selected descendants in a separate untracked tree.
                // Our saved index retains the parent bytes; remember that
                // overlay when applying the captured descendants later.
                index_worktree_parents.push(path.clone());
            }
        }
        let mut patches = Vec::new();
        for path in &changed_paths {
            patches.push(match shared.store.lookup_path(&selected_tree, path.as_bytes())? {
                Some(e) => TreePatch::Set {
                    path: path.as_bytes().to_vec(),
                    kind: e.kind,
                    oid: e.oid,
                    size: e.size,
                },
                None => TreePatch::Delete {
                    path: path.as_bytes().to_vec(),
                },
            });
        }
        let tree = shared
            .store
            .patch_tree(index.tree_oid.expect("computed index tree"), &patches)?;
        snap.changes = merge::diff_trees(&shared.store, Some(&snap.base_tree), Some(&tree))?
            .into_iter()
            .map(|d| -> io::Result<SnapshotDelta> {
                Ok(match d.new_oid {
                    Some(oid) => SnapshotDelta::Set {
                        path: d.path,
                        executable: d.new_mode == Some(0o100755),
                        symlink: d.new_mode == Some(0o120000),
                        oid,
                        size: shared.store.object_header(&oid)?.1,
                    },
                    None => SnapshotDelta::Delete { path: d.path },
                })
            })
            .collect::<io::Result<_>>()?;
        snap.tree_oid = Some(tree);
        snap.id.clear();
        crate::meta::MetaStore::assign_snapshot_id(&mut snap);
    }
    for path in &index_worktree_parents {
        let pb = path.as_bytes().to_vec();
        // A selected child implicitly removes the conflicting index parent.
        // Prune only an empty directory, preserving all unselected children.
        plan.files.push(OverlayOp::PruneEmptyDir { path: pb.clone() });
        plan.files.push(OverlayOp::Delete { path: pb });
        let head = shared
            .store
            .lookup_path_shallow(&snap.base_tree, path.as_bytes())?
            .filter(|e| !e.kind.is_dir())
            .map(|e| (e.kind, e.oid));
        let cleanup_index = plan.index.get_or_insert_with(|| ws.staged.read().unwrap().clone());
        stage_choice(shared, cleanup_index, path, head, None)?;
    }
    let keep_index_error = if flag(req, "keep_index") && paths.is_some() {
        let mut files = Vec::new();
        shared
            .store
            .list_files_shallow(&index.tree_oid.expect("computed index tree"), b"", &mut files)?;
        let known: Vec<_> = files.iter().map(|(path, _)| String::from_utf8_lossy(path)).collect();
        filter.unmatched_names(known.iter().map(|path| path.as_ref()))
    } else {
        None
    };
    let index = (!index.changes.is_empty()).then_some(index);
    let entry = StashEntry {
        id: String::new(),
        workspace: name.to_string(),
        base_commit: snap.base_commit,
        base_tree: snap.base_tree,
        snapshot_id: snap.id.clone(),
        index_snapshot_id: index.as_ref().map(|s| s.id.clone()),
        index_worktree_parents,
        include_untracked: !flag(req, "tracked_only"),
        message,
        created_at: now_unix(),
    };
    let mut snapshots = vec![snap];
    snapshots.extend(index);
    let mut stash = None;
    plan.publish(
        shared,
        &ws,
        None,
        Some(Box::new(|receipt| {
            stash = Some(shared.meta.push_stash(entry, snapshots, Some(receipt))?);
            Ok(())
        })),
    )?;

    Ok(json!({
        "stashed": true,
        "stash": stash,
        "changed_files": changed_paths,
        "keep_index_error": keep_index_error,
        "empty_patch": empty_patch,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_stash_list(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws = opt_str(req, "name").or_else(|| opt_str(req, "workspace"));
    let list = shared.meta.list_stashes(ws);
    let items: Vec<Value> = list
        .into_iter()
        .enumerate()
        .map(|(idx, s)| {
            json!({
                "index": idx,
                "ref": format!("stash@{{{idx}}}"),
                "id": s.id,
                "workspace": s.workspace,
                "base_commit": s.base_commit,
                "snapshot_id": s.snapshot_id,
                "message": s.message,
                "created_at": s.created_at,
            })
        })
        .collect();
    Ok(json!({ "stashes": items }))
}

// Git keeps the symlink under its own name and places the conflicting
// regular file beside it. Reserve both names before publishing any edits.
fn split_stash_types(
    shared: &Shared,
    ws: &Workspace,
    paths: &BTreeSet<String>,
    plan: &mut OverlayPlan,
    conflicts: &mut BTreeMap<String, ConflictEntry>,
    entry: &ConflictEntry,
) -> io::Result<bool> {
    let (Some(ours), Some(theirs)) = (entry.ours, entry.theirs) else {
        return Ok(false);
    };
    let ours_link = kind_from_mode(entry.modes[1]) == EntryKind::Link;
    let theirs_link = kind_from_mode(entry.modes[2]) == EntryKind::Link;
    if ours_link == theirs_link {
        return Ok(false);
    }
    let (link, file, side, label) = if ours_link {
        (ours, theirs, 2, "Stashed changes")
    } else {
        (theirs, ours, 1, "Updated upstream")
    };
    let alternate = {
        let view = ws.view.read().unwrap();
        let staged = ws.staged.read().unwrap();
        let ctx = shared.read_ctx();
        let stem = format!("{}~{label}", entry.path);
        let mut candidate = stem.clone();
        let mut suffix = 0;
        loop {
            if candidate.rsplit('/').next().unwrap().len() > 255 {
                return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
            }
            if !paths.contains(&candidate)
                && !conflicts.contains_key(&candidate)
                && !staged.contains_key(&candidate)
                && shared
                    .store
                    .lookup_path_shallow(&view.root, candidate.as_bytes())?
                    .is_none()
            {
                if view.find_shallow(&ctx, candidate.as_bytes())?.is_some() {
                    return Err(bad(format!("untracked path would be overwritten: {candidate}")));
                }
                break;
            }
            candidate = format!("{stem}_{suffix}");
            suffix += 1;
        }
        candidate
    };
    plan.files.push(OverlayOp::Write {
        path: entry.path.as_bytes().to_vec(),
        kind: EntryKind::Link,
        data: link,
    });
    plan.files.push(OverlayOp::Write {
        path: alternate.as_bytes().to_vec(),
        kind: kind_from_mode(entry.modes[side]),
        data: file,
    });
    for (path, is_link) in [(entry.path.clone(), true), (alternate, false)] {
        let mut part = entry.clone();
        part.path = path.clone();
        for (i, oid) in [&mut part.base, &mut part.ours, &mut part.theirs]
            .into_iter()
            .enumerate()
        {
            if (kind_from_mode(part.modes[i]) == EntryKind::Link) != is_link {
                part.modes[i] = None;
                *oid = None;
            }
        }
        conflicts.insert(path, part);
    }
    Ok(true)
}

fn saved_stash_index(shared: &Shared, entry: &StashEntry) -> io::Result<(Oid, BTreeMap<String, StagedEntry>)> {
    let mut saved_index = BTreeMap::new();
    let mut tree = entry.base_tree;
    if let Some(id) = &entry.index_snapshot_id {
        let index = shared
            .meta
            .get_snapshot(id)
            .ok_or_else(|| bad("missing stash index snapshot"))?;
        tree = ensure_snapshot_tree(shared, &index)?;
        for delta in index.changes {
            let (path, value) = match delta {
                SnapshotDelta::Set {
                    path,
                    oid,
                    size,
                    executable,
                    symlink,
                } => (
                    path,
                    StagedEntry::Set {
                        oid,
                        size,
                        executable,
                        symlink,
                    },
                ),
                SnapshotDelta::Delete { path } => (path, StagedEntry::Delete),
            };
            saved_index.insert(path, value);
        }
    }
    Ok((tree, saved_index))
}

pub(crate) fn op_ws_stash_apply(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let spec = opt_str(req, "stash");
    let pop = flag(req, "pop");
    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.has_conflicts() {
        return Err(bad("cannot apply stash while workspace has unresolved conflicts"));
    }

    let mut plan = OverlayPlan::start(&ws);
    let entry = shared
        .meta
        .resolve_stash(spec, Some(name))
        .ok_or_else(|| super::reference_error(io::Error::new(io::ErrorKind::NotFound, "stash not found")))?;
    let snap = shared
        .meta
        .get_snapshot(&entry.snapshot_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("stash snapshot `{}` missing", entry.snapshot_id)))?;
    let stash_tree = ensure_snapshot_tree(shared, &snap)?;
    let head_root = ws.view.read().unwrap().root;

    let (saved_index_tree, saved_index) = saved_stash_index(shared, &entry)?;
    let _tx = shared.store.begin_write_tx();
    let lookup = |root: &Oid, path: &str| {
        shared
            .store
            .lookup_path_shallow(root, path.as_bytes())
            .map(|entry| entry.filter(|e| !e.kind.is_dir()).map(|e| (e.kind, e.oid)))
    };
    let restore_index = flag(req, "restore_index");
    let mut staged = ws.staged.read().unwrap().clone();
    let current_index_tree = ws
        .build_snapshot_staged_in_tx(&shared.read_ctx(), None)?
        .tree_oid
        .expect("computed current index tree");
    let apply_index = if restore_index && !saved_index.is_empty() {
        current_index_tree != saved_index_tree
    } else {
        false
    };
    let mut paths: BTreeSet<_> = merge::diff_trees(&shared.store, Some(&entry.base_tree), Some(&stash_tree))?
        .into_iter()
        .map(|d| d.path)
        .collect();
    paths.extend(entry.index_worktree_parents.iter().cloned());
    let mut index_only_files = HashSet::new();
    for (path, value) in &saved_index {
        let base = lookup(&entry.base_tree, path)?;
        if base.is_none() && matches!(value, StagedEntry::Set { .. }) {
            // A missing addition can be recovered from the saved index. A
            // directory at that name already has its own worktree contents.
            match shared
                .store
                .lookup_path_shallow(&stash_tree, path.as_bytes())?
            {
                None => {
                    paths.insert(path.clone());
                }
                Some(e) if e.kind.is_dir() && !entry.index_worktree_parents.contains(path) => {
                    if pop && !restore_index {
                        return Err(bad(format!(
                            "staged file {path} is a directory in the saved worktree; use stash pop --index"
                        )));
                    }
                    index_only_files.insert(path.as_str());
                }
                Some(_) => {}
            }
        }
        if apply_index {
            let current = match staged.get(path) {
                Some(se @ StagedEntry::Set { oid, .. }) => Some((se.kind().unwrap(), *oid)),
                Some(StagedEntry::Delete | StagedEntry::Intent { .. }) => None,
                None => lookup(&head_root, path)?,
            };
            if current == base {
                staged.insert(path.clone(), value.clone());
                continue;
            }
            let patched = match (base, current, value) {
                (Some((base_kind, base_oid)), Some((current_kind, current_oid)), StagedEntry::Set { oid, .. })
                    if matches!(base_kind, EntryKind::File | EntryKind::Exec)
                        && matches!(current_kind, EntryKind::File | EntryKind::Exec)
                        && matches!(value.kind(), Some(EntryKind::File | EntryKind::Exec)) =>
                {
                    let saved_kind = value.kind().unwrap();
                    let kind = if saved_kind == base_kind {
                        current_kind
                    } else {
                        saved_kind
                    };
                    merge::apply_index_patch(
                        &shared.store.blob(&base_oid)?,
                        &shared.store.blob(oid)?,
                        &shared.store.blob(&current_oid)?,
                    )
                    .map(|bytes| shared.store.write_blob(&bytes).map(|oid| (kind, oid)))
                    .transpose()?
                }
                _ => None,
            };
            let Some(wanted) = patched else {
                // Validate every hunk before publication. An individual
                // matching entry is not an already-applied index tree.
                return Ok(json!({
                    "applied": false, "popped": false, "stash": entry,
                    "index_conflicts": [path], "conflicts": [], "ms": ms(started),
                }));
            };
            stage_choice(shared, &mut staged, path, lookup(&head_root, path)?, Some(wanted))?;
        }
    }

    plan.files.reserve(paths.len());
    let mut conflicts = BTreeMap::new();
    let mut merged = Vec::new();
    let mut untracked_collisions = Vec::new();
    for path in &paths {
        if entry
            .index_worktree_parents
            .iter()
            .any(|p| path.starts_with(&format!("{p}/")))
        {
            untracked_collisions.push(path.clone());
            continue;
        }
        let pb = path.as_bytes();
        let base = read_tree_blob(shared, Some(&entry.base_tree), pb)?;
        let mut theirs = read_tree_blob(shared, Some(&stash_tree), pb)?;
        if entry.index_worktree_parents.contains(path) {
            let se @ StagedEntry::Set { oid, .. } =
                saved_index.get(path).ok_or_else(|| bad("missing saved index parent"))?
            else {
                return Err(bad("invalid saved index parent"));
            };
            theirs = Some((se.kind().unwrap(), *oid, shared.store.blob(oid)?.to_vec()));
        }
        let ours = read_live_ws_bytes(shared, &ws, &head_root, pb)?.map(|(k, b)| (k, None, b));
        let saved = saved_index.get(path);
        let tracked = base.is_some() || saved.is_some();
        let addition = base.is_none() && matches!(saved, Some(StagedEntry::Set { .. }));
        if addition
            && ours.is_some()
            && lookup(&head_root, path)?.is_none()
            && !ws.staged.read().unwrap().contains_key(path)
        {
            return Err(bad(format!("untracked path would be overwritten: {path}")));
        }
        if addition && theirs.is_none() {
            if let Some(se @ StagedEntry::Set { oid, .. }) = saved {
                theirs = Some((se.kind().unwrap(), *oid, shared.store.blob(oid)?.to_vec()));
            }
        }
        if theirs.is_some() {
            // A staged parent file implicitly deletes its tracked children.
            // Those children belong only to the saved worktree.
            if entry.include_untracked
                && matches!(saved, Some(StagedEntry::Delete))
                && !path
                    .match_indices('/')
                    .any(|(end, _)| index_only_files.contains(&path[..end]))
            {
                // A replacement was saved both as a tracked change and as
                // untracked content. Git applies the tracked copy but keeps
                // the stash when the second checkout would overwrite it.
                untracked_collisions.push(path.clone());
            } else if base.is_none() && !addition && ours.is_some() {
                untracked_collisions.push(path.clone());
                continue;
            }
        }
        // Git merges the saved worktree with the current index. Unstaged
        // edits are not a merge input: preserve them when the index result
        // is unchanged, and refuse before publication if checkout needs them.
        let indexed = read_tree_blob(shared, Some(&current_index_tree), pb)?;
        let merge_ours = if tracked {
            indexed.as_ref().map(|(k, id, bytes)| (*k, Some(*id), bytes.clone()))
        } else {
            ours.clone()
        };
        let (op, ce) = resolve_3way_path_to_overlay(
            shared,
            path,
            base,
            merge_ours,
            theirs,
            "Updated upstream",
            "Stashed changes",
        )?;
        if tracked && !entry.index_worktree_parents.contains(path) {
            let original = indexed.as_ref().map(|(k, _, b)| (*k, b.as_slice()));
            let live = ours.as_ref().map(|(k, _, b)| (*k, b.as_slice()));
            let wanted = match &op {
                OverlayOp::Write { kind, data, .. } => Some((*kind, data.as_slice())),
                _ => None,
            };
            if ce.is_none() && wanted == original {
                continue;
            }
            if live != original {
                return Ok(json!({
                    "applied": false, "popped": false, "stash": entry,
                    "local_changes": [path], "conflicts": [], "ms": ms(started),
                }));
            }
        }
        if let Some(c) = ce {
            if !split_stash_types(shared, &ws, &paths, &mut plan, &mut conflicts, &c)? {
                plan.add(&shared.store, op)?;
                conflicts.insert(path.clone(), c);
            }
        } else {
            plan.add(&shared.store, op)?;
            if tracked {
                let wanted = match plan.files.last() {
                    Some(OverlayOp::Write { kind, data, .. }) => Some((*kind, *data)),
                    _ => None,
                };
                merged.push((path, addition, wanted));
            }
        }
    }
    // Git leaves clean merges staged alongside conflicts. On a clean pop
    // without --index only new tracked files stay staged at their worktree version.
    if !conflicts.is_empty() {
        staged = ws.staged.read().unwrap().clone();
        staged.retain(|p, _| !conflicts.contains_key(p));
    }
    let mut staged_paths = Vec::new();
    for (path, addition, wanted) in merged {
        if !conflicts.is_empty() || (addition && !restore_index && !staged.contains_key(path)) {
            let head = lookup(&head_root, path)?;
            if !conflicts.is_empty() || head.is_none() {
                stage_choice(shared, &mut staged, path, head, wanted)?;
                staged_paths.push(path.as_str());
            }
        }
    }
    StagedEntry::reconcile_files(&shared.store, &head_root, &mut staged, staged_paths)?;
    if *ws.staged.read().unwrap() != staged {
        plan.index = Some(staged);
    }
    let popped = pop && conflicts.is_empty() && untracked_collisions.is_empty();
    let conflict_entries: Vec<_> = conflicts.values().cloned().collect();
    if popped {
        plan.pop = Some(entry.id.clone());
    }
    if !conflicts.is_empty() {
        plan.conflicts = Some(conflicts);
    }
    plan.publish(shared, &ws, None, None)?;
    if !untracked_collisions.is_empty() {
        return Ok(json!({
            "applied": false, "popped": false, "stash": entry,
            "untracked_conflicts": untracked_collisions, "conflicts": conflict_entries,
            "ms": ms(started),
        }));
    }

    Ok(json!({
        "applied": conflict_entries.is_empty(),
        "popped": popped,
        "stash": entry,
        "touched_files": paths,
        "conflicts": conflict_entries,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_stash_drop(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws = opt_str(req, "name").or_else(|| opt_str(req, "workspace"));
    let spec = opt_str(req, "stash");
    let entry = shared
        .meta
        .resolve_stash(spec, ws)
        .ok_or_else(|| super::reference_error(io::Error::new(io::ErrorKind::NotFound, "stash not found")))?;
    let dropped = shared.meta.drop_stash(&entry.id)?;
    Ok(json!({ "dropped": dropped, "stash": entry }))
}

pub(crate) fn op_snap_mount(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    let mut r = req.clone();
    if let Some(obj) = r.as_object_mut() {
        obj.insert("readonly".into(), Value::Bool(true));
        if !obj.contains_key("name") {
            let sid = req_str(req, "snapshot")?;
            obj.insert("name".into(), Value::String(format!("ro-{sid}")));
        }
    }
    op_ws_create(shared, &r)
}

pub(crate) fn op_snap_get(shared: &Shared, req: &Value) -> io::Result<Value> {
    let sid = req_str(req, "snapshot")?;
    let mut snap_opt = shared.meta.get_snapshot(sid);
    if snap_opt.is_none() && shared.daemon_readonly {
        let _ = shared.meta.refresh();
        let _ = shared.store.refresh();
        snap_opt = shared.meta.get_snapshot(sid);
    }
    let snap = snap_opt
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
    let obs = snap
        .tree_oid
        .map(|t| shared.meta.query_observations(&t, None))
        .unwrap_or_default();
    Ok(json!({ "snapshot": snap, "observations": obs }))
}

pub(crate) fn op_snap_list(shared: &Shared) -> io::Result<Value> {
    Ok(json!({ "snapshots": shared.meta.list_snapshots() }))
}

pub(crate) fn op_snap_materialize(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    // Keep an adopted raw tree protected from the time it is resolved through
    // the entire materialization. Without the guard, compaction could freeze
    // its roots before pin_ephemeral_root sees this otherwise-detached tree.
    let _tx = shared.store.begin_write_tx();
    let dest = PathBuf::from(req_str(req, "dest")?);
    let threads = req.get("threads").and_then(Value::as_u64).unwrap_or(16) as usize;
    let tree_oid = if let Some(sid) = opt_str(req, "snapshot") {
        let snap = shared
            .meta
            .get_snapshot(sid)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
        ensure_snapshot_tree(shared, &snap)?
    } else if let Some(rev) = opt_str(req, "rev") {
        let oid = resolve_rev_spec(shared, opt_str(req, "workspace"), rev)?;
        shared.store.commit_tree(&oid)?
    } else {
        return Err(bad("snapshot or rev is required"));
    };
    pin_ephemeral_root(&_tx, shared, tree_oid, false);
    let ctx = shared.read_ctx();
    let count = crate::workspace::materialize_tree_with_ctx(&ctx, &tree_oid, &dest, threads)?;
    Ok(json!({ "dest": dest, "tree_oid": tree_oid, "files": count, "ms": ms(started) }))
}

fn advance_rebase(
    shared: &Shared,
    ws: &Workspace,
    mut state: RebaseState,
    plan: OverlayPlan,
    author_opt: Option<&str>,
    started: Instant,
) -> io::Result<Value> {
    let _tx = shared.store.begin_write_tx();
    let mut all_notices: Vec<String> = Vec::new();
    while !state.todo.is_empty() {
        let pick_oid = state.todo.remove(0);
        let pick_c = shared.store.read_commit(&pick_oid)?;
        let parent_tree = match pick_c.parents.first() {
            Some(p) => shared.store.commit_tree(p)?,
            None => shared.store.empty_tree_oid()?,
        };
        let merge_opts = merge::MergeOptions::for_commit_replay(
            merge::commit_timestamp(&shared.store, &state.current_base),
            merge::parse_git_timestamp(&pick_c.committer),
        );
        let res = merge::merge_trees_with_options(
            &shared.store,
            Some(parent_tree),
            Some(state.current_tree),
            Some(pick_c.tree),
            merge_opts,
        )?;
        all_notices.extend(res.notices.iter().cloned());
        if res.conflicts.is_empty() {
            // Skip patch that is already applied upstream (empty after replay unless original commit was empty).
            if res.tree_oid == state.current_tree && pick_c.tree != parent_tree {
                continue;
            }
            let ts = now_unix();
            let committer = sanitize_author(author_opt.unwrap_or(&pick_c.committer), ts);
            let new_c = CommitObj {
                tree: res.tree_oid,
                parents: vec![state.current_base],
                author: pick_c.author.clone(),
                committer,
                message: pick_c.message.clone(),
                extra_headers: strip_invalid_rewritten_headers(pick_c.extra_headers),
            };
            let new_oid = shared.store.write_commit(&new_c)?;
            state.current_base = new_oid;
            state.current_tree = res.tree_oid;
            state.replayed.push(new_oid);
            continue;
        }

        state.current_commit = Some(pick_oid);
        let conflict_entries = install_merge(
            shared,
            ws,
            plan,
            &res,
            MergeInputs {
                base: Some(parent_tree),
                ours: state.current_tree,
                theirs: pick_c.tree,
                label: &format!("{} ({})", pick_oid.short(8), pick_c.subject()),
            },
            Operation::Rebase(state.clone()),
        )?;

        return Ok(json!({
            "rebased": false,
            "status": "conflicts",
            "stopped_at": pick_oid,
            "current_base": state.current_base,
            "remaining": state.todo.len(),
            "replayed": state.replayed,
            "conflicts": conflict_entries,
            "notices": all_notices,
            "ms": ms(started),
        }));
    }

    // All commits replayed cleanly: finalize workspace base and attached branch ref.
    if let Some(tr) = &state.orig_ref {
        if shared.meta.get_ref(tr) != Some(state.orig_head) {
            return Err(bad(format!("branch {tr} moved during rebase; abort and retry")));
        }
    }
    shared.store.sync_slab()?;
    setbase::publish_move(
        shared,
        ws,
        state.current_base,
        state.current_tree,
        state.orig_ref.as_deref().map(|branch| {
            RefUpdate::cas(
                branch,
                state.orig_head,
                "rebase",
                json!({
                    "from": state.orig_head,
                    "onto": state.onto,
                    "to": state.current_base,
                    "replayed": state.replayed.len(),
                }),
            )
        }),
        setbase::Move::FinishRebase(
            state
                .orig_ref
                .clone()
                .map(setbase::Checkout::Attach)
                .unwrap_or(setbase::Checkout::Detach),
        ),
    )?;

    Ok(json!({
        "rebased": true,
        "status": "rebased",
        "commit_oid": state.current_base,
        "tree_oid": state.current_tree,
        "target_ref": state.orig_ref,
        "replayed": state.replayed,
        "conflicts": [],
        "notices": all_notices,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_rebase(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let action = opt_str(req, "action").unwrap_or("start");
    let author_opt = opt_str(req, "author");
    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    let plan = OverlayPlan::start(&ws);

    match action {
        "abort" => {
            let state = read_rebase_state(&ws)?.ok_or_else(|| bad("no rebase in progress"))?;
            let orig_tree = shared.store.commit_tree(&state.orig_head)?;
            take_auto_snapshot(shared, &ws, "auto:pre-rebase-abort", false)?;
            let checkout = state
                .orig_ref
                .clone()
                .map(setbase::Checkout::Attach)
                .unwrap_or(setbase::Checkout::Detach);
            setbase::publish_move(
                shared,
                &ws,
                state.orig_head,
                orig_tree,
                None,
                setbase::Move::Abort(Some(checkout)),
            )?;
            Ok(json!({
                "rebased": false,
                "status": "aborted",
                "commit_oid": state.orig_head,
                "target_ref": state.orig_ref,
                "ms": ms(started),
            }))
        }
        "skip" => {
            let mut state = read_rebase_state(&ws)?.ok_or_else(|| bad("no rebase in progress"))?;
            state.current_commit = None;
            state.checkpoint(shared, &ws, SyncMode::Reset)?;
            advance_rebase(shared, &ws, state, plan, author_opt, started)
        }
        "continue" => {
            let mut state = read_rebase_state(&ws)?.ok_or_else(|| bad("no rebase in progress"))?;
            if ws.has_conflicts() {
                let cpaths: Vec<String> = ws.list_conflicts().into_iter().map(|c| c.path).collect();
                return Err(bad(format!(
                    "unresolved conflicts remain: {} (fix markers and run `git add` / `giv resolve` first)",
                    cpaths.join(", ")
                )));
            }
            if let Some(pick_oid) = state.current_commit.take() {
                let pick_c = shared.store.read_commit(&pick_oid)?;
                let ctx = shared.read_ctx();
                let has_staged = !ws.staged.read().unwrap().is_empty();
                if has_staged {
                    let _tx = shared.store.begin_write_tx();
                    let snap = ws.snapshot_staged_in_tx(
                        &ctx,
                        &shared.meta,
                        Some("rebase-continue".into()),
                    )?;
                    let new_tree = snap.tree_oid.expect("staged snapshot always has tree");
                    if new_tree != state.current_tree {
                        let ts = now_unix();
                        let committer = sanitize_author(author_opt.unwrap_or(&pick_c.committer), ts);
                        let new_c = CommitObj {
                            tree: new_tree,
                            parents: vec![state.current_base],
                            author: pick_c.author.clone(),
                            committer,
                            message: pick_c.message.clone(),
                            extra_headers: strip_invalid_rewritten_headers(pick_c.extra_headers),
                        };
                        let new_oid = shared.store.write_commit(&new_c)?;
                        shared.store.sync_slab()?;
                        state.current_base = new_oid;
                        state.current_tree = new_tree;
                        state.replayed.push(new_oid);
                    }
                    state.checkpoint(shared, &ws, SyncMode::Keep)?;
                } else {
                    let dirty_tracked: Vec<String> = ws
                        .status(&ctx, false)?
                        .into_iter()
                        .filter(|e| {
                            matches!(
                                e.kind,
                                StatusKind::Modified | StatusKind::Deleted | StatusKind::Added
                            )
                        })
                        .map(|e| e.path)
                        .collect();
                    if !dirty_tracked.is_empty() {
                        return Err(bad(format!(
                            "modified files are not staged ({}); run `git add` before `git rebase --continue`",
                            dirty_tracked.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
                        )));
                    }
                    // Resolution resulted in no changes -> skip empty commit cleanly.
                }
            }
            advance_rebase(shared, &ws, state, plan, author_opt, started)
        }
        "start" => {
            if read_rebase_state(&ws)?.is_some() {
                return Err(bad("a rebase is already in progress; run --continue, --skip, or --abort"));
            }
            if ws.has_conflicts() {
                return Err(bad("workspace already has unresolved conflicts; resolve them first"));
            }
            let ctx = shared.read_ctx();
            let dirty_tracked: Vec<String> = ws
                .status(&ctx, false)?
                .into_iter()
                .filter(|e| {
                    matches!(
                        e.kind,
                        StatusKind::Modified | StatusKind::Deleted | StatusKind::Added
                    )
                })
                .map(|e| e.path)
                .collect();
            if !dirty_tracked.is_empty() {
                return Err(bad(format!(
                    "cannot rebase with uncommitted changes ({}); commit or stash first",
                    dirty_tracked.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
                )));
            }

            let onto_spec = req_str(req, "onto")?;
            let upstream_spec = opt_str(req, "upstream").unwrap_or(onto_spec);
            let (head_oid, head_tree) = {
                let v = ws.view.read().unwrap();
                (v.base, v.root)
            };
            check_attached_head(shared, &ws, head_oid)?;
            let onto_oid = resolve_rev_spec(shared, Some(name), onto_spec)?;
            let onto_tree = shared.store.commit_tree(&onto_oid)?;
            let upstream_oid = resolve_rev_spec(shared, Some(name), upstream_spec)?;
            let target_ref = ws.target_ref.read().unwrap().clone();

            if upstream_oid == onto_oid && merge::is_ancestor(&shared.store, &onto_oid, &head_oid)? {
                return Ok(json!({
                    "rebased": true,
                    "status": "up_to_date",
                    "commit_oid": head_oid,
                    "tree_oid": head_tree,
                    "target_ref": target_ref,
                    "replayed": [],
                    "conflicts": [],
                    "ms": ms(started),
                }));
            }
            if upstream_oid == onto_oid && merge::is_ancestor(&shared.store, &head_oid, &onto_oid)? {
                setbase::publish_base(
                    shared,
                    &ws,
                    onto_oid,
                    onto_tree,
                    target_ref.as_deref().map(|branch| {
                        RefUpdate::cas(
                            branch,
                            head_oid,
                            "rebase_ff",
                            json!({ "from": head_oid, "to": onto_oid }),
                        )
                    }),
                )?;
                return Ok(json!({
                    "rebased": true,
                    "status": "fast_forward",
                    "commit_oid": onto_oid,
                    "tree_oid": onto_tree,
                    "target_ref": target_ref,
                    "replayed": [],
                    "conflicts": [],
                    "ms": ms(started),
                }));
            }

            let stop_oid = merge::merge_base(&shared.store, &head_oid, &upstream_oid)?;
            let mut commits = Vec::new();
            let mut cur = head_oid;
            while commits.len() < 4096 {
                if Some(cur) == stop_oid || merge::is_ancestor(&shared.store, &cur, &upstream_oid)? {
                    break;
                }
                commits.push(cur);
                let c = shared.store.read_commit(&cur)?;
                match c.parents.first() {
                    Some(&p) => cur = p,
                    None => break,
                }
            }
            commits.reverse();

            let state = RebaseState {
                orig_head: head_oid,
                orig_ref: target_ref,
                onto: onto_oid,
                current_base: onto_oid,
                current_tree: onto_tree,
                todo: commits,
                current_commit: None,
                replayed: Vec::new(),
            };
            advance_rebase(shared, &ws, state, plan, author_opt, started)
        }
        other => Err(bad(format!(
            "unknown rebase action `{other}` (expected start, continue, skip, or abort)"
        ))),
    }
}

pub(crate) fn op_ws_revert(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let rev = req_str(req, "rev")?;
    let no_commit = flag(req, "no_commit");
    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    let _commit_guard = ws.commit_lock.lock().unwrap();
    let plan = OverlayPlan::start(&ws);
    ws.check_recovery()?;
    if ws.has_conflicts() {
        return Err(bad("workspace already has unresolved conflicts; resolve them first"));
    }
    let ctx = shared.read_ctx();
    let dirty_tracked: Vec<String> = ws
        .status(&ctx, false)?
        .into_iter()
        .filter(|e| matches!(e.kind, StatusKind::Modified | StatusKind::Deleted | StatusKind::Added))
        .map(|e| e.path)
        .collect();
    if !dirty_tracked.is_empty() {
        return Err(bad(format!(
            "cannot revert with uncommitted changes ({}); commit or stash first",
            dirty_tracked.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
        )));
    }

    let rev_oid = resolve_rev_spec(shared, Some(name), rev)?;
    let rev_c = shared.store.read_commit(&rev_oid)?;
    let parent_tree = match rev_c.parents.first() {
        Some(p) => shared.store.commit_tree(p)?,
        None => shared.store.empty_tree_oid()?,
    };
    let (head_oid, head_tree) = {
        let v = ws.view.read().unwrap();
        (v.base, v.root)
    };
    check_attached_head(shared, &ws, head_oid)?;

    let _tx = shared.store.begin_write_tx();
    let merge_opts = merge::MergeOptions::for_commit_replay(
        merge::commit_timestamp(&shared.store, &head_oid),
        Some(now_unix() as i64),
    );
    let res = merge::merge_trees_with_options(
        &shared.store,
        Some(rev_c.tree),
        Some(head_tree),
        Some(parent_tree),
        merge_opts,
    )?;

    if res.conflicts.is_empty() {
        if no_commit {
            install_merge(
                shared,
                &ws,
                plan,
                &res,
                MergeInputs {
                    base: Some(rev_c.tree),
                    ours: head_tree,
                    theirs: parent_tree,
                    label: &format!("parent of {} ({})", rev_oid.short(8), rev_c.subject()),
                },
                Operation::Keep,
            )?;
            return Ok(json!({
                "reverted": true,
                "status": "no_commit",
                "target_rev": rev_oid,
                "tree_oid": res.tree_oid,
                "conflicts": [],
                "notices": res.notices,
                "ms": ms(started),
            }));
        }

        let ts = now_unix();
        let author = sanitize_author(opt_str(req, "author").unwrap_or("giv-human <human@giv.local>"), ts);
        let msg = opt_str(req, "message")
            .filter(|m| !m.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!(
                    "Revert \"{}\"\n\nThis reverts commit {rev_oid}.\n",
                    rev_c.subject()
                )
            });
        let msg = if msg.ends_with('\n') { msg } else { format!("{msg}\n") };
        let new_c = CommitObj {
            tree: res.tree_oid,
            parents: vec![head_oid],
            author: author.clone(),
            committer: author,
            message: msg,
            extra_headers: vec![],
        };
        let new_oid = shared.store.write_commit(&new_c)?;
        shared.store.sync_slab()?;
        let target_ref = ws.target_ref.read().unwrap().clone();
        setbase::publish_base(
            shared,
            &ws,
            new_oid,
            res.tree_oid,
            target_ref
                .as_deref()
                .map(|branch| RefUpdate::cas(branch, head_oid, "revert", json!({ "reverted": rev_oid }))),
        )?;
        return Ok(json!({
            "reverted": true,
            "status": "reverted",
            "target_rev": rev_oid,
            "commit_oid": new_oid,
            "tree_oid": res.tree_oid,
            "target_ref": target_ref,
            "conflicts": [],
            "notices": res.notices,
            "ms": ms(started),
        }));
    }

    let conflict_entries = install_merge(
        shared,
        &ws,
        plan,
        &res,
        MergeInputs {
            base: Some(rev_c.tree),
            ours: head_tree,
            theirs: parent_tree,
            label: &format!("parent of {} ({})", rev_oid.short(8), rev_c.subject()),
        },
        Operation::Keep,
    )?;

    Ok(json!({
        "reverted": false,
        "status": "conflicts",
        "target_rev": rev_oid,
        "conflicts": conflict_entries,
        "notices": res.notices,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ws_clean(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let dry_run = flag(req, "dry_run");
    let force = flag(req, "force");
    let dirs = flag(req, "dirs");
    let include_ignored = flag(req, "ignored");
    let only_ignored = flag(req, "only_ignored");
    let paths: Vec<String> = match req.get("paths") {
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| bad("invalid clean paths"))?,
        None => Vec::new(),
    };
    let excludes: Vec<String> = match req.get("excludes") {
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| bad("invalid clean excludes"))?,
        None => Vec::new(),
    };
    if include_ignored && only_ignored {
        return Err(bad("cannot combine -x and -X"));
    }
    // A legacy shim treated -e as an unconditional protection, even with
    // -X, negation or subdirectory anchoring. Do not widen its selection.
    let prefix = opt_str(req, "prefix").unwrap_or("");
    if opt_str(req, "op") != Some("clean_with_excludes")
        && !excludes.is_empty()
        && (only_ignored || !prefix.is_empty() || excludes.iter().any(|rule| rule.starts_with('!')))
    {
        return Err(bad("upgrade the Git shim before combining clean exclusions"));
    }
    let git_paths = opt_str(req, "op") == Some("git_clean") || flag(req, "git_clean");
    if paths.iter().any(|p| p.is_empty() || p.starts_with('/')) {
        return Err(bad("empty or absolute clean path"));
    }
    if !dry_run && !force {
        return Err(bad(
            "refusing to clean untracked files without --force (-f) or --dry-run (-n)",
        ));
    }
    let ws = find_ws(shared, name)?;
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if !dry_run {
        take_auto_snapshot(shared, &ws, "auto:pre-clean", false)?;
    }
    let removed = setbase::clean_workspace(
        shared,
        &ws,
        &setbase::CleanOpts {
            dry_run,
            dirs,
            include_ignored,
            only_ignored,
            paths,
            git_paths,
            nested_repos: git_paths && flag(req, "nested_repos"),
            excludes,
            prefix: prefix.to_owned(),
        },
    )?;
    Ok(json!({
        "dry_run": dry_run,
        "removed": removed,
        "ms": ms(started),
    }))
}

/// Gets or updates per-workspace CitC-style sparse client view (`sparse.json`) and invalidates
/// affected FUSE dentries live.
pub(crate) fn op_ws_sparse(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let mode = opt_str(req, "mode").unwrap_or("show");
    let ws = find_ws(shared, name)?;

    if mode == "show" {
        let view = ws.view.read().unwrap();
        let sp = view.sparse.clone().unwrap_or_default();
        return Ok(json!({
            "workspace": name,
            "active": sp.is_active(),
            "include": sp.include,
            "exclude": sp.exclude,
            "ms": ms(started),
        }));
    }

    let parse_list = |key: &str| -> Vec<String> {
        req.get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };

    let _gate = ws.gate.write().unwrap();
    ws.check_recovery()?;
    let mut view = ws.view.write().unwrap();
    let next = match mode {
        "clear" => None,
        "set" => {
            let sp = crate::workspace::SparseSpec {
                include: parse_list("include"),
                exclude: parse_list("exclude"),
            }
            .normalized();
            sp.is_active().then_some(sp)
        }
        "add" => {
            let mut sp = view.sparse.clone().unwrap_or_default();
            sp.include.extend(parse_list("include"));
            sp.exclude.extend(parse_list("exclude"));
            let sp = sp.normalized();
            sp.is_active().then_some(sp)
        }
        other => return Err(bad(format!("invalid sparse mode `{other}` (expected show|set|add|clear)"))),
    };
    ws.save_sparse(next.as_ref())?;
    let prev_sparse = std::mem::replace(&mut view.sparse, next.clone());
    view.sparse_revision += 1;

    // Collect currently held FUSE nodes PLUS root tree entries and old/new sparse boundary names
    // so both positive and negative kernel dentries are invalidated immediately.
    let inval_pairs: Vec<(u64, Vec<u8>)> = {
        let nodes = ws.nodes.lock().unwrap();
        let mut pairs: Vec<(u64, Vec<u8>)> = nodes
            .select(|p| !p.is_empty())
            .into_iter()
            .filter_map(|(_, p)| {
                let (dir, child_name) = crate::workspace::split(&p);
                Some((nodes.peek(dir)?, child_name.to_vec()))
            })
            .collect();
        let root_id = ws.root_id();
        if let Ok(root_tree) = shared.store.tree_shallow(&view.root) {
            for e in &root_tree.entries {
                pairs.push((root_id, e.name.to_vec()));
            }
        }
        for sp_opt in [&prev_sparse, &next] {
            if let Some(sp) = sp_opt {
                for p in sp.include.iter().chain(sp.exclude.iter()) {
                    let (dir, child_name) = crate::workspace::split(p.as_bytes());
                    if let Some(pid) = nodes.peek(dir) {
                        pairs.push((pid, child_name.to_vec()));
                    }
                    if let Some(top) = p.split('/').next() {
                        pairs.push((root_id, top.as_bytes().to_vec()));
                    }
                }
            }
        }
        pairs.sort_unstable();
        pairs.dedup();
        pairs
    };
    let root_id = ws.root_id();
    let ws_root_tree = view.root;
    drop(view);
    drop(_gate);

    if let Some(ref sp) = next {
        let _ = shared.store.load_trees_bounded(
            &ws_root_tree,
            crate::store::configured_preload_trees(),
            Some(sp),
            shared.threads,
        );
    }

    if let Some(notifier) = shared.notifier.get() {
        let _ = notifier.inval_inode(INodeNo(root_id), 0, 0);
        for (parent_id, child_name) in &inval_pairs {
            let _ = notifier.inval_entry(INodeNo(*parent_id), OsStr::from_bytes(child_name));
        }
    }

    let sp = next.unwrap_or_default();
    Ok(json!({
        "workspace": name,
        "active": sp.is_active(),
        "include": sp.include,
        "exclude": sp.exclude,
        "invalidated": inval_pairs.len(),
        "ms": ms(started),
    }))
}

/// Captures an O(changed) immutable auto-snapshot for `ws`, deduplicating against the latest ring entry
/// so idle or unchanged workspaces never spam duplicate snapshots.
pub(crate) fn take_auto_snapshot(
    shared: &Shared,
    ws: &Workspace,
    trigger: &str,
    force_if_clean: bool,
) -> io::Result<Option<crate::workspace::AutoSnapEntry>> {
    if ws.readonly || shared.daemon_readonly {
        return Ok(None);
    }
    let ctx = shared.read_ctx();
    let dirty_entries = ws.status(&ctx, false)?;
    if dirty_entries.is_empty() && !force_if_clean {
        return Ok(None);
    }
    let epoch = ws.dirty_epoch.load(std::sync::atomic::Ordering::Relaxed);
    let snap = ws.snapshot(&ctx, &shared.meta, Some(trigger.to_string()), true)?;
    let cur_base = snap.base_commit;
    let cur_tree = snap.tree_oid;
    if let Some(last) = ws.list_auto_snaps().last() {
        if last.base_commit == cur_base && last.tree_oid == cur_tree && shared.meta.has_snapshot(&last.snapshot_id) {
            ws.last_snapped_epoch
                .store(epoch, std::sync::atomic::Ordering::Relaxed);
            return Ok(Some(last.clone()));
        }
    }
    let entry = ws.record_auto_snap(crate::workspace::AutoSnapEntry {
        seq: 0,
        snapshot_id: snap.id.clone(),
        base_commit: cur_base,
        tree_oid: cur_tree,
        trigger: trigger.to_string(),
        changed_count: snap.changes.len(),
        created_at: snap.created_at,
    })?;
    ws.last_snapped_epoch
        .store(epoch, std::sync::atomic::Ordering::Relaxed);
    Ok(Some(entry))
}

/// Lists CitC-style workspace history snapshots (auto-snapshots ring + manual snapshots), newest first.
pub(crate) fn op_ws_history(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(32) as usize;
    let ws = find_ws(shared, name)?;
    let mut history: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for e in ws.list_auto_snaps().into_iter().rev() {
        if shared.meta.has_snapshot(&e.snapshot_id) && seen.insert(e.snapshot_id.clone()) {
            history.push(json!({
                "seq": e.seq,
                "snapshot_id": e.snapshot_id,
                "base_commit": e.base_commit,
                "tree_oid": e.tree_oid,
                "trigger": e.trigger,
                "changed_count": e.changed_count,
                "created_at": e.created_at,
                "auto": true,
            }));
        }
    }
    for s in shared.meta.list_snapshots() {
        if s.workspace == ws.name && seen.insert(s.id.clone()) {
            history.push(json!({
                "seq": null,
                "snapshot_id": s.id,
                "base_commit": s.base_commit,
                "tree_oid": s.tree_oid,
                "trigger": s.label.unwrap_or_else(|| "manual".into()),
                "changed_count": s.changes.len(),
                "created_at": s.created_at,
                "auto": false,
            }));
        }
    }
    history.truncate(limit);
    Ok(json!({
        "workspace": name,
        "snapshots": history,
    }))
}

/// Returns all snapshot IDs for `ws` (both auto-snapshots and manual `giv snap` snapshots)
/// in oldest-to-newest creation order, so `@~1` is always the most recent snapshot.
pub(crate) fn workspace_snapshot_ids(shared: &Shared, ws: &Workspace) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    // `meta.list_snapshots()` is newest-first by `(created_at, monotonic_seq)`; reverse for oldest-to-newest.
    for s in shared.meta.list_snapshots().into_iter().rev() {
        if s.workspace == ws.name && seen.insert(s.id.clone()) {
            ids.push(s.id);
        }
    }
    for e in ws.list_auto_snaps() {
        if shared.meta.has_snapshot(&e.snapshot_id) && seen.insert(e.snapshot_id.clone()) {
            ids.push(e.snapshot_id);
        }
    }
    ids
}

/// CitC-style workspace time travel: restores BOTH base commit and uncommitted `upper/` + `white.log`
/// to any historical snapshot (or restores ONLY `paths` when path-filtered, leaving `base`, `staged`,
/// and unrelated edits intact). Always saves a pre-rewind safety snapshot first unless disabled.
pub(crate) fn op_ws_rewind(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let ws = find_ws(shared, name)?;
    let _commit = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.readonly || shared.daemon_readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }

    let snap_id = if let Some(sid) = opt_str(req, "snapshot_id").or_else(|| opt_str(req, "snapshot")) {
        let step_str = sid
            .strip_prefix("@~")
            .or_else(|| sid.strip_prefix("snap~"))
            .or_else(|| sid.strip_prefix("@snap~"));
        if let Some(n_str) = step_str {
            let steps: usize = n_str
                .parse()
                .map_err(|_| bad(format!("invalid rewind spec `{sid}` (expected @~N, snap~N, or snap_...)")))?;
            let ring = workspace_snapshot_ids(shared, &ws);
            if steps == 0 || steps > ring.len() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("cannot rewind {steps} step(s): workspace has {} snapshot(s)", ring.len()),
                ));
            }
            ring[ring.len() - steps].clone()
        } else {
            sid.to_string()
        }
    } else {
        let steps = req.get("steps").and_then(Value::as_u64).unwrap_or(1) as usize;
        let ring = workspace_snapshot_ids(shared, &ws);
        if steps == 0 || steps > ring.len() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("cannot rewind {steps} step(s): workspace has {} snapshot(s)", ring.len()),
            ));
        }
        ring[ring.len() - steps].clone()
    };

    let mut plan = OverlayPlan::start(&ws);
    let target_snap = shared
        .meta
        .get_snapshot(&snap_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{snap_id}` not found")))?;

    let paths: Vec<String> = str_list(req, "paths")
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().trim_matches('/').to_string())
        .filter(|s| !s.is_empty() && s != ".")
        .collect();

    // Path-filtered partial rewind: restore ONLY matching files/subtrees from `target_snap`
    // without changing workspace `base`, `staged`, or any unrelated dirty files.
    if !paths.is_empty() {
        let safety = if !flag(req, "no_safety_snap") {
            take_auto_snapshot(shared, &ws, "auto:pre-rewind-paths", false)?
        } else {
            None
        };

        let snap_tree = ensure_snapshot_tree(shared, &target_snap)?;
        let _tx = shared.store.begin_write_tx();
        let matches_filter = |rel: &[u8]| -> bool {
            let s = String::from_utf8_lossy(rel);
            paths.iter().any(|p| {
                s == p.as_str() || (s.len() > p.len() && s.starts_with(p.as_str()) && s.as_bytes()[p.len()] == b'/')
            })
        };

        let mut snap_files: std::collections::BTreeMap<Vec<u8>, crate::store::TreeEntry> =
            std::collections::BTreeMap::new();
        for p in &paths {
            let pb = p.as_bytes();
            if let Some(entry) = shared.store.lookup_path_shallow(&snap_tree, pb)? {
                if entry.kind == EntryKind::Dir {
                    let mut listed = Vec::new();
                    shared.store.list_files_shallow(&entry.oid, pb, &mut listed)?;
                    for (fp, fe) in listed {
                        snap_files.insert(fp, fe);
                    }
                } else {
                    snap_files.insert(pb.to_vec(), entry);
                }
            }
        }

        let (cur_root, cur_files, upper_set, white_set, whited_ancestors) = {
            let _gate = ws.gate.read().unwrap();
            let view = ws.view.read().unwrap();
            let cur_root = view.root;
            let whites_vec = view.whites();
            let white_set: std::collections::HashSet<Vec<u8>> = whites_vec.into_iter().collect();
            let mut upper_set: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
            let mut cur_files: BTreeSet<Vec<u8>> = BTreeSet::new();

            for (up_path, is_dir) in view.uppers() {
                if !is_dir && matches_filter(&up_path) {
                    cur_files.insert(up_path.clone());
                }
                upper_set.insert(up_path);
            }
            for p in &paths {
                let pb = p.as_bytes();
                if let Some(entry) = shared.store.lookup_path_shallow(&cur_root, pb)? {
                    if entry.kind == EntryKind::Dir {
                        let mut listed = Vec::new();
                        shared.store.list_files_shallow(&entry.oid, pb, &mut listed)?;
                        for (fp, _) in listed {
                            if !white_set.contains(&fp) && !view.has_whited_ancestor(&fp) {
                                cur_files.insert(fp);
                            }
                        }
                    } else if !white_set.contains(pb) && !view.has_whited_ancestor(pb) {
                        cur_files.insert(pb.to_vec());
                    }
                }
            }
            let whited_ancestors: std::collections::HashSet<Vec<u8>> = snap_files
                .keys()
                .filter(|k| view.has_whited_ancestor(k))
                .cloned()
                .collect();
            (cur_root, cur_files, upper_set, white_set, whited_ancestors)
        };

        let mut restored_paths = Vec::new();
        let mut deleted_paths = Vec::new();

        for (path, entry) in &snap_files {
            if entry.kind == EntryKind::Module {
                continue;
            }
            let lower_hit = shared.store.lookup_path_shallow(&cur_root, path)?;
            let matches_lower = lower_hit
                .as_ref()
                .is_some_and(|le| le.kind == entry.kind && le.oid == entry.oid);
            let under_whited_dir = whited_ancestors.contains(path);

            if matches_lower && !under_whited_dir {
                if !upper_set.contains(path) && !white_set.contains(path) {
                    // Already identical to snapshot via clean lower tree.
                    continue;
                }
                plan.files.push(OverlayOp::RevertToLower { path: path.clone() });
                restored_paths.push(String::from_utf8_lossy(path).into_owned());
            } else {
                plan.files.push(OverlayOp::Write {
                    path: path.clone(),
                    kind: entry.kind,
                    data: entry.oid,
                });
                restored_paths.push(String::from_utf8_lossy(path).into_owned());
            }
        }

        for path in &cur_files {
            if !snap_files.contains_key(path) {
                plan.files.push(OverlayOp::Delete { path: path.clone() });
                deleted_paths.push(String::from_utf8_lossy(path).into_owned());
            }
        }

        let replayed = plan.files.len();
        plan.publish(shared, &ws, None, None)?;
        return Ok(json!({
            "rewound": true,
            "partial": true,
            "workspace": name,
            "snapshot_id": target_snap.id,
            "replayed_changes": replayed,
            "restored_paths": restored_paths,
            "deleted_paths": deleted_paths,
            "safety_snapshot": safety.map(|s| s.snapshot_id),
            "ms": ms(started),
        }));
    }

    // Save current dirty state before rewinding so rewind itself is reversible!
    let safety = if !flag(req, "no_safety_snap") {
        take_auto_snapshot(shared, &ws, "auto:pre-rewind", false)?
    } else {
        None
    };

    // Snapshot deltas are relative to the captured tree. The workspace
    // may have been based on a snapshot rather than the commit's tree.
    let _tx = shared.store.begin_write_tx();
    for change in &target_snap.changes {
        plan.files.push(match change {
            SnapshotDelta::Set {
                path,
                executable,
                symlink,
                oid,
                ..
            } => {
                let kind = if *symlink {
                    EntryKind::Link
                } else if *executable {
                    EntryKind::Exec
                } else {
                    EntryKind::File
                };
                OverlayOp::Write {
                    path: path.as_bytes().to_vec(),
                    kind,
                    data: *oid,
                }
            }
            SnapshotDelta::Delete { path } => OverlayOp::Delete {
                path: path.as_bytes().to_vec(),
            },
        });
    }
    let replayed = plan.files.len();
    plan.index = Some(BTreeMap::new());
    plan.conflicts = Some(BTreeMap::new());
    plan.operation = Operation::Clear;
    plan.publish(
        shared,
        &ws,
        Some((target_snap.base_commit, target_snap.base_tree)),
        None,
    )?;

    Ok(json!({
        "rewound": true,
        "workspace": name,
        "snapshot_id": target_snap.id,
        "base_commit": target_snap.base_commit,
        "replayed_changes": replayed,
        "safety_snapshot": safety.map(|s| s.snapshot_id),
        "ms": ms(started),
    }))
}

/// Inspects, enables/disables, or resets per-workspace FUSE read-set tracing (`ws_trace`),
/// returning the repo-tree-filtered `{ read_files, listed_dirs, missing_paths, truncated }`.
pub(crate) fn op_ws_trace(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let ws = find_ws(shared, name)?;
    let reset = flag(req, "reset");
    let root = ws.view.read().unwrap().root;
    let trace = ws.take_trace(&shared.store, &root, reset)?;
    if let Some(en) = req.get("enable").and_then(Value::as_bool) {
        ws.enable_trace(en, false);
    }
    let enabled = ws.trace_enabled.load(Ordering::Relaxed);
    Ok(json!({
        "workspace": name,
        "enabled": enabled,
        "root": root,
        "read_files": trace.read_files,
        "listed_dirs": trace.listed_dirs,
        "missing_paths": trace.missing_paths,
        "truncated": trace.truncated,
        "counts": {
            "read_files": trace.read_files.len(),
            "listed_dirs": trace.listed_dirs.len(),
            "missing_paths": trace.missing_paths.len(),
        },
    }))
}
