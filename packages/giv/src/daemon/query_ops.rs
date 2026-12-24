//! Read-only query, diff, log, blame, describe, observation, and stat RPC handlers.

use super::{
    bad, ensure_snapshot_tree, find_ws, flag, hex_encode, opt_str, proc_rss_kb, read_upper_diff_bytes, req_str,
    resolve_rev_spec, upper_diff_kind,
};
use crate::fs::Shared;
use crate::ignore::IgnoreRules;
use crate::merge;
use crate::meta::{now_unix, Observation};
use crate::oid::{ObjKind, Oid};
use crate::store::{EntryKind, ObjectStore};
use crate::workspace::StatusKind;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::sync::atomic::Ordering;

const MAX_WORKER_OBS_META_BYTES: usize = 64 << 10;

fn resolve_snapshot_tree_for_obs(shared: &Shared, sid: &str) -> io::Result<Oid> {
    let mut snap_opt = shared.meta.get_snapshot(sid);
    if snap_opt.is_none() && shared.daemon_readonly {
        let _ = shared.meta.refresh();
        let _ = shared.store.refresh();
        snap_opt = shared.meta.get_snapshot(sid);
    }
    let snap = snap_opt
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
    if shared.daemon_readonly {
        snap.tree_oid.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("snapshot `{sid}` has no materialized tree_oid"),
            )
        })
    } else {
        ensure_snapshot_tree(shared, &snap)
    }
}

pub(crate) fn op_obs_record(shared: &Shared, req: &Value, is_worker: bool) -> io::Result<Value> {
    let target = req_str(req, "target")?.to_string();
    let status = req_str(req, "status")?.to_string();
    let duration_ms = req.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
    let snapshot_id = opt_str(req, "snapshot").map(str::to_string);
    let change_id = opt_str(req, "change").map(str::to_string);
    let meta_val = req.get("meta").cloned().unwrap_or(Value::Null);
    if is_worker {
        let serialized_len = serde_json::to_vec(&meta_val).map_or(usize::MAX, |v| v.len());
        if serialized_len > MAX_WORKER_OBS_META_BYTES {
            return Err(bad(format!(
                "observation meta exceeds worker limit ({MAX_WORKER_OBS_META_BYTES} bytes)"
            )));
        }
    }
    let tree_oid = if let Some(t) = opt_str(req, "tree") {
        Oid::from_hex(t)?
    } else if let Some(sid) = &snapshot_id {
        resolve_snapshot_tree_for_obs(shared, sid)?
    } else if let Some(rev) = opt_str(req, "rev") {
        let oid = resolve_rev_spec(shared, opt_str(req, "workspace"), rev)?;
        shared.store.commit_tree(&oid)?
    } else {
        return Err(bad("tree, snapshot, or rev is required"));
    };
    let raw_inputs: Vec<String> = req
        .get("inputs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let (input_digest, input_paths) = if !raw_inputs.is_empty() {
        let (d, norm) = crate::meta::compute_inputs_digest(&shared.store, &tree_oid, &raw_inputs)?;
        (Some(d), norm)
    } else {
        (None, Vec::new())
    };
    let ts = now_unix();
    let ts_ms = crate::meta::now_unix_ms();
    let obs = Observation {
        id: crate::meta::make_obs_id(&tree_oid, &target),
        tree_oid,
        input_digest,
        input_paths,
        snapshot_id,
        change_id,
        target,
        status,
        duration_ms,
        recorded_at: ts,
        recorded_at_ms: ts_ms,
        meta: meta_val,
    };
    let saved = shared.meta.record_observation(obs)?;
    Ok(json!({ "observation": saved }))
}

pub(crate) fn op_obs_query(shared: &Shared, req: &Value) -> io::Result<Value> {
    let tree_oid = if let Some(t) = opt_str(req, "tree") {
        Oid::from_hex(t)?
    } else if let Some(sid) = opt_str(req, "snapshot") {
        resolve_snapshot_tree_for_obs(shared, sid)?
    } else {
        let rev = req_str(req, "rev")?;
        let oid = resolve_rev_spec(shared, opt_str(req, "workspace"), rev)?;
        shared.store.commit_tree(&oid)?
    };
    let target = opt_str(req, "target");
    let raw_inputs: Vec<String> = req
        .get("inputs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if !raw_inputs.is_empty() {
        let (input_digest, norm) = crate::meta::compute_inputs_digest(&shared.store, &tree_oid, &raw_inputs)?;
        let list = shared.meta.query_observations_by_inputs(&input_digest, target);
        return Ok(json!({
            "tree_oid": tree_oid,
            "input_digest": input_digest,
            "input_paths": norm,
            "observations": list,
        }));
    }
    let list = shared.meta.query_observations(&tree_oid, target);
    Ok(json!({ "tree_oid": tree_oid, "observations": list }))
}

pub(crate) fn op_resolve_rev(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = req_str(req, "rev")?;
    let oid = resolve_rev_spec(shared, ws_name, rev)?;
    let target_ref = if (rev == "HEAD" || rev == "@") && ws_name.is_some() {
        find_ws(shared, ws_name.unwrap())
            .ok()
            .and_then(|w| w.target_ref.read().unwrap().clone())
    } else {
        None
    };
    Ok(json!({ "oid": oid, "target_ref": target_ref }))
}

pub(crate) fn op_ls_files(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = req_str(req, "workspace")?;
    let ws = find_ws(shared, ws_name)?;
    let others = flag(req, "others");
    let exclude_std = flag(req, "exclude_standard");
    let ignored_only = flag(req, "ignored");
    let modified = flag(req, "modified");
    let deleted = flag(req, "deleted");
    let cached = flag(req, "cached") || (!others && !modified && !deleted);
    let include_head = flag(req, "include_head");
    let prefixes: Vec<String> = req
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    let filters = crate::pathspec::Paths::query(&prefixes, flag(req, "git_paths"))?;
    let matches_prefix = |p: &str| filters.matches(p);
    let stage = flag(req, "stage");
    let mut stages = BTreeMap::new();
    let unmerged = flag(req, "unmerged");
    let mut conflicts = BTreeMap::<String, Vec<String>>::new();
    if unmerged || stage {
        for c in ws.list_conflicts().into_iter().filter(|c| matches_prefix(&c.path)) {
            for (i, oid) in [c.base, c.ours, c.theirs].into_iter().enumerate() {
                if let Some(oid) = oid {
                    let mode = c.modes[i].ok_or_else(|| bad("unavailable file mode in saved conflict"))?;
                    conflicts
                        .entry(c.path.clone())
                        .or_default()
                        .push(format!("{mode:06o} {oid} {}", i + 1));
                }
            }
        }
    }
    let mut out_set: BTreeSet<String> = BTreeSet::new();
    if cached && !unmerged {
        let (root, sparse) = {
            let v = ws.view.read().unwrap();
            (v.root, v.sparse.clone())
        };
        let ig = if ignored_only {
            let v = ws.view.read().unwrap();
            Some(crate::ignore::IgnoreRules::load_view(&shared.store, &v, Some(&ws.upper_dir))?)
        } else {
            None
        };
        let mut raw_files = Vec::new();
        if !shared
            .store
            .list_files_for_literal_prefixes(&root, &prefixes, &mut raw_files)?
        {
            shared.store.list_files_shallow(&root, b"", &mut raw_files)?;
        }
        for (p, entry) in raw_files {
            if sparse.as_ref().is_some_and(|sp| !sp.allows_path(&p, false)) {
                continue;
            }
            let s = String::from_utf8_lossy(&p).into_owned();
            if let Some(ref rules) = ig {
                if !rules.is_ignored(&s, false) {
                    continue;
                }
            }
            if matches_prefix(&s) {
                if stage {
                    stages.insert(s.clone(), format!("{:06o} {} 0", entry.kind.git_mode(), entry.oid));
                }
                out_set.insert(s);
            }
        }
        let staged = ws.staged.read().unwrap();
        for (p, se) in staged.iter() {
            match se {
                crate::workspace::StagedEntry::Delete => {
                    if !include_head {
                        out_set.remove(p);
                        stages.remove(p);
                    }
                }
                crate::workspace::StagedEntry::Intent { .. } => {
                    if !ignored_only && matches_prefix(p) {
                        if stage {
                            let empty = Oid::hash_git_object(ObjKind::Blob, b"");
                            stages.insert(p.clone(), format!("{:06o} {empty} 0", se.kind().unwrap().git_mode()));
                        }
                        out_set.insert(p.clone());
                    }
                }
                crate::workspace::StagedEntry::Set { oid, .. } => {
                    if let Some(ref rules) = ig {
                        if !rules.is_ignored(p, false) {
                            continue;
                        }
                    }
                    if matches_prefix(p) {
                        if stage {
                            stages.insert(p.clone(), format!("{:06o} {oid} 0", se.kind().unwrap().git_mode()));
                        }
                        out_set.insert(p.clone());
                    }
                }
            }
        }
    }
    if !unmerged && (others || modified || deleted) {
        let ctx = shared.read_ctx();
        let entries = ws.status(&ctx, !exclude_std || ignored_only)?;
        for e in entries {
            let is_other = e.kind == StatusKind::Untracked
                || (e.index_status == Some('D') && e.worktree_status == Some('?'));
            let want = if ignored_only {
                others && is_other && e.ignored
            } else {
                (others && is_other && (!exclude_std || !e.ignored))
                    || (modified && (e.kind == StatusKind::Modified || e.kind == StatusKind::Deleted))
                    || (deleted && e.kind == StatusKind::Deleted)
            };
            if want && matches_prefix(&e.path) {
                out_set.insert(e.path);
            }
        }
    }
    if unmerged || !conflicts.is_empty() {
        // -s interleaves ordinary stage-zero rows with the conflict stages
        // for each unmerged name. -u lists just the latter.
        for (path, row) in stages {
            conflicts.entry(path).or_insert_with(|| vec![row]);
        }
        let mut files = Vec::new();
        let mut rows = Vec::new();
        for (path, entries) in conflicts {
            for row in entries {
                files.push(path.clone());
                rows.push(row);
            }
        }
        return Ok(json!({"files":files, "conflict_stages":rows}));
    }
    let files: Vec<String> = out_set.into_iter().collect();
    Ok(json!({ "files": files, "stages": stages, "include_head": include_head }))
}

