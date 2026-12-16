//! Workspace lifecycle, snapshot, commit, staging, restore, stash, interactive merge/cherry-pick,
//! and conflict-resolution RPC handlers.

use super::{
    bad, ensure_snapshot_tree, find_ws, flag, ms, normalize_branch_ref, opt_str, pin_ephemeral_root, req_str,
    resolve_rev_spec, sanitize_author, str_list, strip_invalid_rewritten_headers, validate_ws_name,
};
use crate::fs::Shared;
use crate::merge;
use crate::meta::{now_unix, Change, ChangeRevision, ChangeStatus, SnapshotDelta, StashEntry};
use crate::oid::Oid;
use crate::setbase::{self, OverlayOp, SyncMode, SyncOutcome};
use crate::store::{CommitObj, EntryKind};
use crate::workspace::{ConflictEntry, StagedEntry, StatusKind, Workspace};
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

fn write_merge_head(ws: &Workspace, oid: Oid, label: &str) -> io::Result<()> {
    let bytes = json!({ "oid": oid, "label": label }).to_string();
    crate::workspace::write_whole(&ws.dir.join("merge_head.json"), bytes.as_bytes())
}

fn clear_merge_head(ws: &Workspace) {
    let _ = fs::remove_file(ws.dir.join("merge_head.json"));
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct CherryPickState {
    oid: Oid,
    label: String,
    author: String,
    message: String,
}

fn read_cherry_pick_head(ws: &Workspace) -> io::Result<Option<CherryPickState>> {
    crate::workspace::read_optional_json(&ws.dir, "cherry_pick_head.json")
}

fn write_cherry_pick_head(ws: &Workspace, st: &CherryPickState) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(st).map_err(io::Error::other)?;
    crate::workspace::write_whole(&ws.dir.join("cherry_pick_head.json"), &bytes)
}

fn clear_cherry_pick_head(ws: &Workspace) {
    let _ = fs::remove_file(ws.dir.join("cherry_pick_head.json"));
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct RebaseState {
    orig_head: Oid,
    orig_ref: Option<String>,
    onto: Oid,
    current_base: Oid,
    current_tree: Oid,
    todo: Vec<Oid>,
    current_commit: Option<Oid>,
    replayed: Vec<Oid>,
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
        roots.commits.extend([state.orig_head, state.onto, state.current_base]);
        roots.commits.extend(state.current_commit);
        roots.commits.extend(state.todo);
        roots.commits.extend(state.replayed);
        roots.trees.push(state.current_tree);
    }
    Ok(())
}

fn write_rebase_state(ws: &Workspace, state: &RebaseState) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    crate::workspace::write_whole(&ws.dir.join("rebase_state.json"), &bytes)
}

