//! Repository-wide VCS, landing, merge-tree, graft, Git bridge, and compaction RPC handlers.

use super::{
    bad, flag, live_roots, ms, opt_str, pin_ephemeral_root, req_str, resolve_rev_spec, str_list,
    strip_invalid_rewritten_headers,
};
use crate::fs::Shared;
use crate::git_bridge;
use crate::merge;
use crate::meta::{now_unix, Change, ChangeEdit, ChangeRevision, ChangeStatus, RevisionEdit, RevisionKind};
use crate::oid::Oid;
use crate::setbase::{self, PendingBase, SyncMode};
use crate::store::CommitObj;
use serde_json::{json, Value};
use std::io;
use std::path::PathBuf;
use std::time::Instant;

pub(crate) fn op_change_list(shared: &Shared, req: &Value) -> io::Result<Value> {
    let status = match opt_str(req, "status") {
        Some("open") => Some(ChangeStatus::Open),
        Some("landed") => Some(ChangeStatus::Landed),
        Some("abandoned") => Some(ChangeStatus::Abandoned),
        _ => None,
    };
    Ok(json!({ "changes": shared.meta.list_changes(status) }))
}

pub(crate) fn op_change_show(shared: &Shared, req: &Value) -> io::Result<Value> {
    let cid = req_str(req, "change")?;
    let ch = shared
        .meta
        .get_change(cid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("change `{cid}` not found")))?;
    Ok(json!({ "change": ch }))
}

/// Critique-style CL interdiff across revisions of a `ChangeId`.
///
/// When `r1.base_commit != r2.base_commit` (the CL was rebased/synced between revisions), replays
/// `r1`'s delta onto `r2.base_commit` in memory via 3-way `merge_trees` and diffs the rebased tree
/// against `r2.tree_oid` so unrelated upstream commits from the rebase are stripped out cleanly.
pub(crate) fn op_change_diff(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let cid = req_str(req, "change")?;
    let ch = shared
        .meta
        .get_change(cid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("change `{cid}` not found")))?;
    if ch.revisions.is_empty() {
        return Err(bad(format!("change `{cid}` has no revisions")));
    }

    let mode = opt_str(req, "mode").unwrap_or("patch");
    let full = flag(req, "full");
    let from_req = req.get("from_rev").and_then(Value::as_u64).map(|n| n as u32);
    let to_req = req.get("to_rev").and_then(Value::as_u64).map(|n| n as u32);
    let paths_filter = str_list(req, "paths").unwrap_or_default();

    let to_idx = match to_req {
        Some(n) => ch
            .revisions
            .iter()
            .position(|r| r.rev == n)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("change `{cid}` has no revision r{n}")))?,
        None => ch.revisions.len() - 1,
    };
    let r2 = &ch.revisions[to_idx];

    // Decide whether we are computing a full CL diff (`base_commit -> r2`) or an interdiff (`r1 -> r2`).
    let r1_opt: Option<&ChangeRevision> = if full || from_req == Some(0) {
        None
    } else if let Some(f) = from_req {
        let r1 = ch
            .revisions
            .iter()
            .find(|r| r.rev == f)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("change `{cid}` has no revision r{f}")))?;
        Some(r1)
    } else if to_idx > 0 {
        Some(&ch.revisions[to_idx - 1])
    } else {
        None
    };

    let (left_tree, from_rev_num, from_base_oid, rebased_interdiff, rebase_conflicts) = match r1_opt {
        None => {
            let base_tree = shared.store.commit_tree(&r2.base_commit)?;
            (base_tree, 0u32, r2.base_commit, false, Vec::new())
        }
        Some(r1) if r1.base_commit == r2.base_commit => (r1.tree_oid, r1.rev, r1.base_commit, false, Vec::new()),
        Some(r1) => {
            if shared.daemon_readonly {
                // Read-only daemon cannot write ephemeral merge trees to slab; fall back to direct tree diff.
                (r1.tree_oid, r1.rev, r1.base_commit, false, Vec::new())
            } else {
                let r1_base_tree = shared.store.commit_tree(&r1.base_commit)?;
                let r2_base_tree = shared.store.commit_tree(&r2.base_commit)?;
                let _tx = shared.store.begin_write_tx();
                let merge_opts = merge::MergeOptions::for_commit_replay(
                    merge::commit_timestamp(&shared.store, &r2.base_commit),
                    merge::commit_timestamp(&shared.store, &r1.commit_oid),
                );
                let merged = merge::merge_trees_with_options(
                    &shared.store,
                    Some(r1_base_tree),
                    Some(r2_base_tree),
                    Some(r1.tree_oid),
                    merge_opts,
                )?;
                pin_ephemeral_root(&_tx, shared, merged.tree_oid, false);
                (merged.tree_oid, r1.rev, r1.base_commit, true, merged.conflicts)
            }
        }
    };

    let matches_path = |p: &str| {
        paths_filter.is_empty()
            || paths_filter.iter().any(|pref| {
                let c = pref.trim_end_matches('/');
                c.is_empty() || c == "." || p == c || p.starts_with(&format!("{c}/"))
            })
    };

    let entries: Vec<_> = merge::diff_trees(&shared.store, Some(&left_tree), Some(&r2.tree_oid))?
        .into_iter()
        .filter(|e| matches_path(&e.path))
        .collect();
    let mut resp = super::query_ops::format_diff_response(&shared.store, &entries, None, mode)?;
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("change_id".into(), json!(ch.id));
        obj.insert("from_rev".into(), json!(from_rev_num));
        obj.insert("to_rev".into(), json!(r2.rev));
        obj.insert("from_base".into(), json!(from_base_oid));
        obj.insert("to_base".into(), json!(r2.base_commit));
        obj.insert("rebased_interdiff".into(), json!(rebased_interdiff));
        obj.insert("rebase_conflicts".into(), json!(rebase_conflicts));
        obj.insert("ms".into(), json!(ms(started)));
    }
    Ok(resp)
}