/// Resolves a diff endpoint spec to a tree OID and whether it came from a workspace snapshot:
/// - `snap_<id>` -> snapshot's materialized tree
/// - `snap~<N>` / `@snap~<N>` (and `@~<N>` when `allow_at_snap` is true, i.e. `giv diff`) -> workspace auto-snapshot ring
/// - any Git commit/ref/SHA/tree spec -> tree OID (supports direct `ObjKind::Tree` OIDs too)
fn resolve_tree_spec(
    shared: &Shared,
    ws_name: Option<&str>,
    spec: &str,
    allow_at_snap: bool,
) -> io::Result<(Oid, bool)> {
    let trimmed = spec.trim();
    let ring_step_str = trimmed
        .strip_prefix("snap~")
        .or_else(|| trimmed.strip_prefix("@snap~"))
        .or_else(|| if allow_at_snap { trimmed.strip_prefix("@~") } else { None });
    if let Some(n_str) = ring_step_str {
        let steps: usize = n_str
            .parse()
            .map_err(|_| bad(format!("invalid snapshot spec `{trimmed}` (expected @~N, snap~N, or snap_...)")))?;
        let wn = ws_name.ok_or_else(|| bad(format!("workspace is required to resolve `{trimmed}`")))?;
        let ws = find_ws(shared, wn)?;
        let ring = super::ws_ops::workspace_snapshot_ids(shared, &ws);
        if steps == 0 || steps > ring.len() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("cannot resolve `{trimmed}`: workspace `{wn}` has {} snapshot(s)", ring.len()),
            ));
        }
        let sid = &ring[ring.len() - steps];
        return Ok((resolve_snapshot_tree_for_obs(shared, sid)?, true));
    }

    if trimmed.starts_with("snap_") || shared.meta.get_snapshot(trimmed).is_some() {
        return Ok((resolve_snapshot_tree_for_obs(shared, trimmed)?, true));
    }

    let oid = resolve_rev_spec(shared, ws_name, trimmed)?;
    let (kind, _) = shared.store.object_header(&oid)?;
    if kind == ObjKind::Tree {
        Ok((oid, false))
    } else {
        Ok((shared.store.commit_tree(&oid)?, false))
    }
}

fn diff_mode_needs_content(mode: &str, renames: bool) -> bool {
    renames
        || !matches!(
            mode,
            "raw" | "raw_z" | "name_only" | "name_status" | "summary"
        )
}