fn clear_rebase_state(ws: &Workspace) {
    let _ = fs::remove_file(ws.dir.join("rebase_state.json"));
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
    let Some(e) = shared.store.lookup_path(t, path)? else {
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
        .and_then(|t| shared.store.lookup_path(t, pb).ok().flatten())
        .is_some_and(|e| e.kind.is_dir());
    if ours_is_dir {
        return Ok((
            None,
            ConflictEntry {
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
    Ok(reflinked)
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
    let ws = Arc::new(Workspace::create(
        name.to_string(),
        slot,
        ws_dir,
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
    )?);
    let initialize = || -> io::Result<()> {
        if let Some(ref sp) = initial_sparse {
            ws.view.write().unwrap().sparse = Some(sp.clone());
            ws.save_sparse(Some(sp))?;
        }
        if let Some(ref tr) = target_ref {
            if !readonly && !shared.daemon_readonly && shared.meta.get_ref(tr).is_none() {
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
    if flag(req, "trace_reads") {
        ws.enable_trace(true, true);
    }

    {
        let mut tbl = shared.table.write().unwrap();
        if tbl.by_name.contains_key(name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("workspace `{name}` already exists"),
            ));
        }
        tbl.by_name.insert(name.to_string(), slot);
        tbl.by_token.insert(ws.token.clone(), slot);
        tbl.by_slot.insert(slot, ws.clone());
    }
    shared.changed_list();
    if let Some(n) = shared.notifier.get() {
        let _ = n.inval_entry(INodeNo(1), OsStr::new(name));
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
        let ws = Arc::new(Workspace::create(
            dst_name.to_string(),
            slot,
            ws_dir,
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
        )?);
        if let Some(ref sp) = sparse {
            ws.view.write().unwrap().sparse = Some(sp.clone());
            ws.save_sparse(Some(sp))?;
        }
        {
            let mut tbl = shared.table.write().unwrap();
            tbl.by_name.insert(dst_name.to_string(), slot);
            tbl.by_token.insert(ws.token.clone(), slot);
            tbl.by_slot.insert(slot, ws.clone());
        }
        shared.changed_list();
        if let Some(n) = shared.notifier.get() {
            let _ = n.inval_entry(INodeNo(1), OsStr::new(dst_name));
        }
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
    let mut dst_ws = Workspace::create(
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
                    && shared.store.lookup_path(&root, rel_path)?.is_none()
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
            fs::set_permissions(real, fs::Permissions::from_mode(mode))?;
        }
        for w in &whites {
            dst_view.add_white(w);
        }
        if !whites.is_empty() {
            dst_ws.rewrite_whites(&dst_view)?;
        }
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

    let finish = || -> io::Result<(usize, usize)> {
        let counts = populate()?;
        let final_name = ws_dir.strip_prefix(&shared.state).map_err(io::Error::other)?;
        crate::longpath::rename_rel(
            &shared.state,
            None,
            temporary.as_bytes(),
            final_name.as_os_str().as_bytes(),
            libc::RENAME_NOREPLACE,
        )?;
        Ok(counts)
    };
    let result = finish();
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
    dst_ws.upper_dir = ws_dir.join("upper");
    dst_ws.dir = ws_dir;
    let dst_ws = Arc::new(dst_ws);
    if let Some(ref tr) = target_ref {
        if !shared.daemon_readonly && shared.meta.get_ref(tr).is_none() {
            if let Err(e) = shared.meta.create_ref(
                tr,
                base,
                dst_name,
                json!({ "workspace": dst_name, "cloned_from": src_name }),
            ) {
                let scratch = shared.state.join(&temporary);
                fs::rename(&dst_ws.dir, &scratch)?;
                let _ = super::remove_disposable(&scratch);
                return Err(e);
            }
        }
    }

    {
        // The pending name reservation remains held through publication.
        let mut tbl = shared.table.write().unwrap();
        tbl.by_name.insert(dst_name.to_string(), slot);
        tbl.by_token.insert(dst_ws.token.clone(), slot);
        tbl.by_slot.insert(slot, dst_ws.clone());
    }
    shared.changed_list();
    if let Some(n) = shared.notifier.get() {
        let _ = n.inval_entry(INodeNo(1), OsStr::new(dst_name));
    }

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
    {
        let mut tbl = shared.table.write().unwrap();
        if tbl.by_name.get(name) != Some(&ws.slot) {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("no workspace `{name}`")));
        }
        // Retire the directory as one operation. If it fails, the original
        // workspace is still registered and protected from garbage collection.
        if has_directory {
            fs::rename(&ws.dir, &retired)?;
        }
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
    if abandon_changes && !shared.daemon_readonly {
        let _ = shared.meta.close_workspace_changes(name, ChangeStatus::Abandoned);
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
    let sync = |mode, redo| setbase::sync_base(shared, &ws, to_commit, new_root, mode, redo, checkout.clone());

    let mut merge_conflicts: Vec<ConflictEntry> = Vec::new();
    let rep = if mode_str == "merge" {
        match sync(SyncMode::Keep, false)? {
            SyncOutcome::Done(r) => r,
            SyncOutcome::Conflicts(paths) => {
                let _tx = shared.store.begin_write_tx();
                let mut ops = Vec::with_capacity(paths.len());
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
                    ops.push(op);
                    if let Some(c) = ce {
                        merge_conflicts.push(c);
                    }
                }
                shared.store.sync_slab()?;
                setbase::apply_overlay_ops(shared, &ws, &ops)?;
                if !merge_conflicts.is_empty() {
                    let mut cmap = ws.conflicts.write().unwrap();
                    for c in &merge_conflicts {
                        cmap.insert(c.path.clone(), c.clone());
                    }
                    drop(cmap);
                    ws.save_conflicts()?;
                }
                match sync(SyncMode::Keep, true)? {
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
        match sync(mode, false)? {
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
    let mut reset_tracked = BTreeSet::new();
    if mode == "hard" {
        for (path, entry) in ws.staged.read().unwrap().iter() {
            if !matches!(entry, StagedEntry::Delete) && shared.store.lookup_path(&old_root, path.as_bytes())?.is_none()
            {
                reset_tracked.insert(path.clone());
            }
        }
    } else {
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
                let target_e = shared.store.lookup_path(&target_tree, path.as_bytes())?;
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
        target_ref.as_deref().map(|branch| setbase::Publication {
            branch,
            expected: old_head,
            kind: &kind,
            details: json!({ "from": old_head, "to": target_oid }),
        }),
        Some((
            sync,
            setbase::IndexPlan {
                commit: None,
                index: new_staged,
                reset_tracked,
                preserve,
            },
        )),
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
            ws.stage_paths_in_tx_opt(&ctx, false, true, &[], false)?;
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
                Some(&ep),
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

    let existing_cid = if new_change {
        None
    } else {
        ws.change_id.read().unwrap().clone().filter(|cid| {
            shared
                .meta
                .get_change(cid)
                .is_some_and(|c| c.status == ChangeStatus::Open)
        })
    };
    let change_id = existing_cid.unwrap_or_else(|| {
        crate::oid::make_id("chg", &[name.as_bytes(), tree_oid.as_bytes(), &ts.to_le_bytes()])
    });

    let msg_with_trailer = if raw_msg.contains("Giv-Change-Id:") {
        if raw_msg.ends_with('\n') {
            raw_msg
        } else {
            format!("{raw_msg}\n")
        }
    } else {
        format!("{}\n\nGiv-Change-Id: {change_id}\n", raw_msg.trim_end())
    };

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

    let parent_change_req = opt_str(req, "parent_change").map(str::to_string);
    if let Some(ref pc) = parent_change_req {
        if shared.meta.get_change(pc).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("parent change `{pc}` not found"),
            ));
        }
    }
    let mut change = shared.meta.get_change(&change_id).unwrap_or(Change {
        id: change_id.clone(),
        status: ChangeStatus::Open,
        workspace: Some(name.to_string()),
        parent_change_id: parent_change_req.clone(),
        landed_oid: None,
        landed_rev: None,
        revisions: Vec::new(),
    });
    if let Some(pc) = parent_change_req {
        if pc != change.id && !shared.meta.has_change_ancestor(&pc, &change.id) {
            change.parent_change_id = Some(pc);
        }
    }
    let rev_base_commit = if amend {
        head_commit.parents.first().copied().unwrap_or(base_commit)
    } else {
        base_commit
    };
    let rev_no = change.revisions.len() as u32 + 1;
    change.revisions.push(ChangeRevision {
        rev: rev_no,
        base_commit: rev_base_commit,
        commit_oid,
        tree_oid,
        snapshot_id: snap_id.clone(),
        changed_paths: changed_paths.clone(),
        message: commit_obj.message.clone(),
        author,
        created_at: ts,
    });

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
        install: Some(setbase::IndexPlan {
            commit: Some(setbase::CommitRecord {
                change_id: change_id.clone(),
                revision: rev_no,
                incoming,
            }),
            index,
            reset_tracked: BTreeSet::new(),
            // Resolve later deletions and restores against the live view
            // under the installation gate.
            preserve: changed_paths.clone(),
        }),
    };
    setbase::publish_intent(
        shared,
        &ws,
        intent,
        Some(Box::new(|| {
            ws.check_writeback(true)?;
            shared.meta.commit_snapshot_and_change(
                pending_snap,
                change,
                target_ref.as_deref().map(|tr| (tr, base_commit)),
                amend,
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
        ws.persist_index(&next)?;
        *index = next;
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
        let result = ws.stage_paths_in_tx_full(&ctx, all, update_only, &paths, options, true)?;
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
    let ws = find_ws(shared, name)?;
    let _commit_guard = ws.commit_lock.lock().unwrap();
    ws.check_recovery()?;
    if ws.readonly {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
    }
    {
        let mut index = ws.staged.write().unwrap();
        let mut staged = index.clone();
        if all || paths.is_empty() {
            staged.clear();
        } else {
            staged.retain(|s, _| {
                !paths.iter().any(|p| {
                    let c = p.trim_matches('/');
                    c.is_empty() || c == "." || s == c || s.starts_with(&format!("{c}/"))
                })
            });
        }
        ws.persist_index(&staged)?;
        *index = staged;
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
        shared.store.list_files(&root, b"", &mut files)?;
    } else {
        for path in paths {
            let rel = path.trim_end_matches('/').as_bytes();
            if let Some(entry) = shared.store.lookup_path(&root, rel)? {
                if entry.kind.is_dir() {
                    shared.store.list_files(&entry.oid, rel, &mut files)?;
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
    let source_tree = match source {
        None | Some("HEAD" | "@") => None,
        Some(spec) => Some(shared.store.commit_tree(&resolve_rev_spec(shared, Some(name), spec)?)?),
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
    let mut ops = Vec::new();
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
            next.remove(path);
            if wanted != base {
                let entry = match wanted {
                    None => StagedEntry::Delete,
                    Some(&(kind, oid)) => StagedEntry::Set {
                        oid,
                        size: shared.store.blob(&oid)?.len() as u64,
                        executable: kind == EntryKind::Exec,
                        symlink: kind == EntryKind::Link,
                    },
                };
                next.insert(path.clone(), entry);
            }
        }
        if !worktree {
            continue;
        }
        if wanted == base && !hidden_parent {
            if view.has_upper(pb) || view.has_white(pb) {
                ops.push(OverlayOp::RevertToLower { path: pb.to_vec() });
            }
        } else if let Some(&(kind, oid)) = wanted {
            if oid == Oid::ZERO {
                return Err(bad(format!("no staged content for {path}")));
            }
            ops.push(OverlayOp::Write {
                path: pb.to_vec(),
                kind,
                data: shared.store.blob(&oid)?.to_vec(),
            });
        } else {
            ops.push(OverlayOp::Delete { path: pb.to_vec() });
        }
    }
    let resolve = staged && selected.iter().any(|p| conflicts.contains_key(p));
    drop(conflicts);
    drop(view);

    if !ops.is_empty() {
        take_auto_snapshot(shared, &ws, "auto:pre-restore", false)?;
    }
    if next != original {
        ws.persist_index(&next)?;
    }
    let result = setbase::apply_overlay_ops(shared, &ws, &ops).and_then(|_| {
        if resolve {
            ws.remove_conflicts(&selected)?;
        }
        Ok(())
    });
    if let Err(e) = result {
        if next != original {
            ws.persist_index(&original)?;
        }
        return Err(e);
    }
    if next != original {
        *ws.staged.write().unwrap() = next;
    }
    // The shim only needs success or failure, even for a repository-wide restore.
    if git {
        return Ok(json!({ "count": selected.len() }));
    }
    Ok(json!({ "restored": selected, "staged": ws.staged.read().unwrap().keys().cloned().collect::<Vec<_>>() }))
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
        if read_merge_head(&ws)?.is_none() && !ws.has_conflicts() {
            return Err(bad("There is no merge to abort (MERGE_HEAD missing)"));
        }
        let (head_oid, head_tree) = {
            let v = ws.view.read().unwrap();
            (v.base, v.root)
        };
        let _ = setbase::set_base(shared, &ws, head_oid, head_tree, SyncMode::Reset, false)?;
        ws.conflicts.write().unwrap().clear();
        ws.staged.write().unwrap().clear();
        ws.save_conflicts()?;
        ws.save_staged()?;
        clear_merge_head(&ws);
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
            target_ref.as_deref().map(|branch| setbase::Publication {
                branch,
                expected: head_oid,
                kind: "merge_ff",
                details: json!({ "from": head_oid, "to": theirs_oid }),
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
            let diffs = merge::diff_trees(&shared.store, Some(&head_tree), Some(&res.tree_oid))?;
            let mut ops = Vec::with_capacity(diffs.len());
            let mut staged = ws.staged.write().unwrap();
            for d in diffs {
                match d.new_oid {
                    Some(oid) => {
                        let kind = kind_from_mode(d.new_mode);
                        if kind == EntryKind::Module {
                            continue;
                        }
                        let data = shared.store.blob(&oid)?.to_vec();
                        staged.insert(
                            d.path.clone(),
                            StagedEntry::Set {
                                oid,
                                size: data.len() as u64,
                                executable: kind == EntryKind::Exec,
                                symlink: kind == EntryKind::Link,
                            },
                        );
                        ops.push(OverlayOp::Write {
                            path: d.path.into_bytes(),
                            kind,
                            data,
                        });
                    }
                    None => {
                        staged.insert(d.path.clone(), StagedEntry::Delete);
                        ops.push(OverlayOp::Delete {
                            path: d.path.into_bytes(),
                        });
                    }
                }
            }
            drop(staged);
            ws.save_staged()?;
            setbase::apply_overlay_ops(shared, &ws, &ops)?;
            write_merge_head(&ws, theirs_oid, rev)?;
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
            target_ref.as_deref().map(|branch| setbase::Publication {
                branch,
                expected: head_oid,
                kind: "merge",
                details: json!({ "ours": head_oid, "theirs": theirs_oid }),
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

    // Interactive conflict flow: write & stage all clean merged files + write `<<<<<<<` conflict markers into upper/.
    let conflict_set: BTreeSet<String> = res.conflicts.iter().map(|c| c.path.clone()).collect();
    let clean_diffs = merge::diff_trees(&shared.store, Some(&head_tree), Some(&res.tree_oid))?;
    let mut ops = Vec::new();
    {
        let mut staged = ws.staged.write().unwrap();
        for d in clean_diffs {
            if conflict_set.contains(&d.path) {
                continue;
            }
            match d.new_oid {
                Some(oid) => {
                    let kind = kind_from_mode(d.new_mode);
                    if kind == EntryKind::Module {
                        continue;
                    }
                    let data = shared.store.blob(&oid)?.to_vec();
                    staged.insert(
                        d.path.clone(),
                        StagedEntry::Set {
                            oid,
                            size: data.len() as u64,
                            executable: kind == EntryKind::Exec,
                            symlink: kind == EntryKind::Link,
                        },
                    );
                    ops.push(OverlayOp::Write {
                        path: d.path.into_bytes(),
                        kind,
                        data,
                    });
                }
                None => {
                    staged.insert(d.path.clone(), StagedEntry::Delete);
                    ops.push(OverlayOp::Delete {
                        path: d.path.into_bytes(),
                    });
                }
            }
        }
    }
    ws.save_staged()?;

    let mut conflict_entries = Vec::new();
    for c in &res.conflicts {
        let (op, entry) = materialize_merge_conflict(
            shared,
            c,
            base_tree.as_ref(),
            Some(&head_tree),
            Some(&theirs_tree),
            "HEAD",
            rev,
        )?;
        if let Some(op) = op {
            ops.push(op);
        }
        conflict_entries.push(entry);
    }
    shared.store.sync_slab()?;
    setbase::apply_overlay_ops(shared, &ws, &ops)?;
    {
        let mut cmap = ws.conflicts.write().unwrap();
        for ce in &conflict_entries {
            cmap.insert(ce.path.clone(), ce.clone());
        }
    }
    ws.save_conflicts()?;
    write_merge_head(&ws, theirs_oid, rev)?;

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
        if read_cherry_pick_head(&ws)?.is_none() && !ws.has_conflicts() {
            return Err(bad("no cherry-pick in progress"));
        }
        let (head_oid, head_tree) = {
            let v = ws.view.read().unwrap();
            (v.base, v.root)
        };
        let _ = setbase::set_base(shared, &ws, head_oid, head_tree, SyncMode::Reset, false)?;
        ws.conflicts.write().unwrap().clear();
        ws.staged.write().unwrap().clear();
        ws.save_conflicts()?;
        ws.save_staged()?;
        clear_cherry_pick_head(&ws);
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
        clear_cherry_pick_head(&ws);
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
            let diffs = merge::diff_trees(&shared.store, Some(&head_tree), Some(&res.tree_oid))?;
            let mut ops = Vec::with_capacity(diffs.len());
            {
                let mut staged = ws.staged.write().unwrap();
                for d in diffs {
                    match d.new_oid {
                        Some(oid) => {
                            let kind = kind_from_mode(d.new_mode);
                            if kind == EntryKind::Module {
                                continue;
                            }
                            let data = shared.store.blob(&oid)?.to_vec();
                            staged.insert(
                                d.path.clone(),
                                StagedEntry::Set {
                                    oid,
                                    size: data.len() as u64,
                                    executable: kind == EntryKind::Exec,
                                    symlink: kind == EntryKind::Link,
                                },
                            );
                            ops.push(OverlayOp::Write {
                                path: d.path.into_bytes(),
                                kind,
                                data,
                            });
                        }
                        None => {
                            staged.insert(d.path.clone(), StagedEntry::Delete);
                            ops.push(OverlayOp::Delete {
                                path: d.path.into_bytes(),
                            });
                        }
                    }
                }
            }
            ws.save_staged()?;
            setbase::apply_overlay_ops(shared, &ws, &ops)?;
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
            target_ref.as_deref().map(|branch| setbase::Publication {
                branch,
                expected: head_oid,
                kind: "cherry_pick",
                details: json!({ "picked": pick_oid }),
            }),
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

    // Conflict path: stage clean hunks + write conflict markers into upper/.
    let conflict_set: BTreeSet<String> = res.conflicts.iter().map(|c| c.path.clone()).collect();
    let clean_diffs = merge::diff_trees(&shared.store, Some(&head_tree), Some(&res.tree_oid))?;
    let mut ops = Vec::new();
    {
        let mut staged = ws.staged.write().unwrap();
        for d in clean_diffs {
            if conflict_set.contains(&d.path) {
                continue;
            }
            match d.new_oid {
                Some(oid) => {
                    let kind = kind_from_mode(d.new_mode);
                    if kind == EntryKind::Module {
                        continue;
                    }
                    let data = shared.store.blob(&oid)?.to_vec();
                    staged.insert(
                        d.path.clone(),
                        StagedEntry::Set {
                            oid,
                            size: data.len() as u64,
                            executable: kind == EntryKind::Exec,
                            symlink: kind == EntryKind::Link,
                        },
                    );
                    ops.push(OverlayOp::Write {
                        path: d.path.into_bytes(),
                        kind,
                        data,
                    });
                }
                None => {
                    staged.insert(d.path.clone(), StagedEntry::Delete);
                    ops.push(OverlayOp::Delete {
                        path: d.path.into_bytes(),
                    });
                }
            }
        }
    }
    ws.save_staged()?;

    let mut conflict_entries = Vec::new();
    let label = format!("{} ({})", pick_oid.short(8), pick_c.subject());
    for c in &res.conflicts {
        let (op, entry) = materialize_merge_conflict(
            shared,
            c,
            Some(&parent_tree),
            Some(&head_tree),
            Some(&pick_c.tree),
            "HEAD",
            &label,
        )?;
        if let Some(op) = op {
            ops.push(op);
        }
        conflict_entries.push(entry);
    }
    shared.store.sync_slab()?;
    setbase::apply_overlay_ops(shared, &ws, &ops)?;
    {
        let mut cmap = ws.conflicts.write().unwrap();
        for ce in &conflict_entries {
            cmap.insert(ce.path.clone(), ce.clone());
        }
    }
    ws.save_conflicts()?;
    write_cherry_pick_head(
        &ws,
        &CherryPickState {
            oid: pick_oid,
            label,
            author: pick_c.author.clone(),
            message: pick_c.message.clone(),
        },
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

    let targets: Vec<ConflictEntry> = {
        let cmap = ws.conflicts.read().unwrap();
        if all {
            cmap.values().cloned().collect()
        } else {
            let mut out = Vec::new();
            for p in &paths {
                let c = p.trim_matches('/');
                if let Some(ce) = cmap.get(c) {
                    out.push(ce.clone());
                } else {
                    for (k, ce) in cmap.iter() {
                        if k.starts_with(&format!("{c}/")) {
                            out.push(ce.clone());
                        }
                    }
                }
            }
            out
        }
    };

    if targets.is_empty() {
        return Ok(json!({ "resolved": [], "remaining": ws.list_conflicts() }));
    }

    let mut ops = Vec::new();
    let mut resolved = Vec::new();
    for ce in &targets {
        match side {
            Some("ours" | "theirs") => {
                let (oid, mode) = if side == Some("ours") {
                    (ce.ours, ce.modes[1])
                } else {
                    (ce.theirs, ce.modes[2])
                };
                let path = ce.path.as_bytes().to_vec();
                if let Some(oid) = oid {
                    let kind = kind_from_mode(mode);
                    if !matches!(kind, EntryKind::File | EntryKind::Exec | EntryKind::Link) {
                        return Err(bad(format!("cannot resolve non-file conflict at {}", ce.path)));
                    }
                    let data = shared.store.blob(&oid)?.to_vec();
                    ops.push(OverlayOp::Write { path, kind, data });
                } else {
                    ops.push(OverlayOp::Delete { path });
                }
            }
            None | Some("merged") => {
                if !force {
                    ws.check_conflict_markers(&ce.path)?;
                }
            }
            Some(other) => return Err(bad(format!("unknown resolve side `{other}` (expected ours, theirs, or merged)"))),
        }
        resolved.push(ce.path.clone());
    }

    if !ops.is_empty() {
        setbase::apply_overlay_ops(shared, &ws, &ops)?;
    }
    if ws.human || !ws.staged.read().unwrap().is_empty() {
        let _tx = shared.store.begin_write_tx();
        let ctx = shared.read_ctx();
        ws.stage_paths_in_tx_full(
            &ctx,
            false,
            false,
            &resolved,
            crate::workspace::StageOptions {
                resolve: true,
                ..Default::default()
            },
            true,
        )?;
    } else {
        ws.remove_conflicts(&resolved.iter().cloned().collect())?;
    }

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
    let paths = str_list(req, "paths").filter(|v| !v.is_empty());
    let keep_index = flag(req, "keep_index");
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
    let filter = crate::pathspec::Paths::query(selected, false)?;
    if ws
        .staged
        .read()
        .unwrap()
        .iter()
        .any(|(p, se)| filter.matches(p) && matches!(se, StagedEntry::Intent { .. }))
    {
        return Err(bad("cannot stash intent-to-add entries; stage or unstage them first"));
    }
    let tracked;
    let work_paths = if flag(req, "tracked_only") {
        tracked = ws
            .status(&ctx, false)?
            .into_iter()
            .filter(|e| e.kind != StatusKind::Untracked && filter.matches(&e.path))
            .map(|e| e.path)
            .collect::<Vec<_>>();
        Some(tracked.as_slice())
    } else {
        paths.as_deref()
    };
    let snap = ws.build_snapshot_filtered_in_tx(&ctx, Some(format!("stash: {message}")), true, work_paths, true)?;
    let index = ws.build_filtered_index(&ctx, Some(format!("stash index: {message}")), selected)?;
    if snap.changes.is_empty() && index.changes.is_empty() {
        return Ok(json!({
            "stashed": false,
            "message": "no local changes to save",
            "ms": ms(started),
        }));
    }

    shared.store.sync_slab()?;
    let snap = shared.meta.put_snapshot(snap)?;
    let index_snapshot_id = if index.changes.is_empty() {
        None
    } else {
        Some(shared.meta.put_snapshot(index)?.id)
    };
    let stash = shared.meta.push_stash(StashEntry {
        id: String::new(),
        workspace: name.to_string(),
        base_commit: snap.base_commit,
        base_tree: snap.base_tree,
        snapshot_id: snap.id.clone(),
        index_snapshot_id,
        message,
        created_at: now_unix(),
    })?;

    let mut staged = ws.staged.read().unwrap().clone();
    let mut changed_paths: BTreeSet<String> = snap
        .changes
        .iter()
        .map(|d| match d {
            SnapshotDelta::Set { path, .. } | SnapshotDelta::Delete { path } => path.clone(),
        })
        .collect();
    changed_paths.extend(staged.keys().filter(|p| filter.matches(p)).cloned());
    let mut ops = Vec::with_capacity(changed_paths.len());
    for p in &changed_paths {
        let path = p.as_bytes().to_vec();
        let op = match staged.get(p).filter(|_| keep_index) {
            Some(se @ StagedEntry::Set { oid, .. }) => OverlayOp::Write {
                path,
                kind: se.kind().unwrap(),
                data: shared.store.blob(oid)?.to_vec(),
            },
            Some(StagedEntry::Intent { .. }) => return Err(bad("cannot stash intent-to-add entries")),
            Some(StagedEntry::Delete) => OverlayOp::Delete { path },
            None => OverlayOp::RevertToLower { path },
        };
        ops.push(op);
        if !keep_index {
            staged.remove(p);
        }
    }
    setbase::apply_overlay_ops(shared, &ws, &ops)?;
    if !keep_index {
        ws.persist_index(&staged)?;
        *ws.staged.write().unwrap() = staged;
    }

    Ok(json!({
        "stashed": true,
        "stash": stash,
        "changed_files": changed_paths,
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

    let entry = shared
        .meta
        .resolve_stash(spec, Some(name))
        .or_else(|| shared.meta.resolve_stash(spec, None))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "stash not found"))?;
    let snap = shared
        .meta
        .get_snapshot(&entry.snapshot_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("stash snapshot `{}` missing", entry.snapshot_id)))?;
    let stash_tree = ensure_snapshot_tree(shared, &snap)?;
    let head_root = ws.view.read().unwrap().root;

    let _tx = shared.store.begin_write_tx();
    let mut restore = None;
    if let Some(id) = entry.index_snapshot_id.as_ref().filter(|_| flag(req, "restore_index")) {
        let index = shared
            .meta
            .get_snapshot(id)
            .ok_or_else(|| bad("missing stash index snapshot"))?;
        let mut staged = ws.staged.read().unwrap().clone();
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
            let lookup = |root: &Oid| {
                shared
                    .store
                    .lookup_path(root, path.as_bytes())
                    .map(|entry| entry.map(|e| (e.kind, e.oid)))
            };
            if staged.contains_key(&path) || lookup(&entry.base_tree)? != lookup(&head_root)? {
                return Err(bad(format!("cannot restore stash index over changes to {path}")));
            }
            staged.insert(path, value);
        }
        restore = Some(staged);
    }
    let diffs = merge::diff_trees(&shared.store, Some(&entry.base_tree), Some(&stash_tree))?;
    let mut ops = Vec::with_capacity(diffs.len());
    let mut conflict_entries = Vec::new();
    let mut touched_paths = Vec::with_capacity(diffs.len());
    let label = format!("stash {}", entry.id);

    for d in &diffs {
        let pb = d.path.as_bytes();
        touched_paths.push(d.path.clone());
        let base = read_tree_blob(shared, Some(&entry.base_tree), pb)?;
        let theirs = read_tree_blob(shared, Some(&stash_tree), pb)?;
        let ours = read_live_ws_bytes(shared, &ws, &head_root, pb)?.map(|(k, b)| (k, None, b));
        let (op, ce) = resolve_3way_path_to_overlay(shared, &d.path, base, ours, theirs, "HEAD", &label)?;
        ops.push(op);
        if let Some(c) = ce {
            conflict_entries.push(c);
        }
    }
    shared.store.sync_slab()?;
    setbase::apply_overlay_ops(shared, &ws, &ops)?;

    if !conflict_entries.is_empty() {
        let mut cmap = ws.conflicts.write().unwrap();
        for c in &conflict_entries {
            cmap.insert(c.path.clone(), c.clone());
        }
        drop(cmap);
        ws.save_conflicts()?;
    }

    if let Some(staged) = restore.filter(|_| conflict_entries.is_empty()) {
        ws.persist_index(&staged)?;
        *ws.staged.write().unwrap() = staged;
    }
    let popped = if pop && conflict_entries.is_empty() {
        shared.meta.drop_stash(&entry.id)?
    } else {
        false
    };

    Ok(json!({
        "applied": conflict_entries.is_empty(),
        "popped": popped,
        "stash": entry,
        "touched_files": touched_paths,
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
        .or_else(|| shared.meta.resolve_stash(spec, None))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "stash not found"))?;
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
    pin_ephemeral_root(shared, tree_oid, false);
    let ctx = shared.read_ctx();
    let count = crate::workspace::materialize_tree_with_ctx(&ctx, &tree_oid, &dest, threads)?;
    Ok(json!({ "dest": dest, "tree_oid": tree_oid, "files": count, "ms": ms(started) }))
}

fn advance_rebase(
    shared: &Shared,
    ws: &Workspace,
    mut state: RebaseState,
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

        // Conflict encountered: pause rebase, sync workspace to `current_base`, stage clean diffs,
        // write conflict markers into upper/, and persist `rebase_state.json`.
        shared.store.sync_slab()?;
        let _ = setbase::set_base(
            shared,
            ws,
            state.current_base,
            state.current_tree,
            SyncMode::Reset,
            true,
        )?;
        ws.staged.write().unwrap().clear();
        ws.conflicts.write().unwrap().clear();

        let conflict_set: BTreeSet<String> = res.conflicts.iter().map(|c| c.path.clone()).collect();
        let clean_diffs = merge::diff_trees(&shared.store, Some(&state.current_tree), Some(&res.tree_oid))?;
        let mut ops = Vec::new();
        {
            let mut staged = ws.staged.write().unwrap();
            for d in clean_diffs {
                if conflict_set.contains(&d.path) {
                    continue;
                }
                match d.new_oid {
                    Some(oid) => {
                        let kind = kind_from_mode(d.new_mode);
                        if kind == EntryKind::Module {
                            continue;
                        }
                        let data = shared.store.blob(&oid)?.to_vec();
                        staged.insert(
                            d.path.clone(),
                            StagedEntry::Set {
                                oid,
                                size: data.len() as u64,
                                executable: kind == EntryKind::Exec,
                                symlink: kind == EntryKind::Link,
                            },
                        );
                        ops.push(OverlayOp::Write {
                            path: d.path.into_bytes(),
                            kind,
                            data,
                        });
                    }
                    None => {
                        staged.insert(d.path.clone(), StagedEntry::Delete);
                        ops.push(OverlayOp::Delete {
                            path: d.path.into_bytes(),
                        });
                    }
                }
            }
        }

        let mut conflict_entries = Vec::new();
        let label = format!("{} ({})", pick_oid.short(8), pick_c.subject());
        for c in &res.conflicts {
            let (op, entry) = materialize_merge_conflict(
                shared,
                c,
                Some(&parent_tree),
                Some(&state.current_tree),
                Some(&pick_c.tree),
                "HEAD",
                &label,
            )?;
            if let Some(op) = op {
                ops.push(op);
            }
            conflict_entries.push(entry);
        }
        shared.store.sync_slab()?;
        setbase::apply_overlay_ops(shared, ws, &ops)?;
        {
            let mut cmap = ws.conflicts.write().unwrap();
            for ce in &conflict_entries {
                cmap.insert(ce.path.clone(), ce.clone());
            }
        }
        ws.save_staged()?;
        ws.save_conflicts()?;
        state.current_commit = Some(pick_oid);
        write_rebase_state(ws, &state)?;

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
    setbase::publish_base(
        shared,
        ws,
        state.current_base,
        state.current_tree,
        state.orig_ref.as_deref().map(|branch| setbase::Publication {
            branch,
            expected: state.orig_head,
            kind: "rebase",
            details: json!({
                "from": state.orig_head,
                "onto": state.onto,
                "to": state.current_base,
                "replayed": state.replayed.len(),
            }),
        }),
    )?;
    ws.staged.write().unwrap().clear();
    ws.conflicts.write().unwrap().clear();
    ws.save_staged()?;
    ws.save_conflicts()?;
    clear_rebase_state(ws);
    clear_merge_head(ws);

    if let Some(ref tr) = state.orig_ref {
        *ws.target_ref.write().unwrap() = Some(tr.clone());
        ws.save(&ws.view.read().unwrap())?;
    }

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

    match action {
        "abort" => {
            let state = read_rebase_state(&ws)?.ok_or_else(|| bad("no rebase in progress"))?;
            let orig_tree = shared.store.commit_tree(&state.orig_head)?;
            let _ = setbase::set_base(shared, &ws, state.orig_head, orig_tree, SyncMode::Reset, true)?;
            ws.staged.write().unwrap().clear();
            ws.conflicts.write().unwrap().clear();
            ws.save_staged()?;
            ws.save_conflicts()?;
            clear_rebase_state(&ws);
            if let Some(ref tr) = state.orig_ref {
                *ws.target_ref.write().unwrap() = Some(tr.clone());
                ws.save(&ws.view.read().unwrap())?;
            }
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
            let _ = setbase::set_base(
                shared,
                &ws,
                state.current_base,
                state.current_tree,
                SyncMode::Reset,
                true,
            )?;
            ws.staged.write().unwrap().clear();
            ws.conflicts.write().unwrap().clear();
            ws.save_staged()?;
            ws.save_conflicts()?;
            advance_rebase(shared, &ws, state, author_opt, started)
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
                    ws.staged.write().unwrap().clear();
                    ws.save_staged()?;
                    let _ = setbase::set_base(
                        shared,
                        &ws,
                        state.current_base,
                        state.current_tree,
                        SyncMode::Keep,
                        true,
                    )?;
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
            advance_rebase(shared, &ws, state, author_opt, started)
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
                    target_ref.as_deref().map(|branch| setbase::Publication {
                        branch,
                        expected: head_oid,
                        kind: "rebase_ff",
                        details: json!({ "from": head_oid, "to": onto_oid }),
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
            advance_rebase(shared, &ws, state, author_opt, started)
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
            let diffs = merge::diff_trees(&shared.store, Some(&head_tree), Some(&res.tree_oid))?;
            let mut ops = Vec::with_capacity(diffs.len());
            {
                let mut staged = ws.staged.write().unwrap();
                for d in diffs {
                    match d.new_oid {
                        Some(oid) => {
                            let kind = kind_from_mode(d.new_mode);
                            if kind == EntryKind::Module {
                                continue;
                            }
                            let data = shared.store.blob(&oid)?.to_vec();
                            staged.insert(
                                d.path.clone(),
                                StagedEntry::Set {
                                    oid,
                                    size: data.len() as u64,
                                    executable: kind == EntryKind::Exec,
                                    symlink: kind == EntryKind::Link,
                                },
                            );
                            ops.push(OverlayOp::Write {
                                path: d.path.into_bytes(),
                                kind,
                                data,
                            });
                        }
                        None => {
                            staged.insert(d.path.clone(), StagedEntry::Delete);
                            ops.push(OverlayOp::Delete {
                                path: d.path.into_bytes(),
                            });
                        }
                    }
                }
            }
            ws.save_staged()?;
            setbase::apply_overlay_ops(shared, &ws, &ops)?;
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
            target_ref.as_deref().map(|branch| setbase::Publication {
                branch,
                expected: head_oid,
                kind: "revert",
                details: json!({ "reverted": rev_oid }),
            }),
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

    // Conflict path: stage clean changes + write conflict markers.
    let conflict_set: BTreeSet<String> = res.conflicts.iter().map(|c| c.path.clone()).collect();
    let clean_diffs = merge::diff_trees(&shared.store, Some(&head_tree), Some(&res.tree_oid))?;
    let mut ops = Vec::new();
    {
        let mut staged = ws.staged.write().unwrap();
        for d in clean_diffs {
            if conflict_set.contains(&d.path) {
                continue;
            }
            match d.new_oid {
                Some(oid) => {
                    let kind = kind_from_mode(d.new_mode);
                    if kind == EntryKind::Module {
                        continue;
                    }
                    let data = shared.store.blob(&oid)?.to_vec();
                    staged.insert(
                        d.path.clone(),
                        StagedEntry::Set {
                            oid,
                            size: data.len() as u64,
                            executable: kind == EntryKind::Exec,
                            symlink: kind == EntryKind::Link,
                        },
                    );
                    ops.push(OverlayOp::Write {
                        path: d.path.into_bytes(),
                        kind,
                        data,
                    });
                }
                None => {
                    staged.insert(d.path.clone(), StagedEntry::Delete);
                    ops.push(OverlayOp::Delete {
                        path: d.path.into_bytes(),
                    });
                }
            }
        }
    }
    ws.save_staged()?;

    let mut conflict_entries = Vec::new();
    let label = format!("parent of {} ({})", rev_oid.short(8), rev_c.subject());
    for c in &res.conflicts {
        let (op, entry) = materialize_merge_conflict(
            shared,
            c,
            Some(&rev_c.tree),
            Some(&head_tree),
            Some(&parent_tree),
            "HEAD",
            &label,
        )?;
        if let Some(op) = op {
            ops.push(op);
        }
        conflict_entries.push(entry);
    }
    shared.store.sync_slab()?;
    setbase::apply_overlay_ops(shared, &ws, &ops)?;
    {
        let mut cmap = ws.conflicts.write().unwrap();
        for ce in &conflict_entries {
            cmap.insert(ce.path.clone(), ce.clone());
        }
    }
    ws.save_conflicts()?;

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
            excludes: str_list(req, "excludes").unwrap_or_default(),
            prefix: opt_str(req, "prefix").unwrap_or("").to_owned(),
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
        if let Ok(root_tree) = shared.store.tree(&view.root) {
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
            if let Some(entry) = shared.store.lookup_path(&snap_tree, pb)? {
                if entry.kind == EntryKind::Dir {
                    let mut listed = Vec::new();
                    shared.store.list_files(&entry.oid, pb, &mut listed)?;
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
                if !is_dir {
                    upper_set.insert(up_path.clone());
                    if matches_filter(&up_path) {
                        cur_files.insert(up_path);
                    }
                }
            }
            for p in &paths {
                let pb = p.as_bytes();
                if let Some(entry) = shared.store.lookup_path(&cur_root, pb)? {
                    if entry.kind == EntryKind::Dir {
                        let mut listed = Vec::new();
                        shared.store.list_files(&entry.oid, pb, &mut listed)?;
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

        let mut ops = Vec::new();
        let mut restored_paths = Vec::new();
        let mut deleted_paths = Vec::new();

        for (path, entry) in &snap_files {
            if entry.kind == EntryKind::Module {
                continue;
            }
            let lower_hit = shared.store.lookup_path(&cur_root, path)?;
            let matches_lower = lower_hit
                .as_ref()
                .is_some_and(|le| le.kind == entry.kind && le.oid == entry.oid);
            let under_whited_dir = whited_ancestors.contains(path);

            if matches_lower && !under_whited_dir {
                if !upper_set.contains(path) && !white_set.contains(path) {
                    // Already identical to snapshot via clean lower tree.
                    continue;
                }
                ops.push(OverlayOp::RevertToLower { path: path.clone() });
                restored_paths.push(String::from_utf8_lossy(path).into_owned());
            } else {
                let bytes = shared.store.blob(&entry.oid)?;
                ops.push(OverlayOp::Write {
                    path: path.clone(),
                    kind: entry.kind,
                    data: (*bytes).clone(),
                });
                restored_paths.push(String::from_utf8_lossy(path).into_owned());
            }
        }

        for path in &cur_files {
            if !snap_files.contains_key(path) {
                ops.push(OverlayOp::Delete { path: path.clone() });
                deleted_paths.push(String::from_utf8_lossy(path).into_owned());
            }
        }

        let replayed = setbase::apply_overlay_ops(shared, &ws, &ops)?;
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

    let target_base_tree = shared.store.commit_tree(&target_snap.base_commit)?;
    setbase::set_base(
        shared,
        &ws,
        target_snap.base_commit,
        target_base_tree,
        SyncMode::Reset,
        false,
    )?;

    // Replay the snapshot's O(changed) delta back onto `upper/` and `white.log`.
    let mut ops = Vec::with_capacity(target_snap.changes.len());
    for ch in &target_snap.changes {
        match ch {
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
                let bytes = shared.store.blob(oid)?;
                ops.push(setbase::OverlayOp::Write {
                    path: path.as_bytes().to_vec(),
                    kind,
                    data: (*bytes).clone(),
                });
            }
            SnapshotDelta::Delete { path } => {
                ops.push(setbase::OverlayOp::Delete {
                    path: path.as_bytes().to_vec(),
                });
            }
        }
    }
    let replayed = setbase::apply_overlay_ops(shared, &ws, &ops)?;

    ws.staged.write().unwrap().clear();
    ws.conflicts.write().unwrap().clear();
    ws.save_staged()?;
    ws.save_conflicts()?;
    clear_merge_head(&ws);
    clear_cherry_pick_head(&ws);
    clear_rebase_state(&ws);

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