pub(crate) fn op_change_close(shared: &Shared, req: &Value) -> io::Result<Value> {
    let status = match opt_str(req, "status").unwrap_or("abandoned") {
        "landed" => ChangeStatus::Landed,
        "abandoned" => ChangeStatus::Abandoned,
        other => return Err(bad(format!("invalid close status `{other}` (expected landed or abandoned)"))),
    };
    if let Some(ws_name) = opt_str(req, "workspace") {
        let closed = shared.meta.close_workspace_changes(ws_name, status)?;
        return Ok(json!({ "closed": closed }));
    }
    let cid = req_str(req, "change")?;
    let mut update = edit_change(shared, cid)?;
    update.change.status = status;
    if let Some(oid_s) = opt_str(req, "landed_oid") {
        let oid = Oid::from_hex(oid_s)?;
        shared.store.object_header(&oid)?;
        update.change.landed_oid = Some(oid);
    }
    let ch = shared.meta.upsert_change(update)?;
    Ok(json!({ "change": ch, "closed": 1 }))
}

fn edit_change(shared: &Shared, cid: &str) -> io::Result<ChangeEdit> {
    shared
        .meta
        .get_change(cid)
        .map(ChangeEdit::existing)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("change `{cid}` not found")))
}

/// Sets or clears `parent_change_id` on a CL (with cycle detection) for stacked changes.
pub(crate) fn op_change_reparent(shared: &Shared, req: &Value) -> io::Result<Value> {
    let cid = req_str(req, "change")?;
    let mut update = edit_change(shared, cid)?;
    update.change.parent_change_id = opt_str(req, "parent")
        .filter(|p| !p.is_empty() && *p != "none" && *p != "null")
        .map(str::to_owned);
    let ch = shared.meta.upsert_change(update)?;
    Ok(json!({ "change": ch }))
}

fn expected_parent_tip(shared: &Shared, ch: &Change) -> Option<Oid> {
    let pid = ch.parent_change_id.as_deref()?;
    let parent = shared.meta.get_change(pid)?;
    match parent.status {
        ChangeStatus::Landed => parent.landed_oid.or_else(|| parent.latest().map(|r| r.commit_oid)),
        ChangeStatus::Open => parent.latest().map(|r| r.commit_oid),
        ChangeStatus::Abandoned => None,
    }
}

/// Returns stacked-CL topology and `needs_rebase` status for one stack or all open stacks.
pub(crate) fn op_stack_show(shared: &Shared, req: &Value) -> io::Result<Value> {
    let focus = opt_str(req, "change");
    let all = shared.meta.list_changes(None);
    let by_id: std::collections::HashMap<String, Change> =
        all.iter().map(|c| (c.id.clone(), c.clone())).collect();

    // Find roots: either ancestor root of `focus`, or all open changes without an open parent.
    let mut roots: Vec<String> = Vec::new();
    if let Some(fid) = focus {
        if !by_id.contains_key(fid) {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("change `{fid}` not found")));
        }
        let mut cur = fid.to_string();
        let mut seen = std::collections::HashSet::new();
        while seen.insert(cur.clone()) {
            match by_id.get(&cur).and_then(|c| c.parent_change_id.as_ref()) {
                Some(p) if by_id.contains_key(p) => cur = p.clone(),
                _ => break,
            }
        }
        roots.push(cur);
    } else {
        for c in &all {
            let has_parent_in_map = c
                .parent_change_id
                .as_ref()
                .is_some_and(|p| by_id.contains_key(p));
            if !has_parent_in_map && (c.status == ChangeStatus::Open || !shared.meta.change_children(&c.id).is_empty()) {
                roots.push(c.id.clone());
            }
        }
        roots.sort();
    }

    let mut stacks = Vec::new();
    for root_id in roots {
        let mut nodes = Vec::new();
        let mut queue = std::collections::VecDeque::new();
        let mut visited = std::collections::HashSet::new();
        queue.push_back((root_id, 0usize));
        while let Some((id, depth)) = queue.pop_front() {
            if !visited.insert(id.clone()) {
                continue;
            }
            let Some(ch) = by_id.get(&id) else {
                continue;
            };
            let latest = ch.latest();
            let parent_tip = expected_parent_tip(shared, ch);
            let needs_rebase = ch.status == ChangeStatus::Open
                && parent_tip.is_some()
                && latest.is_some_and(|r| Some(r.base_commit) != parent_tip);
            nodes.push(json!({
                "id": ch.id,
                "parent_change_id": ch.parent_change_id,
                "depth": depth,
                "status": ch.status,
                "workspace": ch.workspace,
                "rev": latest.map(|r| r.rev),
                "base_commit": latest.map(|r| r.base_commit),
                "commit_oid": latest.map(|r| r.commit_oid),
                "expected_parent_tip": parent_tip,
                "needs_rebase": needs_rebase,
                "subject": latest.map(|r| r.message.lines().next().unwrap_or("")),
            }));
            let mut kids = shared.meta.change_children(&ch.id);
            kids.sort_by(|a, b| a.id.cmp(&b.id));
            for kid in kids {
                queue.push_back((kid.id, depth + 1));
            }
        }
        if !nodes.is_empty() {
            stacks.push(nodes);
        }
    }

    Ok(json!({ "stacks": stacks }))
}