pub(crate) fn op_diff(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev_a = opt_str(req, "rev_a");
    let rev_b = opt_str(req, "rev_b");
    let mode = opt_str(req, "mode").unwrap_or("patch");
    let staged_only = flag(req, "staged");
    let allow_at_snap = flag(req, "allow_at_snap");
    let paths_filter: Vec<String> = req
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let needs_content = diff_mode_needs_content(mode, flag(req, "renames"));

    let filters = crate::pathspec::Paths::query(&paths_filter, flag(req, "git_paths"))?;
    let matches_path = |p: &str| filters.matches(p);
    let filter = opt_str(req, "diff_filter").unwrap_or("");
    if filter.chars().any(|c| !"ACDMRTUXBacdmrtuxb".contains(c)) {
        return Err(bad("invalid --diff-filter"));
    }
    let context = req["context"].as_u64().unwrap_or(3).min(1_000_000) as usize;
    // Case 1: tree-to-tree diff (`rev_a` vs `rev_b`, supporting commits, refs, snapshots, `@~N`, and raw trees).
    if let (Some(a), Some(b)) = (rev_a, rev_b) {
        let tree_a = if flag(req, "empty_base") {
            None
        } else {
            Some(resolve_tree_spec(shared, ws_name, a, allow_at_snap)?.0)
        };
        let (tree_b, _) = resolve_tree_spec(shared, ws_name, b, allow_at_snap)?;
        let entries: Vec<_> = merge::diff_trees(&shared.store, tree_a.as_ref(), Some(&tree_b))?
            .into_iter()
            .filter(|e| matches_path(&e.path))
            .collect();
        return git_diff_response(
            &shared.store,
            entries,
            None,
            mode,
            filter,
            flag(req, "renames"),
            context,
        );
    }

    // Case 2: working tree vs index / `rev_a`, or staged index vs `rev_a` (default HEAD).
    let wn = ws_name.ok_or_else(|| bad("workspace is required for working-tree diff"))?;
    let resolved_a = match rev_a {
        Some(a) => Some(resolve_tree_spec(shared, Some(wn), a, allow_at_snap)?),
        None => None,
    };
    let ws = find_ws(shared, wn)?;
    let _gate = ws.gate.read().unwrap();
    let staged_map = ws.staged.read().unwrap().clone();
    let ws_root = ws.view.read().unwrap().root;
    let load_live = |path: &[u8], with_bytes: bool| -> io::Result<Option<(EntryKind, Option<Vec<u8>>)>> {
        let (real, _hold) = ws.upper_path(path)?;
        if with_bytes {
            if let Some((bytes, kind)) = read_upper_diff_bytes(&real)? {
                return Ok(Some((kind, Some(bytes))));
            }
            let Some(entry) = shared
                .store
                .lookup_path_shallow(&ws_root, path)?
            else {
                return Ok(None);
            };
            let bytes = shared.store.blob(&entry.oid)?.to_vec();
            return Ok(Some((entry.kind, Some(bytes))));
        }
        if let Some(kind) = upper_diff_kind(&real)? {
            return Ok(Some((kind, None)));
        }
        let Some(entry) = shared
            .store
            .lookup_path_shallow(&ws_root, path)?
        else {
            return Ok(None);
        };
        Ok(Some((entry.kind, None)))
    };

    let (base_tree, rev_a_is_snap) = match resolved_a {
        Some((t, is_snap)) => (t, is_snap),
        None => (ws_root, false),
    };

    let conflicts = ws.list_conflicts();
    let conflict_paths: HashMap<_, _> = conflicts.iter().map(|c| (c.path.as_str(), c)).collect();
    if staged_only && base_tree == ws_root && staged_map.is_empty() && conflicts.is_empty() {
        return Ok(json!({ "changed": false, "entries": [], "text": "" }));
    }

    let mut entries_map: BTreeMap<String, (String, Option<Oid>, Option<u32>, Option<u32>, Option<Vec<u8>>)> =
        BTreeMap::new();

    if base_tree != ws_root {
        for d in merge::diff_trees(&shared.store, Some(&base_tree), Some(&ws_root))? {
            let new_bytes = if needs_content {
                d.new_oid
                    .map(|oid| shared.store.blob(&oid).map(|b| b.to_vec()))
                    .transpose()?
            } else {
                None
            };
            entries_map.insert(d.path, (d.status, d.old_oid, d.old_mode, d.new_mode, new_bytes));
        }
    }

    if staged_only {
        // Diff `base_tree` (rev_a or HEAD) against content-addressed staged index snapshots.
        for (path, se) in &staged_map {
            let base_e = shared
                .store
                .lookup_path_shallow(&base_tree, path.as_bytes())?
                .filter(|e| !e.kind.is_dir());
            match se {
                crate::workspace::StagedEntry::Intent { .. } | crate::workspace::StagedEntry::Delete => {
                    if let Some(be) = base_e {
                        entries_map.insert(
                            path.clone(),
                            ("D".into(), Some(be.oid), Some(be.kind.git_mode()), None, None),
                        );
                    } else {
                        entries_map.remove(path);
                    }
                }
                crate::workspace::StagedEntry::Set { oid, .. } => {
                    let kind = se.kind().unwrap_or(EntryKind::File);
                    if base_e
                        .as_ref()
                        .is_some_and(|entry| entry.kind == kind && entry.oid == *oid)
                    {
                        entries_map.remove(path);
                        continue;
                    }
                    let bytes = needs_content.then(|| shared.store.blob(oid).map(|b| b.to_vec())).transpose()?;
                    let status = if base_e.is_some() { "M" } else { "A" };
                    entries_map.insert(
                        path.clone(),
                        (
                            status.into(),
                            base_e.as_ref().map(|e| e.oid),
                            base_e.as_ref().map(|e| e.kind.git_mode()),
                            Some(kind.git_mode()),
                            bytes,
                        ),
                    );
                }
            }
        }
    } else if rev_a.is_none() {
        // Unstaged `git diff` (no rev_a): compare index (`staged_map` overriding HEAD) vs live worktree.
        let ctx = shared.read_ctx();
        for st in ws.status_locked(&ctx, false)? {
            if st.kind == StatusKind::SubmoduleModified {
                continue;
            }
            let Some(wt_ch) = st.worktree_status else {
                // Worktree matches index cleanly -> not part of unstaged diff!
                continue;
            };
            if wt_ch == '?' {
                continue;
            }
            let pb = st.path.as_bytes();
            let conflict = conflict_paths.get(st.path.as_str());
            let (idx_oid, idx_mode) = if let Some(c) = conflict {
                (c.ours, c.ours.map(|_| c.modes[1].unwrap_or(0o100644)))
            } else {
                match staged_map.get(&st.path) {
                    Some(crate::workspace::StagedEntry::Delete) => continue,
                    Some(crate::workspace::StagedEntry::Intent { .. }) => (None, None),
                    Some(se @ crate::workspace::StagedEntry::Set { oid, .. }) => {
                        (Some(*oid), Some(se.kind().unwrap_or(EntryKind::File).git_mode()))
                    }
                    None => match shared.store.lookup_path_shallow(&ws_root, pb)? {
                        Some(be) => (Some(be.oid), Some(be.kind.git_mode())),
                        None => continue,
                    },
                }
            };
            if wt_ch == 'D' {
                entries_map.insert(st.path, ("D".into(), idx_oid, idx_mode, None, None));
                continue;
            }
            let Some((kind, bytes)) = load_live(pb, needs_content)? else {
                continue;
            };
            entries_map.insert(
                st.path,
                (
                    if idx_oid.is_none() && conflict.is_none() {
                        "A"
                    } else {
                        "M"
                    }
                    .into(),
                    idx_oid,
                    idx_mode,
                    Some(kind.git_mode()),
                    bytes,
                ),
            );
        }
    } else {
        // Explicit `git diff <rev_a>` / `giv diff <snap>`: compare `<rev_a>` directly vs live worktree.
        let ctx = shared.read_ctx();
        for st in ws.status_locked(&ctx, false)? {
            if st.kind == StatusKind::SubmoduleModified {
                continue;
            }
            let is_untracked = st.index_status == Some('?') && st.worktree_status == Some('?');
            let pb = st.path.as_bytes();
            let base_e = shared
                .store
                .lookup_path_shallow(&base_tree, pb)?
                .filter(|e| !e.kind.is_dir());
            if is_untracked && !rev_a_is_snap && base_e.is_none() {
                continue;
            }
            let wt_deleted = st.worktree_status == Some('D')
                || (st.worktree_status.is_none() && st.index_status == Some('D'));
            if wt_deleted {
                if let Some(be) = base_e {
                    entries_map.insert(
                        st.path,
                        ("D".into(), Some(be.oid), Some(be.kind.git_mode()), None, None),
                    );
                } else {
                    entries_map.remove(&st.path);
                }
                continue;
            }
            let (kind, bytes) = if needs_content {
                let Some((kind, bytes)) = load_live(pb, true)? else {
                    continue;
                };
                (kind, bytes)
            } else {
                let Some((kind, _)) = load_live(pb, false)? else {
                    continue;
                };
                if let Some(base) = &base_e {
                    if base.kind == kind {
                        let (real, _hold) = ws.upper_path(pb)?;
                        let same = match fs::symlink_metadata(&real) {
                            Ok(meta) => {
                                let size = if base.size == u64::MAX {
                                    shared.store.object_size(&base.oid)?
                                } else {
                                    base.size
                                };
                                crate::workspace::same_blob_content(
                                    &shared.store,
                                    &real,
                                    &meta,
                                    base.kind,
                                    &base.oid,
                                    size,
                                )?
                            }
                            Err(e) if e.kind() == io::ErrorKind::NotFound => shared
                                .store
                                .lookup_path_shallow(&ws_root, pb)?
                                .is_some_and(|live| live.kind == base.kind && live.oid == base.oid),
                            Err(e) => return Err(e),
                        };
                        if same {
                            // The base-tree diff above provisionally records paths outside the
                            // workspace base as deletions; drop that placeholder when the live
                            // worktree matches the requested revision.
                            entries_map.remove(&st.path);
                            continue;
                        }
                    }
                }
                (kind, None)
            };
            let status = if base_e.is_some() { "M" } else { "A" };
            entries_map.insert(
                st.path,
                (
                    status.into(),
                    base_e.as_ref().map(|e| e.oid),
                    base_e.as_ref().map(|e| e.kind.git_mode()),
                    Some(kind.git_mode()),
                    bytes,
                ),
            );
        }
    }

    let mut diff_entries = Vec::new();
    let mut override_new: HashMap<String, Option<Vec<u8>>> = HashMap::new();
    for (path, (status, old_oid, old_mode, new_mode, new_bytes)) in entries_map {
        if !matches_path(&path) {
            continue;
        }
        let mode_changed = old_mode.is_some() && new_mode.is_some() && old_mode != new_mode;
        if !mode_changed {
            if let (Some(oo), Some(nb)) = (old_oid, &new_bytes) {
                if shared.store.blob(&oo).ok().is_some_and(|ob| &*ob == nb) {
                    continue;
                }
            }
        }
        let new_oid = if staged_only && new_mode.is_some() {
            match staged_map.get(&path) {
                Some(crate::workspace::StagedEntry::Set { oid, .. }) => Some(*oid),
                _ => shared
                    .store
                    .lookup_path_shallow(&ws_root, path.as_bytes())?
                    .map(|entry| entry.oid),
            }
        } else {
            None
        };
        diff_entries.push(merge::TreeDiffEntry {
            path: path.clone(),
            status,
            old_oid,
            new_oid,
            old_mode,
            new_mode,
        });
        override_new.insert(path, new_bytes);
    }

    // Conflicts live outside the stage-zero map. They are index changes even
    // without an explicit U filter, and must replace any ordinary path delta.
    if staged_only || rev_a.is_none() {
        for conflict in conflicts.into_iter().filter(|c| matches_path(&c.path)) {
            if staged_only {
                diff_entries.retain(|e| e.path != conflict.path);
            }
            diff_entries.push(merge::TreeDiffEntry {
                path: conflict.path,
                status: "U".into(),
                old_mode: None,
                new_mode: None,
                old_oid: None,
                new_oid: None,
            });
        }
    }
    diff_entries.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| (a.status != "U").cmp(&(b.status != "U")))
    });
    git_diff_response(
        &shared.store,
        diff_entries,
        Some(&override_new),
        mode,
        filter,
        flag(req, "renames"),
        context,
    )
}

fn format_diff_summary_line(n: usize, tot_ins: usize, tot_del: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let files_word = if n == 1 { "file" } else { "files" };
    let mut out = format!(" {n} {files_word} changed");
    if tot_ins > 0 {
        let w = if tot_ins == 1 { "insertion" } else { "insertions" };
        out.push_str(&format!(", {tot_ins} {w}(+)"));
    }
    if tot_del > 0 {
        let w = if tot_del == 1 { "deletion" } else { "deletions" };
        out.push_str(&format!(", {tot_del} {w}(-)"));
    }
    out.push('\n');
    out
}

fn format_diff_shortstat(rows: &[(String, usize, usize)]) -> String {
    let tot_ins: usize = rows.iter().map(|(_, i, _)| *i).sum();
    let tot_del: usize = rows.iter().map(|(_, _, d)| *d).sum();
    format_diff_summary_line(rows.len(), tot_ins, tot_del)
}

fn format_diff_stat(
    rows: &[(String, usize, usize)],
    binaries: &HashMap<String, (usize, usize)>,
    unmerged: &HashSet<usize>,
) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let max_path = rows.iter().map(|(p, _, _)| p.len()).max().unwrap_or(0).min(56);
    let max_chg = rows.iter().map(|(_, i, d)| i + d).max().unwrap_or(0);
    let count_w = max_chg.to_string().len().max(if binaries.is_empty() { 1 } else { 3 });
    let max_graph = 80usize.saturating_sub(max_path + count_w + 6).clamp(10, 48);

    let mut out = String::new();
    let mut tot_ins = 0usize;
    let mut tot_del = 0usize;
    for (row, (path, ins, del)) in rows.iter().enumerate() {
        if unmerged.contains(&row) {
            out.push_str(&format!(" {path:<max_path$} | Unmerged\n"));
            continue;
        }
        if let Some((before, after)) = binaries.get(path) {
            out.push_str(&format!(" {path:<max_path$} | Bin {before} -> {after} bytes\n"));
            continue;
        }
        let chg = ins + del;
        tot_ins += ins;
        tot_del += del;
        let (plus_n, minus_n) = if max_chg <= max_graph {
            (*ins, *del)
        } else {
            let scaled = |n: usize| -> usize {
                if n == 0 {
                    0
                } else {
                    ((n * max_graph + max_chg / 2) / max_chg).max(1)
                }
            };
            let mut p = scaled(*ins);
            let mut m = scaled(*del);
            if p + m > max_graph {
                if p >= m && p > 1 {
                    p = max_graph.saturating_sub(m).max(1);
                } else if m > 1 {
                    m = max_graph.saturating_sub(p).max(1);
                }
            }
            (p, m)
        };
        let bar = format!("{}{}", "+".repeat(plus_n), "-".repeat(minus_n));
        if bar.is_empty() {
            out.push_str(&format!(" {path:<max_path$} | {chg:>count_w$}\n"));
        } else {
            out.push_str(&format!(" {path:<max_path$} | {chg:>count_w$} {bar}\n"));
        }
    }
    if rows.len() == unmerged.len() {
        out.push_str(" 0 files changed\n");
    } else {
        out.push_str(&format_diff_summary_line(rows.len() - unmerged.len(), tot_ins, tot_del));
    }
    out
}

pub(crate) fn format_diff_response(
    store: &ObjectStore,
    entries: &[merge::TreeDiffEntry],
    override_new: Option<&HashMap<String, Option<Vec<u8>>>>,
    mode: &str,
) -> io::Result<Value> {
    render_diff(store, entries, override_new, mode, 3, &HashMap::new())
}

fn status_matches(filter: &str, status: &str) -> bool {
    let kind = status.as_bytes()[0] as char;
    (!filter.chars().any(|c| c.is_ascii_uppercase()) || filter.contains(kind))
        && !filter.contains(kind.to_ascii_lowercase())
}

fn pair_renames(
    store: &ObjectStore,
    entries: &mut Vec<merge::TreeDiffEntry>,
) -> io::Result<HashMap<String, merge::DetectedRename>> {
    let mut moves = HashMap::new();
    let mut removed = HashSet::new();
    for r in merge::detect_renames(store, entries, 50)? {
        removed.insert(r.old_path.clone());
        moves.insert(r.new_path.clone(), r);
    }
    entries.retain(|e| !removed.contains(&e.path));
    for e in entries {
        if let Some(r) = moves.get(&e.path) {
            e.status = format!("R{:03}", r.score);
            e.old_mode = Some(r.old_mode);
            e.old_oid = Some(r.old_oid);
        }
    }
    Ok(moves)
}

fn git_diff_response(
    store: &ObjectStore,
    mut entries: Vec<merge::TreeDiffEntry>,
    overrides: Option<&HashMap<String, Option<Vec<u8>>>>,
    mode: &str,
    filter: &str,
    renames: bool,
    context: usize,
) -> io::Result<Value> {
    for entry in &mut entries {
        if entry.status == "M"
            && matches!((entry.old_mode, entry.new_mode), (Some(a), Some(b)) if a & 0o170000 != b & 0o170000)
        {
            entry.status = "T".into();
        }
    }
    let moves = if renames && mode != "check" {
        pair_renames(store, &mut entries)?
    } else {
        HashMap::new()
    };
    if !filter.is_empty() {
        entries.retain(|e| status_matches(filter, &e.status));
    }
    render_diff(store, &entries, overrides, mode, context, &moves)
}

fn render_diff(
    store: &ObjectStore,
    entries: &[merge::TreeDiffEntry],
    override_new: Option<&HashMap<String, Option<Vec<u8>>>>,
    mode: &str,
    context: usize,
    moves: &HashMap<String, merge::DetectedRename>,
) -> io::Result<Value> {
    let mut text = String::new();
    let mut items = Vec::with_capacity(entries.len());
    let mut stat_rows: Vec<(String, usize, usize)> = Vec::new();
    let mut binaries = HashMap::new();
    let mut unmerged = HashSet::new();

    for e in entries {
        let rename = moves.get(&e.path);
        items.push(json!({ "status": e.status, "path": e.path,"old_path":rename.map(|r|&r.old_path) }));
        if e.status == "U" {
            match mode {
                "summary" | "check" => continue,
                "stat" | "shortstat" => {
                    unmerged.insert(stat_rows.len());
                    stat_rows.push((e.path.clone(), 0, 0));
                    continue;
                }
                "numstat" => {
                    text.push_str(&format!("0\t0\t{}\n", e.path));
                    continue;
                }
                "raw" | "raw_z" | "name_only" | "name_status" => {}
                _ => {
                    text.push_str(&format!("* Unmerged path {}\n", e.path));
                    continue;
                }
            }
        }
        match mode {
            "raw" | "raw_z" => {
                let (sep, end) = if mode == "raw_z" { ('\0', '\0') } else { ('\t', '\n') };
                text.push_str(&format!(
                    ":{:06o} {:06o} {} {} {}{sep}",
                    e.old_mode.unwrap_or(0),
                    e.new_mode.unwrap_or(0),
                    e.old_oid.unwrap_or_default(),
                    e.new_oid.unwrap_or_default(),
                    e.status
                ));
                if let Some(r) = rename {
                    text.push_str(&r.old_path);
                    text.push(sep);
                }
                text.push_str(&e.path);
                text.push(end);
            }
            "name_only" => {
                text.push_str(&e.path);
                text.push('\n');
            }
            "name_status" => {
                if let Some(r) = rename {
                    text.push_str(&format!("{}\t{}\t{}\n", e.status, r.old_path, e.path));
                } else {
                    text.push_str(&format!("{}\t{}\n", e.status, e.path));
                }
            }
            "summary" => {
                if let Some(r) = rename {
                    text.push_str(&format!(" rename {} => {} ({}%)\n", r.old_path, e.path, r.score));
                } else {
                    match (e.old_mode, e.new_mode) {
                        (None, Some(m)) => text.push_str(&format!(" create mode {m:06o} {}\n", e.path)),
                        (Some(m), None) => text.push_str(&format!(" delete mode {m:06o} {}\n", e.path)),
                        (Some(a), Some(b)) if a != b => {
                            text.push_str(&format!(" mode change {a:06o} => {b:06o} {}\n", e.path))
                        }
                        _ => (),
                    }
                }
            }
            "stat" | "shortstat" | "numstat" => {
                let old_b = match e.old_oid {
                    Some(o) => Some(store.blob(&o)?.to_vec()),
                    None => None,
                };
                let new_b = if let Some(ov) = override_new {
                    ov.get(&e.path).cloned().flatten()
                } else {
                    match e.new_oid {
                        Some(o) => Some(store.blob(&o)?.to_vec()),
                        None => None,
                    }
                };
                let is_bin = old_b.as_deref().is_some_and(merge::is_binary)
                    || new_b.as_deref().is_some_and(merge::is_binary);
                let (ins, del) = merge::line_stats(old_b.as_deref(), new_b.as_deref());
                if mode == "numstat" {
                    if is_bin {
                        text.push_str(&format!("-\t-\t{}\n", e.path));
                    } else {
                        text.push_str(&format!("{ins}\t{del}\t{}\n", e.path));
                    }
                } else {
                    let name = rename.map_or_else(|| e.path.clone(), |r| format!("{} => {}", r.old_path, r.new_path));
                    if is_bin {
                        binaries.insert(
                            name.clone(),
                            (old_b.as_ref().map_or(0, Vec::len), new_b.as_ref().map_or(0, Vec::len)),
                        );
                        stat_rows.push((name, 0, 0));
                    } else {
                        stat_rows.push((name, ins, del));
                    }
                }
            }
            _ => {
                let old_b = match e.old_oid {
                    Some(o) => Some(store.blob(&o)?.to_vec()),
                    None => None,
                };
                let new_b = if let Some(ov) = override_new {
                    ov.get(&e.path).cloned().flatten()
                } else {
                    match e.new_oid {
                        Some(o) => Some(store.blob(&o)?.to_vec()),
                        None => None,
                    }
                };
                if mode == "check" {
                    merge::check_added_lines(
                        &mut text,
                        &e.path,
                        old_b.as_deref().unwrap_or_default(),
                        new_b.as_deref().unwrap_or_default(),
                    );
                    continue;
                }
                text.push_str(&merge::git_patch(
                    &e.path,
                    old_b.as_deref(),
                    new_b.as_deref(),
                    e.old_mode,
                    e.new_mode,
                    context,
                    rename,
                    mode == "patch_full",
                ));
            }
        }
    }
    if mode == "stat" {
        text = format_diff_stat(&stat_rows, &binaries, &unmerged);
    } else if mode == "shortstat" {
        stat_rows = stat_rows
            .into_iter()
            .enumerate()
            .filter_map(|(i, row)| (!unmerged.contains(&i)).then_some(row))
            .collect();
        text = format_diff_shortstat(&stat_rows);
        if stat_rows.is_empty() && !unmerged.is_empty() {
            text = " 0 files changed\n".into();
        }
    }

    Ok(json!({
        "changed": !entries.is_empty(),
        "entries": items,
        "text": text,
    }))
}