// Rebase one change, and only move its workspace when it still represents
// that revision. A failed ref comparison must publish neither half.
fn publish_stack_revision(
    shared: &Shared,
    ws: Option<&crate::workspace::Workspace>,
    old: Oid,
    update: RevisionEdit,
    revision: ChangeRevision,
) -> io::Result<bool> {
    if let Some(ws) = ws.filter(|ws| {
        !ws.gone.load(std::sync::atomic::Ordering::Acquire)
            && ws.view.read().unwrap().base == old
            && ws.change_id.read().unwrap().as_deref() == Some(update.id.as_str())
    }) {
        ws.check_recovery()?;
        if ws.staged.read().unwrap().is_empty()
            && !ws.has_conflicts()
            && ws.status(&shared.read_ctx(), false)?.is_empty()
        {
            let target = ws.target_ref.read().unwrap().clone();
            let intent = PendingBase {
                base: revision.commit_oid,
                root: revision.tree_oid,
                mode: SyncMode::Keep,
                branch: target.clone(),
                checkout: None,
                install: None,
                generation: None,
                overlay: None,
                cleanup_dirs: Default::default(),
            };
            setbase::publish_intent(
                shared,
                ws,
                intent,
                false,
                Some(Box::new(move |receipt| {
                    shared.meta.commit_snapshot_and_change(
                        None,
                        update,
                        revision,
                        target.as_deref().map(|branch| (branch, old)),
                        RevisionKind::StackSync,
                        Some(receipt),
                    )
                })),
            )?;
            return Ok(true);
        }
    }
    shared
        .meta
        .commit_snapshot_and_change(None, update, revision, None, RevisionKind::StackSync, None)?;
    Ok(false)
}

/// Cascade-rebases all open descendant CLs in topological order purely in memory using rename-aware
/// 3-way merge, preserving stable `ChangeId`s and optionally syncing attached clean workspaces.
pub(crate) fn op_stack_sync(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let root_cid = req_str(req, "change")?;
    let sync_workspaces = req.get("sync_workspaces").and_then(Value::as_bool).unwrap_or(true);
    let onto_override = match opt_str(req, "onto") {
        Some(spec) => Some(resolve_rev_spec(shared, None, spec)?),
        None => None,
    };

    if shared.meta.get_change(root_cid).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("change `{root_cid}` not found"),
        ));
    }

    let mut rebased = Vec::new();
    let mut up_to_date = Vec::new();
    let mut conflicts = Vec::new();
    let mut blocked: std::collections::HashSet<String> = std::collections::HashSet::new();

    // BFS from root_cid down all descendants.
    let mut queue = std::collections::VecDeque::new();
    let mut seen = std::collections::HashSet::new();
    queue.push_back((root_cid.to_string(), onto_override));

    while let Some((cid, explicit_onto)) = queue.pop_front() {
        if !seen.insert(cid.clone()) {
            continue;
        }
        let Some(ch) = shared.meta.get_change(&cid) else {
            continue;
        };
        if ch.parent_change_id.as_ref().is_some_and(|p| blocked.contains(p)) {
            blocked.insert(cid.clone());
            conflicts.push(json!({
                "id": cid,
                "reason": "blocked by conflicted parent change",
            }));
            for kid in shared.meta.change_children(&cid) {
                queue.push_back((kid.id, None));
            }
            continue;
        }

        if ch.status == ChangeStatus::Open {
            let target_base = explicit_onto.or_else(|| expected_parent_tip(shared, &ch));
            if let (Some(new_base), Some(latest)) = (target_base, ch.latest().cloned()) {
                if latest.base_commit == new_base {
                    up_to_date.push(cid.clone());
                } else {
                    // Match the commit lock order. A stack may cover many workspaces,
                    // so only hold the current workspace while publishing its revision.
                    let workspace = ch
                        .workspace
                        .as_deref()
                        .filter(|_| sync_workspaces)
                        .and_then(|name| super::find_ws(shared, name).ok())
                        .filter(|ws| !ws.readonly);
                    let _commit = workspace.as_ref().map(|ws| ws.commit_lock.lock().unwrap());
                    let _tx = shared.store.begin_write_tx();
                    let old_base_tree = shared.store.commit_tree(&latest.base_commit)?;
                    // A landed parent without a landed_oid falls back to its
                    // last draft, which is no longer a GC root.
                    shared.store.object_header(&new_base)?;
                    let new_base_tree = shared.store.commit_tree(&new_base)?;
                    let merge_opts = merge::MergeOptions::for_commit_replay(
                        merge::commit_timestamp(&shared.store, &new_base),
                        merge::commit_timestamp(&shared.store, &latest.commit_oid),
                    );
                    let merged = merge::merge_trees_with_options(
                        &shared.store,
                        Some(old_base_tree),
                        Some(new_base_tree),
                        Some(latest.tree_oid),
                        merge_opts,
                    )?;
                    if !merged.conflicts.is_empty() {
                        blocked.insert(cid.clone());
                        conflicts.push(json!({
                            "id": cid,
                            "onto": new_base,
                            "conflicts": merged.conflicts,
                        }));
                    } else {
                        let orig_c = shared.store.read_commit(&latest.commit_oid)?;
                        let new_c = CommitObj {
                            tree: merged.tree_oid,
                            parents: vec![new_base],
                            author: orig_c.author,
                            committer: orig_c.committer,
                            message: orig_c.message,
                            extra_headers: strip_invalid_rewritten_headers(orig_c.extra_headers),
                        };
                        let new_commit_oid = shared.store.write_commit(&new_c)?;
                        let _ = shared.path_index.index_commit(&shared.store, &new_commit_oid);
                        let update = RevisionEdit::existing(&ch);
                        let next_rev = update.next_number()?;
                        let revision = ChangeRevision {
                            rev: next_rev,
                            base_commit: new_base,
                            commit_oid: new_commit_oid,
                            tree_oid: merged.tree_oid,
                            snapshot_id: latest.snapshot_id,
                            changed_paths: latest.changed_paths,
                            message: latest.message,
                            author: latest.author,
                            created_at: now_unix(),
                        };
                        shared.store.sync_slab()?;
                        let synced_ws =
                            publish_stack_revision(shared, workspace.as_deref(), latest.commit_oid, update, revision)?;

                        let mut entry = json!({
                            "id": cid,
                            "rev": next_rev,
                            "old_commit": latest.commit_oid,
                            "new_commit": new_commit_oid,
                            "onto": new_base,
                            "synced_workspace": synced_ws,
                        });
                        if !merged.notices.is_empty() {
                            entry["notices"] = json!(merged.notices);
                        }
                        rebased.push(entry);
                    }
                }
            }
        }

        for kid in shared.meta.change_children(&cid) {
            queue.push_back((kid.id, None));
        }
    }

    Ok(json!({
        "root": root_cid,
        "rebased": rebased,
        "up_to_date": up_to_date,
        "conflicts": conflicts,
        "ms": ms(started),
    }))
}