fn commit_committer_unix(committer: &str) -> i64 {
    let mut parts = committer.rsplit(' ');
    let _tz = parts.next();
    parts.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0)
}

fn compile_log_regex(pat: &str, ignore_case: bool) -> io::Result<regex::Regex> {
    regex::RegexBuilder::new(pat)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| bad(format!("invalid regex `{pat}`: {e}")))
}

fn revision_tips(shared: &Shared, req: &Value, tip: Oid) -> io::Result<Vec<Oid>> {
    let mut tips = vec![tip];
    if let Some(extra) = req["extra_tips"].as_array() {
        for spec in extra {
            let rev = spec.as_str().ok_or_else(|| bad("invalid tip"))?;
            tips.push(resolve_rev_spec(shared, opt_str(req, "workspace"), rev)?);
        }
    }
    Ok(tips)
}

pub(crate) fn op_log(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = opt_str(req, "rev").unwrap_or("HEAD");
    let stop = opt_str(req, "stop");
    let symmetric_other = opt_str(req, "symmetric_other");
    let reverse = flag(req, "reverse");
    let no_merges = flag(req, "no_merges");
    let merges_only = flag(req, "merges");
    let first_parent = flag(req, "first_parent");
    let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
    let skip = req.get("skip").and_then(Value::as_u64).unwrap_or(0) as usize;
    let diff_filter = opt_str(req, "diff_filter");
    let include_files = flag(req, "include_files");
    let follow = flag(req, "follow");
    let ignore_case = flag(req, "ignore_case");
    let all_match = flag(req, "all_match");
    let since_ts = req.get("since_ts").and_then(Value::as_i64);
    let until_ts = req.get("until_ts").and_then(Value::as_i64);
    let grep_pats: Vec<regex::Regex> = req
        .get("grep")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|p| compile_log_regex(p, ignore_case))
                .collect::<io::Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    let author_re = match opt_str(req, "author") {
        Some(p) if !p.is_empty() => Some(compile_log_regex(p, ignore_case)?),
        _ => None,
    };
    let path_filters: Vec<String> = req
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    let matches_meta = |c: &crate::store::CommitObj| -> bool {
        if no_merges && c.parents.len() > 1 {
            return false;
        }
        if merges_only && c.parents.len() < 2 {
            return false;
        }
        if !grep_pats.is_empty() {
            let ok = if all_match {
                grep_pats.iter().all(|re| re.is_match(&c.message))
            } else {
                grep_pats.iter().any(|re| re.is_match(&c.message))
            };
            if !ok {
                return false;
            }
        }
        if let Some(ref are) = author_re {
            if !are.is_match(&c.author) {
                return false;
            }
        }
        if since_ts.is_some() || until_ts.is_some() {
            let ts = commit_committer_unix(&c.committer);
            if let Some(s) = since_ts {
                if ts < s {
                    return false;
                }
            }
            if let Some(u) = until_ts {
                if ts > u {
                    return false;
                }
            }
        }
        true
    };
    let has_meta_filter = !grep_pats.is_empty()
        || author_re.is_some()
        || since_ts.is_some()
        || until_ts.is_some()
        || no_merges
        || merges_only;

    let tip = resolve_rev_spec(shared, ws_name, rev)?;
    let stop_oid = match stop {
        Some(s) => Some(resolve_rev_spec(shared, ws_name, s)?),
        None => None,
    };

    let tips = revision_tips(shared, req, tip)?;
    if limit == 0 {
        return Ok(json!({ "commits": [] }));
    }
    let git = flag(req, "git_paths");
    let filters = crate::pathspec::Paths::query(&path_filters, git)?;
    let indexable = path_filters
        .iter()
        .all(|p| !p.is_empty() && !p.contains([':', '*', '?', '[']));
    // Fast path via persistent path-inverted history index when filtering by paths (with optional --follow).
    if indexable
        && (!git || follow)
        && tips.len() == 1
        && !path_filters.is_empty()
        && diff_filter.is_none()
        && symmetric_other.is_none()
        && !first_parent
    {
        let fetch_cap = if has_meta_filter {
            (limit.saturating_add(skip)).saturating_mul(20).max(5000)
        } else {
            limit.saturating_add(skip)
        };
        let max_walk = fetch_cap.saturating_mul(50).max(20_000);
        let hits = shared.path_index.query_commits_for_paths(
            &shared.store,
            &tip,
            stop_oid.as_ref(),
            &path_filters,
            follow,
            fetch_cap,
            max_walk,
        )?;
        let mut commits = Vec::with_capacity(limit.min(hits.len()));
        let mut skipped = 0usize;
        for (oid, matched_path) in hits {
            let c = shared.store.read_commit(&oid)?;
            if !matches_meta(&c) {
                continue;
            }
            if skipped < skip {
                skipped += 1;
                continue;
            }
            let files = if include_files {
                let parent_tree = match c.parents.first() {
                    Some(p) => Some(shared.store.commit_tree(p)?),
                    None => None,
                };
                let diff = merge::diff_trees(&shared.store, parent_tree.as_ref(), Some(&c.tree))?;
                diff.into_iter()
                    .filter(|d| {
                        let clean = matched_path.trim_end_matches('/');
                        clean.is_empty()
                            || d.path == clean
                            || d.path.starts_with(&format!("{clean}/"))
                            || path_filters.iter().any(|pf| {
                                let p = pf.trim_end_matches('/');
                                d.path == p || d.path.starts_with(&format!("{p}/"))
                            })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            commits.push(json!({
                "oid": oid,
                "tree": c.tree,
                "parents": c.parents,
                "author": c.author,
                "committer": c.committer,
                "subject": c.subject(),
                "message": c.message,
                "files": files,
            }));
            if commits.len() >= limit {
                break;
            }
        }
        if reverse {
            commits.reverse();
        }
        return Ok(json!({ "commits": commits, "indexed": true }));
    }

    let walk_cap = if diff_filter.is_some() {
        usize::MAX
    } else {
        limit.saturating_add(skip)
    };
    let oids = if let Some(other_spec) = symmetric_other {
        // Symmetric difference `A...B`: commits reachable from either `A` or `B` but not both.
        let other_oid = resolve_rev_spec(shared, ws_name, other_spec)?;
        let walk_a = merge::rev_walk(&shared.store, &tip, None, usize::MAX)?;
        let walk_b = merge::rev_walk(&shared.store, &other_oid, None, usize::MAX)?;
        let set_a: HashSet<Oid> = walk_a.iter().copied().collect();
        let set_b: HashSet<Oid> = walk_b.iter().copied().collect();
        let mut sym: Vec<(i64, Oid)> = Vec::new();
        let mut seen: HashSet<Oid> = HashSet::new();
        for o in walk_a.into_iter().chain(walk_b.into_iter()) {
            let in_a = set_a.contains(&o);
            let in_b = set_b.contains(&o);
            if (in_a ^ in_b) && seen.insert(o) {
                let ts = shared
                    .store
                    .read_commit(&o)
                    .map(|c| commit_committer_unix(&c.committer))
                    .unwrap_or(0);
                sym.push((ts, o));
            }
        }
        sym.sort_by(|a, b| b.0.cmp(&a.0));
        sym.into_iter().map(|(_, o)| o).collect()
    } else {
        merge::rev_walk_filtered(&shared.store, &tips, stop_oid.as_ref(), walk_cap, |oid, c| {
            let meta_matches = matches_meta(c);
            if first_parent {
                c.parents.truncate(1);
            }
            if !path_filters.is_empty() {
                // Git's default path history follows a TREESAME parent, even
                // when the matching parent is not the first one of a merge.
                if c.parents.len() <= 1
                    && indexable
                    && shared.path_index.commit_matches_paths(oid, &path_filters) == Some(false)
                {
                    return Ok(false);
                }
                for &parent in &c.parents {
                    let tree = shared.store.commit_tree(&parent)?;
                    let same = if indexable {
                        let mut equal = true;
                        for p in &path_filters {
                            let path = p.trim_end_matches('/').as_bytes();
                            let entry =
                                |root: &Oid| {
                                    shared
                                        .store
                                        .lookup_path_shallow(root, path)
                                        .map(|e| e.map(|e| (e.oid, e.kind)))
                                };
                            if entry(&tree)? != entry(&c.tree)? {
                                equal = false;
                                break;
                            }
                        }
                        equal
                    } else {
                        !merge::diff_trees(&shared.store, Some(&tree), Some(&c.tree))?
                            .iter()
                            .any(|d| filters.matches(&d.path))
                    };
                    if same {
                        c.parents = vec![parent];
                        return Ok(false);
                    }
                }
            }
            Ok(meta_matches)
        })?
    };
    let mut commits = Vec::new();
    let mut skipped = 0usize;
    for oid in oids {
        // Skip untouched commits via path index even when `diff_filter` is also active.
        if indexable
            && !path_filters.is_empty()
            && shared.path_index.commit_matches_paths(&oid, &path_filters) == Some(false)
        {
            continue;
        }
        let c = shared.store.read_commit(&oid)?;
        if !matches_meta(&c) {
            continue;
        }
        let need_diff = !path_filters.is_empty() || diff_filter.is_some() || include_files;
        let files = if need_diff {
            let parent_tree = match c.parents.first() {
                Some(p) => Some(shared.store.commit_tree(p)?),
                None => None,
            };
            let mut diff = merge::diff_trees(&shared.store, parent_tree.as_ref(), Some(&c.tree))?;
            diff.retain(|d| filters.matches(&d.path));
            if git && !first_parent && c.parents.len() > 1 {
                // A combined merge diff only lists paths changed from every parent.
                for parent in c.parents.iter().skip(1) {
                    let tree = shared.store.commit_tree(parent)?;
                    let changed: HashSet<_> = merge::diff_trees(&shared.store, Some(&tree), Some(&c.tree))?
                        .into_iter()
                        .map(|d| d.path)
                        .collect();
                    diff.retain(|d| changed.contains(&d.path));
                }
            }
            let moves = if flag(req, "renames") && (include_files || diff_filter.is_some()) {
                pair_renames(&shared.store, &mut diff)?
            } else {
                HashMap::new()
            };
            let matched: Vec<_> = diff
                .into_iter()
                .filter(|d| diff_filter.is_none_or(|f| status_matches(f, &d.status)))
                .map(|d| {
                    let mut file = json!(d);
                    if let Some(r) = moves.get(&d.path) {
                        file["old_path"] = json!(r.old_path);
                    }
                    file
                })
                .collect();
            if (!path_filters.is_empty() || diff_filter.is_some()) && matched.is_empty() {
                continue;
            }
            matched
        } else {
            Vec::new()
        };
        if skipped < skip {
            skipped += 1;
            continue;
        }
        commits.push(json!({
            "oid": oid,
            "tree": c.tree,
            "parents": c.parents,
            "author": c.author,
            "committer": c.committer,
            "subject": c.subject(),
            "message": c.message,
            "files": files,
        }));
        if commits.len() >= limit {
            break;
        }
    }
    if reverse {
        commits.reverse();
    }
    Ok(json!({ "commits": commits }))
}

pub(crate) fn op_blame(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let path = req_str(req, "path")?.trim_start_matches('/');
    let rev = opt_str(req, "rev").unwrap_or("HEAD");
    let start_line = req.get("start_line").and_then(Value::as_u64).map(|n| n as usize);
    let end_line = req.get("end_line").and_then(Value::as_u64).map(|n| n as usize);
    let max_commits = req.get("max_commits").and_then(Value::as_u64).unwrap_or(4096) as usize;
    let follow = req.get("follow").and_then(Value::as_bool).unwrap_or(true);
    let tip = resolve_rev_spec(shared, ws_name, rev)?;
    let lines = merge::blame_file_indexed(
        &shared.store,
        Some(&shared.path_index),
        &tip,
        path.as_bytes(),
        start_line,
        end_line,
        max_commits,
        follow,
    )?;
    Ok(json!({ "path": path, "rev": tip, "lines": lines }))
}

pub(crate) fn op_describe(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = opt_str(req, "rev").unwrap_or("HEAD");
    let abbrev = req.get("abbrev").and_then(Value::as_u64).unwrap_or(7) as usize;
    let long = flag(req, "long");
    let always = flag(req, "always");
    let tip = resolve_rev_spec(shared, ws_name, rev)?;

    let mut tag_map: HashMap<Oid, Vec<String>> = HashMap::new();
    for (name, oid) in shared.meta.list_refs() {
        if let Some(tag) = name.strip_prefix("refs/tags/") {
            tag_map.entry(oid).or_default().push(tag.to_string());
        }
    }
    for list in tag_map.values_mut() {
        list.sort();
    }

    match merge::describe_commit(&shared.store, &tag_map, &tip, abbrev, long)? {
        Some(desc) => Ok(json!({ "describe": desc, "oid": tip })),
        None if always => Ok(json!({ "describe": tip.short(abbrev.max(7).min(40)), "oid": tip })),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no names found, cannot describe {}", tip.short(12)),
        )),
    }
}