pub(crate) fn op_merge_tree(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let _tx = shared.store.begin_write_tx();
    let resolve_tree = |key: &str| -> io::Result<(Oid, Option<i64>)> {
        let spec = req_str(req, key)?;
        let oid = resolve_rev_spec(shared, None, spec)?;
        match shared.store.object_header(&oid)?.0 {
            crate::oid::ObjKind::Tree => Ok((oid, None)),
            crate::oid::ObjKind::Commit => {
                let c = shared.store.read_commit(&oid)?;
                Ok((c.tree, merge::parse_git_timestamp(&c.committer)))
            }
            k => Err(bad(format!("{key} resolved to {k:?}, expected commit or tree"))),
        }
    };
    let (base, _) = resolve_tree("base")?;
    let (ours, ours_ts) = resolve_tree("ours")?;
    let (theirs, theirs_ts) = resolve_tree("theirs")?;
    let res = merge::merge_trees_with_options(
        &shared.store,
        Some(base),
        Some(ours),
        Some(theirs),
        merge::MergeOptions::for_branch_merge(ours_ts, theirs_ts),
    )?;
    shared.store.sync_slab()?;
    pin_ephemeral_root(&_tx, shared, res.tree_oid, false);
    Ok(json!({
        "tree_oid": res.tree_oid,
        "clean": res.conflicts.is_empty(),
        "conflicts": res.conflicts,
        "notices": res.notices,
        "ms": ms(started),
    }))
}

/// Replays linear commits `base..head` onto `onto` purely in memory + pack-only slab.
pub(crate) fn op_graft(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let _tx = shared.store.begin_write_tx();
    let onto = resolve_rev_spec(shared, None, req_str(req, "onto")?)?;
    let base = resolve_rev_spec(shared, None, req_str(req, "base")?)?;
    let head = resolve_rev_spec(shared, None, req_str(req, "head")?)?;

    if base == head {
        let tree = shared.store.commit_tree(&onto)?;
        return Ok(json!({
            "linear": true,
            "head": onto,
            "tree": tree,
            "commits": 0,
            "ms": ms(started),
        }));
    }

    let mut chain: Vec<(Oid, CommitObj)> = Vec::new();
    let mut cur = head;
    while cur != base {
        if chain.len() >= 10_000 {
            return Ok(json!({ "linear": false, "reason": "chain exceeds 10000 commits", "ms": ms(started) }));
        }
        let c = shared.store.read_commit(&cur)?;
        if c.parents.len() != 1 {
            return Ok(json!({ "linear": false, "reason": "non-linear or root commit in range", "ms": ms(started) }));
        }
        let next = c.parents[0];
        chain.push((cur, c));
        cur = next;
    }
    chain.reverse();

    if base == onto {
        let tree = shared.store.commit_tree(&head)?;
        return Ok(json!({
            "linear": true,
            "head": head,
            "tree": tree,
            "commits": chain.len(),
            "ms": ms(started),
        }));
    }

    let mut tip = onto;
    let mut tip_tree = shared.store.commit_tree(&onto)?;
    let mut parent_tree = shared.store.commit_tree(&base)?;
    let mut replayed = 0usize;
    let mut notices: Vec<String> = Vec::new();

    for (_old_oid, c) in chain {
        let merge_opts = merge::MergeOptions::for_commit_replay(
            merge::commit_timestamp(&shared.store, &tip),
            merge::parse_git_timestamp(&c.committer),
        );
        let merged = merge::merge_trees_with_options(
            &shared.store,
            Some(parent_tree),
            Some(tip_tree),
            Some(c.tree),
            merge_opts,
        )?;
        notices.extend(merged.notices);
        if !merged.conflicts.is_empty() {
            let detail = merged
                .conflicts
                .iter()
                .map(|cf| format!("CONFLICT ({}): {}", cf.reason, cf.path))
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(json!({
                "linear": true,
                "conflict": detail,
                "conflicts": merged.conflicts,
                "notices": notices,
                "ms": ms(started),
            }));
        }
        if merged.tree_oid != tip_tree || c.tree == parent_tree {
            let new_c = CommitObj {
                tree: merged.tree_oid,
                parents: vec![tip],
                author: c.author,
                committer: c.committer,
                message: c.message,
                extra_headers: strip_invalid_rewritten_headers(c.extra_headers),
            };
            tip = shared.store.write_commit(&new_c)?;
            tip_tree = merged.tree_oid;
            replayed += 1;
        }
        parent_tree = c.tree;
    }
    if replayed > 0 {
        shared.store.sync_slab()?;
        pin_ephemeral_root(&_tx, shared, tip, true);
    }

    Ok(json!({
        "linear": true,
        "head": tip,
        "tree": tip_tree,
        "commits": replayed,
        "notices": notices,
        "ms": ms(started),
    }))
}