pub(crate) fn op_show_path(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = req_str(req, "rev")?;
    let path = req_str(req, "path")?.trim_start_matches('/');
    let oid = resolve_rev_spec(shared, ws_name, rev)?;
    let tree_oid = match shared.store.object_header(&oid)?.0 {
        crate::oid::ObjKind::Tree => oid,
        crate::oid::ObjKind::Commit => shared.store.commit_tree(&oid)?,
        _ => return Err(bad("revision is not a commit or tree")),
    };
    let entry = shared
        .store
        .lookup_path_shallow(&tree_oid, path.as_bytes())?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("path `{path}` not found in `{rev}`")))?;
    let bytes = shared.store.blob(&entry.oid)?;
    Ok(json!({
        "oid": entry.oid,
        "size": bytes.len(),
        "data_hex": hex_encode(&bytes),
    }))
}

// Index object names must never fall back to HEAD. A conflict has stages
// 1..3 but no stage zero; an intent-to-add names the empty blob.
fn index_object_oid(shared: &Shared, ws: &crate::workspace::Workspace, spec: &str) -> io::Result<Oid> {
    let tail = spec.strip_prefix(':').ok_or_else(|| bad("invalid index object"))?;
    let (stage, path) = match tail.split_once(':') {
        Some((s @ ("0" | "1" | "2" | "3"), path)) => (s.as_bytes()[0] - b'0', path),
        _ => (0, tail),
    };
    let missing = || io::Error::new(io::ErrorKind::NotFound, format!("index entry not found: {spec}"));
    if let Some(c) = ws.list_conflicts().into_iter().find(|c| c.path == path) {
        return match stage {
            1 => c.base,
            2 => c.ours,
            3 => c.theirs,
            _ => None,
        }
        .ok_or_else(missing);
    }
    if stage != 0 || path.is_empty() || path.ends_with('/') {
        return Err(missing());
    }
    let staged = ws.staged.read().unwrap();
    if let Some(entry) = staged.get(path) {
        return match entry {
            crate::workspace::StagedEntry::Set { oid, .. } => Ok(*oid),
            crate::workspace::StagedEntry::Intent { .. } => Ok(Oid::hash_git_object(ObjKind::Blob, b"")),
            crate::workspace::StagedEntry::Delete => Err(missing()),
        };
    }
    if path.match_indices('/').any(|(end, _)| {
        matches!(
            staged.get(&path[..end]),
            Some(crate::workspace::StagedEntry::Set { .. } | crate::workspace::StagedEntry::Intent { .. })
        )
    }) {
        return Err(missing());
    }
    let root = ws.view.read().unwrap().root;
    shared
        .store
        .lookup_path_shallow(&root, path.as_bytes())?
        .filter(|entry| !entry.kind.is_dir())
        .map(|entry| entry.oid)
        .ok_or_else(missing)
}