pub(crate) fn op_ref_set(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let target = opt_str(req, "oid")
        .or_else(|| opt_str(req, "rev"))
        .ok_or_else(|| bad("oid or rev is required"))?;
    let oid = resolve_rev_spec(shared, opt_str(req, "workspace"), target)?;
    let expected = match opt_str(req, "expected") {
        Some(e) => Some(resolve_rev_spec(shared, opt_str(req, "workspace"), e)?),
        None => None,
    };
    let actor = opt_str(req, "actor").unwrap_or("admin");
    let (op_id, main_rev) = if req["op"] == "ref_create" {
        shared.meta.create_ref(name, oid, actor, json!({}))?
    } else {
        shared
            .meta
            .set_ref_cas(name, expected, oid, actor, "ref_set", json!({}))?
    };
    Ok(json!({ "name": name, "oid": oid, "op_id": op_id, "main_rev": main_rev }))
}

pub(crate) fn op_ref_del(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let actor = opt_str(req, "actor").unwrap_or("admin");
    if name.starts_with("refs/heads/") {
        let table = shared.table.read().unwrap();
        if let Some(ws) = table
            .by_slot
            .values()
            .find(|ws| ws.target_ref.read().unwrap().as_deref() == Some(name))
        {
            return Err(bad(format!(
                "cannot delete branch {name} used by workspace {}",
                ws.name
            )));
        }
        drop(table);
        // The dispatcher holds publication.write() across the attachment check,
        // tip lookup, ancestry walk and deletion, including for legacy ref_del.
        let tip = shared
            .meta
            .get_ref(name)
            .ok_or_else(|| bad(format!("branch {name} not found")))?;
        if !flag(req, "force") {
            let workspace = opt_str(req, "workspace")
                .ok_or_else(|| bad("branch deletion requires a workspace to prove the merge (use -D to force)"))?;
            let ws = super::find_ws(shared, workspace)?;
            ws.check_recovery()?;
            let head = ws.view.read().unwrap().base;
            // is_ancestor short-circuits on equality, even for missing objects.
            if tip == head {
                shared.store.read_commit(&tip)?;
            } else if !merge::is_ancestor(&shared.store, &tip, &head)? {
                return Err(bad(format!("branch {name} is not fully merged (use -D to force)")));
            }
        }
    } else if req["op"] == "branch_delete" {
        return Err(bad("expected a local branch under refs/heads/"));
    }
    let deleted = shared.meta.delete_ref(name, actor)?;
    if !deleted && name.starts_with("refs/heads/") {
        return Err(bad(format!("branch {name} not found")));
    }
    Ok(json!({ "name": name, "deleted": deleted }))
}

pub(crate) fn op_ref_rename(shared: &Shared, req: &Value) -> io::Result<Value> {
    let old_name = req_str(req, "old")?;
    let new_name = req_str(req, "new")?;
    let force = flag(req, "force");
    let actor = opt_str(req, "actor").unwrap_or("admin");
    let oid = super::rename::rename(shared, old_name, new_name, force, actor)?;
    Ok(json!({ "old": old_name, "new": new_name, "oid": oid }))
}

/// Atomically stacks and lands one or more `ChangeId`s onto `target` ref purely in memory + pack slab.
pub(crate) fn op_land(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let _tx = shared.store.begin_write_tx();
    let target_ref = opt_str(req, "target")
        .map(str::to_string)
        .unwrap_or_else(|| shared.meta.default_ref());
    let dry_run = flag(req, "dry_run");
    let expand_stack = flag(req, "stack");
    let raw_items: Vec<String> = req
        .get("changes")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("changes array is required"))?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    if raw_items.is_empty() {
        return Err(bad("changes must not be empty"));
    }

    let orig_tip = shared
        .meta
        .get_ref(&target_ref)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("target ref `{target_ref}` not found")))?;
    // When `stack=true`, expand each requested ChangeId to include its open ancestor CL chain
    // in strict bottom-up topological order (parent before child). Use these same versions
    // for publication so a concurrent reparent cannot bypass the dependency check.
    let mut stack_changes = std::collections::HashMap::new();
    let items: Vec<String> = if expand_stack {
        let mut ordered = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for spec in &raw_items {
            let mut chain = Vec::new();
            let mut cur = Some(spec.clone());
            let mut visited = std::collections::HashSet::new();
            while let Some(id) = cur {
                if seen.contains(&id) {
                    break;
                }
                if !visited.insert(id.clone()) {
                    return Err(bad(format!("cycle in change stack at `{id}`")));
                }
                if let Some(ch) = shared.meta.get_change(&id) {
                    if ch.status == ChangeStatus::Open {
                        chain.push(id.clone());
                        cur = ch.parent_change_id.clone();
                        stack_changes.insert(id, ch);
                    } else if !chain.is_empty() && ch.status == ChangeStatus::Landed {
                        // Landed is global, but a dependency is satisfied only
                        // on targets containing that exact landing.
                        let landed = ch
                            .landed_oid
                            .or_else(|| ch.latest().map(|r| r.commit_oid))
                            .ok_or_else(|| bad(format!("no landing commit for parent change `{id}`")))?;
                        if !merge::is_ancestor(&shared.store, &landed, &orig_tip)? {
                            return Err(bad(format!("parent change `{id}` is not in target `{target_ref}`")));
                        }
                        cur = ch.parent_change_id.clone();
                    } else if !chain.is_empty() && ch.status == ChangeStatus::Abandoned {
                        return Err(bad(format!("abandoned parent change `{id}`")));
                    } else {
                        break;
                    }
                } else {
                    if !chain.is_empty() {
                        return Err(bad(format!("missing parent change `{id}`")));
                    }
                    chain.push(id);
                    break;
                }
            }
            chain.reverse();
            for id in chain {
                if seen.insert(id.clone()) {
                    ordered.push(id);
                }
            }
        }
        ordered
    } else {
        raw_items
    };

    let mut cur_tip = orig_tip;
    let orig_tree = shared.store.commit_tree(&cur_tip)?;
    let mut cur_tree = orig_tree;

    let mut landed_entries = Vec::new();
    let mut skipped_conflicts = Vec::new();
    let mut updated_changes = Vec::new();
    let mut to_index = Vec::new();

    for spec in &items {
        let ch_opt = if expand_stack {
            stack_changes.remove(spec)
        } else {
            shared.meta.get_change(spec)
        };
        let (src_commit_oid, src_tree, src_base_tree) = if let Some(ch) = &ch_opt {
            let latest = ch
                .latest()
                .ok_or_else(|| bad(format!("change {} has no revisions", ch.id)))?;
            // Landing can fast-forward directly to a closed draft. Cached
            // decoded objects can outlive that draft in the slab index.
            shared.store.object_header(&latest.commit_oid)?;
            let base_t = shared.store.commit_tree(&latest.base_commit)?;
            (latest.commit_oid, latest.tree_oid, base_t)
        } else {
            let oid = resolve_rev_spec(shared, None, spec)?;
            let c = shared.store.read_commit(&oid)?;
            let bt = match c.parents.first() {
                Some(p) => shared.store.commit_tree(p)?,
                None => shared.store.empty_tree_oid()?,
            };
            (oid, c.tree, bt)
        };

        let merge_opts = merge::MergeOptions::for_commit_replay(
            merge::commit_timestamp(&shared.store, &cur_tip),
            merge::commit_timestamp(&shared.store, &src_commit_oid),
        );
        let merged = merge::merge_trees_with_options(
            &shared.store,
            Some(src_base_tree),
            Some(cur_tree),
            Some(src_tree),
            merge_opts,
        )?;
        if !merged.conflicts.is_empty() {
            skipped_conflicts.push(json!({
                "id": spec,
                "commit_oid": src_commit_oid,
                "conflicts": merged.conflicts,
            }));
            if expand_stack {
                break;
            }
            continue;
        }
        if merged.tree_oid == cur_tree {
            if let Some(ch) = ch_opt.filter(|_| !dry_run) {
                let mut update = ChangeEdit::existing(ch);
                update.change.status = ChangeStatus::Landed;
                update.change.landed_oid = Some(cur_tip);
                updated_changes.push(update);
            }
            let mut entry = json!({
                "id": spec,
                "commit_oid": cur_tip,
                "tree_oid": cur_tree,
                "noop": true,
            });
            if !merged.notices.is_empty() {
                entry["notices"] = json!(merged.notices);
            }
            landed_entries.push(entry);
            continue;
        }
        let orig_c = shared.store.read_commit(&src_commit_oid)?;
        let prev_tip = cur_tip;
        let new_commit_oid = if orig_c.parents.as_slice() == [cur_tip] && orig_c.tree == merged.tree_oid {
            src_commit_oid
        } else {
            let grafted = CommitObj {
                tree: merged.tree_oid,
                parents: vec![cur_tip],
                author: orig_c.author,
                committer: orig_c.committer,
                message: orig_c.message,
                extra_headers: strip_invalid_rewritten_headers(orig_c.extra_headers),
            };
            shared.store.write_commit(&grafted)?
        };
        cur_tip = new_commit_oid;
        cur_tree = merged.tree_oid;
        if !dry_run {
            to_index.push(new_commit_oid);
        }

        if let Some(ch) = ch_opt.filter(|_| !dry_run) {
            let mut update = ChangeEdit::existing(ch);
            let ch = &mut update.change;
            ch.status = ChangeStatus::Landed;
            ch.landed_oid = Some(new_commit_oid);
            if new_commit_oid != src_commit_oid {
                let next_rev = (ch.revisions.len() as u32) + 1;
                let last = ch.latest().unwrap().clone();
                ch.revisions.push(ChangeRevision {
                    rev: next_rev,
                    base_commit: prev_tip,
                    commit_oid: new_commit_oid,
                    tree_oid: merged.tree_oid,
                    snapshot_id: last.snapshot_id,
                    changed_paths: last.changed_paths,
                    message: last.message,
                    author: last.author,
                    created_at: now_unix(),
                });
            }
            updated_changes.push(update);
        }
        let mut entry = json!({
            "id": spec,
            "commit_oid": new_commit_oid,
            "tree_oid": merged.tree_oid,
            "rebased": new_commit_oid != src_commit_oid,
        });
        if !merged.notices.is_empty() {
            entry["notices"] = json!(merged.notices);
        }
        landed_entries.push(entry);
    }

    shared.store.sync_slab()?;

    let main_rev = if expand_stack && !skipped_conflicts.is_empty() {
        // Neither a real landing nor a preview may report a partial stack.
        cur_tip = orig_tip;
        cur_tree = orig_tree;
        landed_entries.clear();
        shared.meta.main_rev()
    } else if dry_run {
        if cur_tip != orig_tip {
            pin_ephemeral_root(&_tx, shared, cur_tip, true);
        }
        shared.meta.main_rev()
    } else {
        let rev = shared.meta.land(
            &target_ref,
            orig_tip,
            cur_tip,
            updated_changes,
            json!({ "landed": landed_entries.len(), "conflicts": skipped_conflicts.len() }),
        )?;
        for oid in to_index {
            let _ = shared.path_index.index_commit(&shared.store, &oid);
        }
        rev
    };

    Ok(json!({
        "target": target_ref,
        "dry_run": dry_run,
        "from_oid": orig_tip,
        "to_oid": cur_tip,
        "tree_oid": cur_tree,
        "main_rev": main_rev,
        "landed": landed_entries,
        "conflicts": skipped_conflicts,
        "ms": ms(started),
    }))
}