pub(crate) fn op_cat_file(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let spec = req_str(req, "spec")?;
    let include_data = flag(req, "data");
    let index_ws = if spec.starts_with(':') {
        Some(find_ws(
            shared,
            ws_name.ok_or_else(|| bad("index object requires a workspace"))?,
        )?)
    } else {
        None
    };
    // Hold the index stable through the read, and prevent GC from collecting
    // a staged blob. Follow the mutation lock order: workspace, then GC gate.
    let _commit_guard = index_ws.as_ref().map(|ws| ws.commit_lock.lock().unwrap());
    let _tx = index_ws.as_ref().map(|_| shared.store.begin_write_tx());
    let oid = if let Some(ws) = &index_ws {
        index_object_oid(shared, ws, spec)?
    } else if let Some((rev, path)) = spec.split_once(':') {
        let base = resolve_rev_spec(shared, ws_name, if rev.is_empty() { "HEAD" } else { rev })?;
        let tree = if shared.store.object_header(&base)?.0 == ObjKind::Tree {
            base
        } else {
            shared.store.commit_tree(&base)?
        };
        if path.is_empty() {
            tree
        } else {
            let entry = shared
                .store
                .lookup_path_shallow(&tree, path.trim_end_matches('/').as_bytes())?
                .filter(|entry| !path.ends_with('/') || entry.kind == EntryKind::Dir)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("path not found: {spec}")))?;
            entry.oid
        }
    } else {
        resolve_rev_spec(shared, ws_name, spec)?
    };
    if oid == Oid::hash_git_object(ObjKind::Blob, b"") {
        return Ok(json!({ "oid": oid, "kind": "blob", "size": 0,
                          "data_hex": include_data.then_some("") }));
    }
    let (kind, size) = shared.store.object_header(&oid)?;
    let data_hex = if include_data {
        let (_, raw) = shared.store.read_raw(&oid)?;
        Some(hex_encode(&raw))
    } else {
        None
    };
    Ok(json!({
        "oid": oid,
        "kind": kind.git_name(),
        "size": size,
        "data_hex": data_hex,
    }))
}

pub(crate) fn op_ls_tree(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = req_str(req, "rev")?;
    let recursive = flag(req, "recursive");
    let subpath = opt_str(req, "path").unwrap_or("").trim_matches('/');
    let oid = resolve_rev_spec(shared, ws_name, rev)?;
    let root = match shared.store.object_header(&oid)?.0 {
        crate::oid::ObjKind::Tree => oid,
        crate::oid::ObjKind::Commit => shared.store.commit_tree(&oid)?,
        _ => return Err(bad("not a tree-ish")),
    };
    let target_tree = if subpath.is_empty() {
        root
    } else {
        let e = shared
            .store
            .lookup_path_shallow(&root, subpath.as_bytes())?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("path `{subpath}` not found")))?;
        if e.kind != EntryKind::Dir {
            let kind_str = if e.kind == EntryKind::Module { "commit" } else { "blob" };
            return Ok(json!({
                "entries": [{
                    "mode": format!("{:06o}", e.kind.git_mode()),
                    "kind": kind_str,
                    "oid": e.oid,
                    "path": subpath,
                }]
            }));
        }
        e.oid
    };

    let mut out = Vec::new();
    if recursive {
        let mut files = Vec::new();
        shared
            .store
            .list_files_shallow(&target_tree, subpath.as_bytes(), &mut files)?;
        for (p, e) in files {
            let kind_str = match e.kind {
                EntryKind::Dir => "tree",
                EntryKind::Module => "commit",
                _ => "blob",
            };
            out.push(json!({
                "mode": format!("{:06o}", e.kind.git_mode()),
                "kind": kind_str,
                "oid": e.oid,
                "path": String::from_utf8_lossy(&p),
            }));
        }
    } else {
        let t = shared.store.tree_shallow(&target_tree)?;
        for e in &t.entries {
            let p = if subpath.is_empty() {
                String::from_utf8_lossy(&e.name).into_owned()
            } else {
                format!("{subpath}/{}", String::from_utf8_lossy(&e.name))
            };
            let kind_str = match e.kind {
                EntryKind::Dir => "tree",
                EntryKind::Module => "commit",
                _ => "blob",
            };
            out.push(json!({
                "mode": format!("{:06o}", e.kind.git_mode()),
                "kind": kind_str,
                "oid": e.oid,
                "path": p,
            }));
        }
    }
    Ok(json!({ "entries": out }))
}

pub(crate) fn op_merge_base(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let a = resolve_rev_spec(shared, ws_name, req_str(req, "a")?)?;
    let b = resolve_rev_spec(shared, ws_name, req_str(req, "b")?)?;
    if flag(req, "is_ancestor") {
        let anc = merge::is_ancestor(&shared.store, &a, &b)?;
        return Ok(json!({ "is_ancestor": anc }));
    }
    if flag(req, "all") {
        let mbs = merge::merge_bases(&shared.store, &a, &b)?;
        return Ok(json!({ "merge_base": mbs.first().copied(), "merge_bases": mbs }));
    }
    let mb = merge::merge_base(&shared.store, &a, &b)?;
    Ok(json!({ "merge_base": mb }))
}

pub(crate) fn op_rev_list(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = req_str(req, "rev")?;
    let stop = opt_str(req, "stop");
    let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(100_000) as usize;
    let tip = resolve_rev_spec(shared, ws_name, rev)?;
    let stop_oid = match stop {
        Some(s) => Some(resolve_rev_spec(shared, ws_name, s)?),
        None => None,
    };
    let merges = flag(req, "merges");
    let no_merges = flag(req, "no_merges");
    let tips = revision_tips(shared, req, tip)?;
    let mut list = merge::rev_walk_many(
        &shared.store,
        &tips,
        stop_oid.as_ref(),
        if merges || no_merges { usize::MAX } else { limit },
    )?;
    if merges || no_merges {
        let mut selected = Vec::new();
        for oid in list {
            let merge = shared.store.read_commit(&oid)?.parents.len() > 1;
            if (!merges || merge) && (!no_merges || !merge) {
                selected.push(oid);
            }
            if selected.len() >= limit {
                break;
            }
        }
        selected.truncate(limit);
        list = selected;
    }
    if flag(req, "count_only") {
        Ok(json!({ "count": list.len() }))
    } else {
        Ok(json!({ "count": list.len(), "commits": list }))
    }
}

fn ignore_index_contains(
    store: &ObjectStore,
    root: &Oid,
    staged: &BTreeMap<String, crate::workspace::StagedEntry>,
    path: &str,
) -> io::Result<bool> {
    use crate::workspace::StagedEntry;
    let clean = path.trim_end_matches('/');
    if clean == path
        && matches!(
            staged.get(clean),
            Some(StagedEntry::Set { .. } | StagedEntry::Intent { .. })
        )
    {
        return Ok(true);
    }
    let prefix = format!("{clean}/");
    let mut children = staged
        .range(prefix.clone()..)
        .take_while(|(name, _)| name.starts_with(&prefix))
        .peekable();
    let changed_children = children.peek().is_some();
    if children.any(|(_, entry)| !matches!(entry, StagedEntry::Delete)) {
        return Ok(true);
    }
    let Some(entry) = store.lookup_path_shallow(root, clean.as_bytes())? else {
        return Ok(false);
    };
    if entry.kind != EntryKind::Dir {
        return Ok(clean == path && !staged.contains_key(clean));
    }
    if !changed_children {
        return Ok(true);
    }
    // A directory whose last tracked leaf was removed is no longer in the index.
    let mut files = Vec::new();
    store.list_files_shallow(&entry.oid, clean.as_bytes(), &mut files)?;
    Ok(files
        .iter()
        .any(|(name, _)| !staged.contains_key(String::from_utf8_lossy(name).as_ref())))
}

pub(crate) fn op_check_ignore(shared: &Shared, req: &Value) -> io::Result<Value> {
    use crate::workspace::Found;
    let ws = find_ws(shared, req_str(req, "workspace")?)?;
    let _gate = ws.gate.read().unwrap();
    let view = ws.view.read().unwrap();
    let ig = IgnoreRules::load_view(&shared.store, &view, Some(&ws.upper_dir))?;
    let ctx = shared.read_ctx();
    let paths = req["paths"].as_array().ok_or_else(|| bad("paths array is required"))?;
    let no_index = flag(req, "no_index");
    let verbose = flag(req, "verbose");
    let conflicts = ws.conflicts.read().unwrap().keys().cloned().collect::<BTreeSet<_>>();
    let staged = ws.staged.read().unwrap();
    let mut matched = Vec::new();
    let mut index_paths = None;
    for (index, value) in paths.iter().enumerate() {
        let p = value.as_str().ok_or_else(|| bad("invalid check-ignore path"))?;
        let clean = p.trim_end_matches('/');
        if p.starts_with('/') || clean.split('/').any(|part| matches!(part, "." | "..")) {
            return Err(bad("expected a normalized workspace-relative path"));
        }
        for (slash, _) in clean.match_indices('/') {
            let parent = &clean[..slash];
            let link = match view.find_shallow(&ctx, parent.as_bytes())? {
                Some(Found::Lower(low)) => low.kind == EntryKind::Link,
                Some(Found::Upper { dir: false, .. }) => ws.upper_dir.join(parent).symlink_metadata()?.is_symlink(),
                _ => false,
            };
            if link {
                return Err(bad(format!("path '{p}' is beyond a symbolic link")));
            }
        }
        if !no_index {
            if flag(req, "git_paths") && p.contains(['*', '?', '[', '\\']) {
                // Git applies ordinary pathspecs to the index, then checks
                // ignore patterns against the original, unexpanded argument.
                if index_paths.is_none() {
                    let mut files = Vec::new();
                    shared.store.list_files_shallow(&view.root, b"", &mut files)?;
                    let mut names = conflicts.clone();
                    for (name, _) in files {
                        let name = String::from_utf8_lossy(&name);
                        if !staged.contains_key(name.as_ref()) {
                            names.insert(name.into_owned());
                        }
                    }
                    for (name, entry) in staged.iter() {
                        if !matches!(entry, crate::workspace::StagedEntry::Delete) {
                            names.insert(name.clone());
                        }
                    }
                    index_paths = Some(names);
                }
                let spec = [p.to_owned()];
                let filter = crate::pathspec::Paths::new(&spec)?;
                if index_paths.as_ref().unwrap().iter().any(|name| filter.matches(name)) {
                    continue;
                }
            } else if conflicts.contains(clean) || ignore_index_contains(&shared.store, &view.root, &staged, p)? {
                continue;
            }
        }
        let is_dir = p.ends_with('/') || view.find_shallow(&ctx, clean.as_bytes())?.is_some_and(|f| f.is_dir());
        if let Some(rule) = ig.matched_rule(clean, is_dir).filter(|r| verbose || !r.negated) {
            matched.push(json!({
                "index": index, "path": p, "pattern": rule.display_pattern(),
                "source": rule.source.as_ref(), "line": rule.line,
            }));
        }
    }
    Ok(json!({ "matched": matched }))
}

pub(crate) fn op_stat(shared: &Shared, is_worker: bool) -> io::Result<Value> {
    let store_stats = shared.store.stats();
    let (refs, changes, snapshots, ops) = shared.meta.counts();
    let ws_count = shared.table.read().unwrap().by_name.len();
    let rss_kb = proc_rss_kb();
    let mut out = json!({
        "repo": shared.repo_dir,
        "mount": shared.mount,
        "worker_control": shared.worker_control,
        "main_oid": shared.meta.main_oid(),
        "main_rev": shared.meta.main_rev(),
        "workspaces": ws_count,
        "submodules_loaded": shared.submodules.loaded_count(),
        "open_files": shared.files.len(),
        "paths_held": shared.paths.len(),
        "late_times": shared.late_times,
        "writeback": shared.writeback,
        "readonly": shared.daemon_readonly,
        "rss_kb": rss_kb,
        "meta": { "refs": refs, "changes": changes, "snapshots": snapshots, "ops": ops },
        "path_index": shared.path_index.stats(),
        "store": store_stats,
        "maintenance": {
            "config": shared.maintenance,
            "gc_runs": shared.gc_runs.load(Ordering::Relaxed),
            "last_gc_at": shared.last_gc_at.load(Ordering::Relaxed),
            "rss_trims": shared.rss_trims.load(Ordering::Relaxed),
        },
        "fuse_io": { "write": shared.write_times.snapshot(), "fsync": shared.fsync_times.snapshot() },
        "fuse_requests": {
            "lookup": shared.requests[0].load(Ordering::Relaxed),
            "attr": shared.requests[1].load(Ordering::Relaxed),
            "list": shared.requests[2].load(Ordering::Relaxed),
            "read": shared.requests[3].load(Ordering::Relaxed),
            "write": shared.requests[4].load(Ordering::Relaxed),
            "change": shared.requests[5].load(Ordering::Relaxed),
        }
    });
    // Keep health probes available without presenting the old generation as current.
    if let Err(error) = shared.meta.check_view() {
        out["main_oid"] = Value::Null;
        out["main_rev"] = Value::Null;
        out["meta"] = Value::Null;
        out["meta_error"] = json!(error.to_string());
    }
    if !is_worker {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("control".into(), json!(shared.control));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Tree, TreeEntry};

    #[test]
    fn literal_ls_files_paths_only_walk_selected_subtrees() {
        let tmp = std::env::temp_dir().join(format!("giv-ls-prefix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();
        let missing = Oid::from_bytes(&[0x71; 20]).unwrap();
        let make_tree = |name: &[u8]| {
            Tree::from_entries(vec![TreeEntry {
                name: name.to_vec().into_boxed_slice(),
                kind: EntryKind::File,
                oid: missing,
                size: 0,
            }])
            .encode_git()
        };
        let src = store
            .put_object(ObjKind::Tree, &make_tree(b"a.rs"))
            .unwrap();
        let other = store
            .put_object(ObjKind::Tree, &make_tree(b"b.rs"))
            .unwrap();
        let root = Tree::from_entries(vec![
            TreeEntry {
                name: b"src".to_vec().into_boxed_slice(),
                kind: EntryKind::Dir,
                oid: src,
                size: 0,
            },
            TreeEntry {
                name: b"other".to_vec().into_boxed_slice(),
                kind: EntryKind::Dir,
                oid: other,
                size: 0,
            },
        ]);
        let root = store.put_object(ObjKind::Tree, &root.encode_git()).unwrap();

        let mut files = Vec::new();
        assert!(store
            .list_files_for_literal_prefixes(&root, &["src".into()], &mut files)
            .unwrap());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, b"src/a.rs");
        let mut overlapping = Vec::new();
        assert!(store
            .list_files_for_literal_prefixes(
                &root,
                &["src".into(), "src/a.rs".into()],
                &mut overlapping,
            )
            .unwrap());
        assert_eq!(
            overlapping.iter().map(|(p, _)| p.as_slice()).collect::<Vec<_>>(),
            files.iter().map(|(p, _)| p.as_slice()).collect::<Vec<_>>()
        );
        assert!(!store
            .list_files_for_literal_prefixes(&root, &[], &mut Vec::new())
            .unwrap());
        assert!(!store
            .list_files_for_literal_prefixes(&root, &["src/*.rs".into()], &mut Vec::new())
            .unwrap());

        drop(store);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn diff_modes_only_load_content_when_needed() {
        for mode in ["raw", "raw_z", "name_only", "name_status", "summary"] {
            assert!(!diff_mode_needs_content(mode, false), "{mode}");
            assert!(diff_mode_needs_content(mode, true), "{mode} with renames");
        }
        for mode in ["patch", "patch_full", "stat", "shortstat", "numstat", "check"] {
            assert!(diff_mode_needs_content(mode, false), "{mode}");
        }
    }

    #[test]
    fn format_diff_stat_matches_git_histogram_and_summary() {
        let out = format_diff_stat(
            &[("a.rs".into(), 3, 1), ("src/longer_file.rs".into(), 2, 0)],
            &HashMap::new(),
            &HashSet::new(),
        );
        assert!(out.contains(" a.rs               | 4 +++-\n"), "{out}");
        assert!(out.contains(" src/longer_file.rs | 2 ++\n"), "{out}");
        assert!(out.contains(" 2 files changed, 5 insertions(+), 1 deletion(-)\n"), "{out}");

        let large = format_diff_stat(&[("big.rs".into(), 400, 100)], &HashMap::new(), &HashSet::new());
        assert!(large.contains(" big.rs | 500 "), "{large}");
        assert!(large.contains('+'));
        assert!(large.contains('-'));
        assert!(large.contains(" 1 file changed, 400 insertions(+), 100 deletions(-)\n"), "{large}");
    }
}