pub(crate) fn op_revert(shared: &Shared, req: &Value) -> io::Result<Value> {
    let _tx = shared.store.begin_write_tx();
    let target_ref = opt_str(req, "target")
        .map(str::to_string)
        .unwrap_or_else(|| shared.meta.default_ref());
    let spec = req_str(req, "rev")?;
    let bad_oid = resolve_rev_spec(shared, None, spec)?;
    let bad_c = shared.store.read_commit(&bad_oid)?;
    let parent_tree = match bad_c.parents.first() {
        Some(p) => shared.store.commit_tree(p)?,
        None => shared.store.empty_tree_oid()?,
    };
    let tip_oid = shared
        .meta
        .get_ref(&target_ref)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("target ref `{target_ref}` not found")))?;
    let tip_tree = shared.store.commit_tree(&tip_oid)?;

    let merge_opts = merge::MergeOptions::for_commit_replay(
        merge::commit_timestamp(&shared.store, &tip_oid),
        Some(now_unix() as i64),
    );
    let res = merge::merge_trees_with_options(
        &shared.store,
        Some(bad_c.tree),
        Some(tip_tree),
        Some(parent_tree),
        merge_opts,
    )?;
    if !res.conflicts.is_empty() {
        return Ok(json!({ "reverted": false, "conflicts": res.conflicts, "notices": res.notices }));
    }
    let ts = now_unix();
    let revert_c = CommitObj {
        tree: res.tree_oid,
        parents: vec![tip_oid],
        author: format!("giv-revert <revert@giv.local> {ts} +0000"),
        committer: format!("giv-revert <revert@giv.local> {ts} +0000"),
        message: format!("Revert \"{}\"\n\nThis reverts commit {bad_oid}.\n", bad_c.subject()),
        extra_headers: vec![],
    };
    let new_oid = shared.store.write_commit(&revert_c)?;
    shared.store.sync_slab()?;
    let (_, rev) = shared.meta.set_ref_cas(
        &target_ref,
        Some(tip_oid),
        new_oid,
        "revert",
        "revert",
        json!({ "reverted": bad_oid }),
    )?;
    Ok(json!({
        "reverted": true,
        "reverted_oid": bad_oid,
        "commit_oid": new_oid,
        "main_rev": rev,
        "notices": res.notices,
    }))
}

pub(crate) fn op_import_git(shared: &Shared, req: &Value) -> io::Result<Value> {
    let _tx = shared.store.begin_write_tx();
    let git_path = PathBuf::from(req_str(req, "git_path")?);
    let src_ref = opt_str(req, "src_ref").unwrap_or("HEAD");
    let dst_ref = opt_str(req, "dst_ref")
        .map(str::to_string)
        .unwrap_or_else(|| shared.meta.default_ref());
    let copy = req.get("copy_objects").and_then(Value::as_bool).unwrap_or(true);
    let skip_adm = flag(req, "skip_admission");
    let rep = git_bridge::import_from_git(&shared.store, &shared.meta, &git_path, src_ref, &dst_ref, copy, skip_adm)?;
    let imported_tags = if flag(req, "import_tags") {
        git_bridge::import_requested_tags(&shared.store, &shared.meta, &git_path, copy, &dst_ref)?
    } else {
        0
    };
    Ok(json!({ "import": rep, "imported_tags": imported_tags }))
}

pub(crate) fn op_export_git(shared: &Shared, req: &Value) -> io::Result<Value> {
    if let Some(obj) = req.as_object() {
        const ALLOWED: &[&str] = &[
            "op",
            "token",
            "git_path",
            "objects_only",
            "dst_ref",
            "src_ref",
            "commit",
            "workspace",
        ];
        for key in obj.keys() {
            if !ALLOWED.contains(&key.as_str()) {
                return Err(bad(format!(
                    "unknown parameter `{key}` for export_git (valid keys: git_path, src_ref, dst_ref, commit, workspace, objects_only)"
                )));
            }
        }
    }
    let git_path = PathBuf::from(req_str(req, "git_path")?);
    let objects_only = flag(req, "objects_only");
    let dst_ref = opt_str(req, "dst_ref").unwrap_or("refs/heads/main");
    let real_git = crate::git_shim::find_real_git();
    let rep = if let Some(commit_spec) = opt_str(req, "commit") {
        let oid = resolve_rev_spec(shared, opt_str(req, "workspace"), commit_spec)?;
        let opt_ref = if objects_only { None } else { Some(dst_ref) };
        git_bridge::export_commit_to_git(&shared.store, &shared.lfs, &git_path, oid, opt_ref, &real_git)?
    } else {
        let src_ref = opt_str(req, "src_ref")
            .map(str::to_string)
            .unwrap_or_else(|| shared.meta.default_ref());
        if objects_only {
            // Pin the exact source before any destination-ref inspection or rebase.
            let oid = shared
                .meta
                .get_ref(&src_ref)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("giv ref {src_ref} not found")))?;
            git_bridge::export_commit_to_git(&shared.store, &shared.lfs, &git_path, oid, None, &real_git)?
        } else {
            git_bridge::export_to_git(
                &shared.store,
                &shared.meta,
                &shared.lfs,
                &git_path,
                &src_ref,
                dst_ref,
                &real_git,
            )?
        }
    };
    Ok(json!({ "export": rep, "lfs_copied": rep.lfs_copied, "verified_export": true }))
}

pub(crate) fn op_git_push_head(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws = super::find_ws(shared, req_str(req, "workspace")?)?;
    ws.check_recovery()?;
    // Sample the attachment and commit together. The branch itself may
    // already have been advanced by a different workspace.
    let (oid, attached) = {
        let view = ws.view.read().unwrap();
        let branch = ws.target_ref.read().unwrap().clone();
        (view.base, branch)
    };
    let dst = match &req["dst_ref"] {
        Value::Null => attached
            .as_deref()
            .filter(|name| name.starts_with("refs/heads/"))
            .ok_or_else(|| bad("detached HEAD requires an explicit push destination"))?,
        _ => req_str(req, "dst_ref")?,
    };
    if !dst.starts_with("refs/") || gix::validate::reference::name(dst.into()).is_err() {
        return Err(bad("expected a full Git destination ref"));
    }
    shared.store.read_commit(&oid)?;
    git_bridge::push_head(
        &shared.store,
        &shared.meta,
        &shared.lfs,
        &shared.repo_dir,
        oid,
        dst,
        &crate::git_shim::find_real_git(),
    )?;
    Ok(json!({ "oid": oid, "dst_ref": dst, "verified_export": true }))
}

pub(crate) fn op_sync_remote(shared: &Shared, req: &Value) -> io::Result<Value> {
    let remote_url = match opt_str(req, "remote_url") {
        Some(u) if !u.is_empty() => u.to_string(),
        _ => shared
            .meta
            .config()
            .git_remote
            .ok_or_else(|| bad("remote_url is required (no git_remote configured in repo)"))?,
    };
    let src_ref = opt_str(req, "src_ref")
        .map(str::to_string)
        .unwrap_or_else(|| shared.meta.default_ref());
    let remote_ref = opt_str(req, "remote_ref").unwrap_or("refs/heads/main");
    let real_git = crate::git_shim::find_real_git();
    let rep = git_bridge::sync_remote(
        &shared.store,
        &shared.meta,
        &shared.repo_dir,
        &remote_url,
        &src_ref,
        remote_ref,
        &real_git,
    )?;
    Ok(json!({ "sync": rep, "verified_export": true }))
}

pub(crate) fn op_compact(shared: &Shared, req: &Value) -> io::Result<Value> {
    let gc = flag(req, "gc");
    let grace_secs = req.get("grace_secs").and_then(Value::as_u64).unwrap_or(0);
    let prune_age = req.get("prune_snapshots_older_than").and_then(Value::as_u64);
    let keep_snaps = req.get("keep_snapshots").and_then(Value::as_u64).map(|n| n as usize);
    let do_meta = flag(req, "compact_meta") || prune_age.is_some() || keep_snaps.is_some();

    let checkpoint = do_meta.then_some(Checkpoint { prune_age, keep_snaps });
    let (rep, meta_rep) = compact_online(shared, gc, grace_secs, checkpoint)?;
    Ok(json!({ "compact": rep, "meta_compact": meta_rep }))
}

pub(super) struct Checkpoint {
    prune_age: Option<u64>,
    keep_snaps: Option<usize>,
}

pub(super) fn compact_online(
    shared: &Shared,
    gc: bool,
    grace_secs: u64,
    checkpoint: Option<Checkpoint>,
) -> io::Result<(crate::store::CompactReport, Option<crate::meta::MetaCompactReport>)> {
    // RPCs hold publication before entering a write transaction or import.
    // Both GC entry points must take it before the store's scan and publisher locks.
    #[cfg(test)]
    super::unix_server::publication_tests::before_gc_publication();
    let publication = (gc || checkpoint.is_some()).then(|| shared.publication.write().unwrap());
    let mut guard = gc.then(|| shared.store.begin_gc_scan());
    if let Some(gc_guard) = guard.as_mut() {
        gc_guard.freeze_publishers();
    }
    let mut roots = if gc { live_roots(shared)? } else { Default::default() };
    if checkpoint.is_some() && !gc {
        roots.snapshots = crate::gc::Roots::snapshot_pins(shared);
    }
    let meta_rep = checkpoint
        .map(|opts| {
            shared
                .meta
                .compact_meta(opts.prune_age, opts.keep_snaps, &roots.snapshots)
        })
        .transpose()?;
    let rep = if let Some(gc_guard) = guard {
        // Ref and workspace RPCs can adopt existing objects without a store
        // transaction. Keep publication exclusive through the index switch.
        let reachable = shared.meta.gc_roots(roots)?.reachable(&shared.store)?;
        #[cfg(test)]
        super::unix_server::publication_tests::before_gc_switch();
        shared.store.compact_guarded(reachable, gc_guard, grace_secs)?
    } else {
        drop(publication);
        shared.store.compact(None, grace_secs)?
    };
    Ok((rep, meta_rep))
}
