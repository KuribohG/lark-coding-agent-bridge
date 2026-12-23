use super::*;
use crate::daemon::{vcs_ops::op_land, SCRATCH_ROOT};
use crate::lfs::LfsStore;
use crate::meta::{unique_suffix, Change, ChangeStatus, MetaStore};
use crate::path_index::PathIndex;
use crate::submodule::SubmoduleRegistry;

// Exercise the real workspace, store and metadata publishers without mounting FUSE.
struct Repo(Arc<Shared>);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0.repo_dir);
    }
}

impl Repo {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("giv-change-{}", unique_suffix()));
        let (store, meta) = MetaStore::init_writer(&dir, Default::default()).unwrap();
        let author = "test <test@giv.local> 1 +0000".to_owned();
        let initial = store
            .write_commit(&CommitObj {
                tree: store.empty_tree_oid().unwrap(),
                parents: vec![],
                author: author.clone(),
                committer: author,
                message: "initial\n".into(),
                extra_headers: vec![],
            })
            .unwrap();
        store.sync_slab().unwrap();
        meta.create_ref(&meta.default_ref(), initial, "init", json!({}))
            .unwrap();
        let state = dir.join("state");
        fs::create_dir_all(state.join("ws")).unwrap();
        fs::create_dir_all(state.join(SCRATCH_ROOT)).unwrap();
        meta.finish_workspace_recovery();
        Self(Arc::new(Shared {
            store,
            meta,
            state,
            path_index: Arc::new(PathIndex::open(&dir, false).unwrap()),
            submodules: SubmoduleRegistry::open(Some(&dir), None),
            lfs: LfsStore::open(Some(&dir), None),
            mount: dir.join("mount"),
            control: dir.join("control"),
            worker_control: None,
            repo_dir: dir,
            uid: 0,
            gid: 0,
            threads: 1,
            table: Default::default(),
            publication: Default::default(),
            publish_locks: std::array::from_fn(|_| Default::default()),
            notifier: Default::default(),
            files: Default::default(),
            paths: Default::default(),
            listed: Default::default(),
            requests: Default::default(),
            write_times: Default::default(),
            fsync_times: Default::default(),
            late_times: false,
            writeback: false,
            dirty_mtime: Default::default(),
            daemon_readonly: false,
            maintenance: Default::default(),
            ephemeral_roots: Default::default(),
            gc_runs: Default::default(),
            last_gc_at: Default::default(),
            rss_trims: Default::default(),
            shutting_down: Default::default(),
            active_rpcs: Default::default(),
        }))
    }

    fn main(&self) -> Oid {
        self.0.meta.main_oid().unwrap()
    }

    fn workspace(&self, name: &str, base: Oid) {
        op_ws_create(&self.0, &json!({"name": name, "human": false, "base": base})).unwrap();
    }

    fn commit(&self, name: &str, path: &str, content: &str, mut req: Value) -> Change {
        let ws = find_ws(&self.0, name).unwrap();
        fs::write(ws.upper_dir.join(path), content).unwrap();
        ws.view.write().unwrap().add_upper(path.as_bytes(), false);
        ws.mark_dirty();
        req["name"] = json!(name);
        if req.get("message").is_none() {
            req["message"] = json!(path);
        }
        let result = op_ws_commit(&self.0, &req).unwrap();
        self.0.meta.get_change(result["change_id"].as_str().unwrap()).unwrap()
    }

    fn assert_file(&self, commit: Oid, path: &str, content: &str) {
        let tree = self.0.store.commit_tree(&commit).unwrap();
        let entry = self.0.store.lookup_path(&tree, path.as_bytes()).unwrap();
        let oid = entry.unwrap_or_else(|| panic!("{path} missing from {commit}")).oid;
        assert_eq!(self.0.store.blob(&oid).unwrap().as_slice(), content.as_bytes());
    }
}

fn assert_stack_conflict(paths: &[&str], conflict: usize) {
    let repo = Repo::new();
    repo.workspace("stack", repo.main());
    repo.workspace("upstream", repo.main());
    let mut ids = Vec::<String>::new();
    for path in paths {
        let change = repo.commit(
            "stack",
            path,
            "stack\n",
            json!({"new_change": true, "parent_change": ids.last()}),
        );
        ids.push(change.id);
    }
    let upstream = repo.commit("upstream", paths[conflict], "upstream\n", json!({}));
    op_land(&repo.0, &json!({"changes": [upstream.id]})).unwrap();
    let before = repo.main();
    let rev = repo.0.meta.main_rev();
    let journal = repo.0.repo_dir.join("meta/events.jsonl");
    let events = fs::read(&journal).unwrap();
    for dry_run in [false, true] {
        let result = op_land(
            &repo.0,
            &json!({"changes": [ids.last()], "stack": true, "dry_run": dry_run}),
        )
        .unwrap();
        assert_eq!(result["conflicts"][0]["id"], ids[conflict]);
        assert_eq!(repo.main(), before, "{result}");
        assert_eq!(result["landed"], json!([]));
        assert_eq!(result["from_oid"], result["to_oid"]);
        assert_eq!(result["tree_oid"], json!(repo.0.store.commit_tree(&before).unwrap()));
        assert_eq!(result["main_rev"], rev);
        assert_eq!(fs::read(&journal).unwrap(), events);
        for id in &ids {
            let change = repo.0.meta.get_change(id).unwrap();
            assert_eq!(change.status, ChangeStatus::Open);
            assert_eq!(change.landed_oid, None);
            assert_eq!(change.landed_rev, None);
            assert_eq!(change.revisions.len(), 1);
        }
    }
}

#[test]
fn stack_parent_conflict_does_not_publish_the_child() {
    assert_stack_conflict(&["x", "y"], 0);
}

#[test]
fn stack_child_conflict_does_not_publish_the_parent() {
    assert_stack_conflict(&["x", "y"], 1);
}

#[test]
fn stack_middle_conflict_keeps_both_ancestors_and_descendants_open() {
    assert_stack_conflict(&["x", "y", "z"], 1);
}

#[test]
fn ordinary_batch_still_skips_only_the_conflict() {
    let repo = Repo::new();
    for name in ["left", "right", "clean"] {
        repo.workspace(name, repo.main());
    }
    let left = repo.commit("left", "x", "left\n", json!({}));
    let right = repo.commit("right", "x", "right\n", json!({}));
    let clean = repo.commit("clean", "y", "clean\n", json!({}));
    let result = op_land(&repo.0, &json!({"changes": [left.id, right.id, clean.id]})).unwrap();
    assert_eq!(result["conflicts"][0]["id"], right.id);
    assert_eq!(result["landed"][0]["id"], left.id);
    assert_eq!(result["landed"][1]["id"], clean.id);
    assert_eq!(repo.0.meta.get_change(&left.id).unwrap().status, ChangeStatus::Landed);
    assert_eq!(repo.0.meta.get_change(&right.id).unwrap().status, ChangeStatus::Open);
    assert_eq!(repo.0.meta.get_change(&clean.id).unwrap().status, ChangeStatus::Landed);
    repo.assert_file(repo.main(), "x", "left\n");
    repo.assert_file(repo.main(), "y", "clean\n");
}

#[test]
fn stack_deduplicates_shared_parents_and_publishes_once() {
    let repo = Repo::new();
    repo.workspace("parent", repo.main());
    let parent = repo.commit("parent", "p", "parent", json!({}));
    let child = |name: &str| {
        repo.workspace(name, parent.latest().unwrap().commit_oid);
        repo.commit(name, name, name, json!({"parent_change": parent.id}))
    };
    let a = child("a");
    let b = child("b");
    let rev = repo.0.meta.main_rev();
    let result = op_land(&repo.0, &json!({"changes": [a.id, parent.id, b.id], "stack": true})).unwrap();
    let entries = result["landed"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(repo.0.meta.main_rev(), rev + 1);
    let reader = MetaStore::open_readonly(&repo.0.repo_dir).unwrap();
    assert_eq!(reader.main_oid(), Some(repo.main()));
    for (entry, id) in entries.iter().zip([parent.id, a.id, b.id]) {
        assert_eq!(entry["id"], id);
        let change = reader.get_change(&id).unwrap();
        assert_eq!(change.status, ChangeStatus::Landed);
        assert_eq!(change.landed_rev, Some(rev + 1));
        assert_eq!(json!(change.landed_oid), entry["commit_oid"]);
    }
    repo.assert_file(repo.main(), "p", "parent");
    repo.assert_file(repo.main(), "a", "a");
    repo.assert_file(repo.main(), "b", "b");
}

#[test]
fn stack_requires_a_landed_parent_on_the_selected_target() {
    let repo = Repo::new();
    let side = "refs/heads/side";
    let before = repo.main();
    repo.0.meta.create_ref(side, before, "init", json!({})).unwrap();
    repo.workspace("draft", before);
    let parent = repo.commit("draft", "p", "parent", json!({}));
    let child = repo.commit(
        "draft",
        "c",
        "child",
        json!({"new_change": true, "parent_change": parent.id}),
    );
    op_land(&repo.0, &json!({"changes": [parent.id], "target": side})).unwrap();
    for dry_run in [true, false] {
        let request = json!({"changes": [child.id], "stack": true, "dry_run": dry_run});
        let error = op_land(&repo.0, &request).unwrap_err();
        assert!(error.to_string().contains("not in target"), "{error}");
        assert_eq!(repo.main(), before);
        assert_eq!(repo.0.meta.get_change(&child.id).unwrap().status, ChangeStatus::Open);
    }
    op_land(&repo.0, &json!({"changes": [child.id], "stack": true, "target": side})).unwrap();
    let tip = repo.0.meta.get_ref(side).unwrap();
    repo.assert_file(tip, "p", "parent");
    repo.assert_file(tip, "c", "child");
}

#[test]
fn stack_refuses_an_abandoned_dependency() {
    let repo = Repo::new();
    repo.workspace("draft", repo.main());
    let parent = repo.commit("draft", "x", "parent", json!({}));
    let child = repo.commit(
        "draft",
        "y",
        "child",
        json!({"new_change": true, "parent_change": parent.id}),
    );
    crate::daemon::vcs_ops::op_change_close(&repo.0, &json!({"change": parent.id})).unwrap();
    let before = repo.main();
    let error = op_land(&repo.0, &json!({"changes": [child.id], "stack": true})).unwrap_err();
    assert!(error.to_string().contains("abandoned parent"), "{error}");
    assert_eq!(repo.main(), before);
    assert_eq!(repo.0.meta.get_change(&child.id).unwrap().status, ChangeStatus::Open);
}

impl Repo {
    fn file_commit(&self, path: &[u8], data: &[u8], parents: &[Oid]) -> Oid {
        self.commit_files(&[(path, data)], parents)
    }

    fn commit_files(&self, files: &[(&[u8], &[u8])], parents: &[Oid]) -> Oid {
        let store = &self.0.store;
        let patches: Vec<_> = files
            .iter()
            .map(|(path, data)| TreePatch::Set {
                path: path.to_vec(),
                kind: EntryKind::File,
                oid: store.write_blob(data).unwrap(),
                size: data.len() as u64,
            })
            .collect();
        let tree = store.patch_tree(store.empty_tree_oid().unwrap(), &patches).unwrap();
        let timestamp = 100;
        store
            .write_commit(&CommitObj {
                tree,
                parents: parents.to_vec(),
                author: format!("T <t@e> {timestamp} +0000"),
                committer: format!("T <t@e> {timestamp} +0000"),
                message: "test\n".into(),
                extra_headers: vec![],
            })
            .unwrap()
    }

    fn human_workspace(&self, head: Oid) -> Arc<Workspace> {
        op_ws_create(
            &self.0,
            &json!({"name": "w", "branch": "topic", "base": head, "human": true}),
        )
        .unwrap();
        find_ws(&self.0, "w").unwrap()
    }

    fn reopen(&self, ws: Arc<Workspace>) -> Arc<Workspace> {
        let (dir, slot) = (ws.dir.clone(), ws.slot);
        self.0.table.write().unwrap().by_slot.remove(&slot);
        drop(ws);
        let shared = &self.0;
        let ws = Workspace::open(
            dir,
            slot,
            |name, ro, human, token| shared.marker_json(name, ro, human, token),
            shared.paths.clone(),
        )
        .unwrap();
        shared.table.write().unwrap().by_slot.insert(slot, Arc::new(ws));
        find_ws(shared, "w").unwrap()
    }
}

fn check_rename_choice(side: &str, selector: Value) {
    let repo = Repo::new();
    let shared = &repo.0;
    let root = repo.file_commit(b"a", b"same\n", &[]);
    let ours = repo.file_commit(b"b", b"same\n", &[root]);
    let theirs = repo.file_commit(b"c", b"same\n", &[root]);
    let ws = repo.human_workspace(ours);
    let result = op_ws_merge(shared, &json!({"name": "w", "rev": theirs})).unwrap();
    assert_eq!(result["status"], "conflicts");
    let ws = repo.reopen(ws);
    let status = ws.status(&shared.read_ctx(), false).unwrap();
    let mut request = selector;
    request["name"] = json!("w");
    request["side"] = json!(side);
    let resolved = op_ws_resolve(shared, &request).unwrap();
    assert_eq!(resolved["remaining"], json!([]));
    let result = op_ws_merge(shared, &json!({"name": "w", "action": "continue"})).unwrap();
    let head = ws.view.read().unwrap().base;
    let commit = shared.store.read_commit(&head).unwrap();
    assert_eq!(result["commit_oid"], json!(head));
    assert_eq!(commit.parents, [ours, theirs]);
    let expected = if side == "ours" { ours } else { theirs };
    let expected_tree = shared.store.commit_tree(&expected).unwrap();
    let diff = merge::diff_trees(&shared.store, Some(&expected_tree), Some(&commit.tree)).unwrap();
    assert!(diff.is_empty(), "{side}: {diff:?}");
    assert_eq!(resolved["resolved"], json!(["a", "b", "c"]));
    for (path, (x, y)) in [("a", ('D', 'D')), ("b", ('A', 'U')), ("c", ('U', 'A'))] {
        let entry = status.iter().find(|entry| entry.path == path).unwrap();
        assert_eq!((entry.index_status, entry.worktree_status), (Some(x), Some(y)));
    }
    assert!(ws.status(&shared.read_ctx(), false).unwrap().is_empty());
}

#[test]
fn rename_rename_choose_ours() {
    check_rename_choice("ours", json!({"paths": ["a"]}));
}

#[test]
fn rename_rename_choose_theirs() {
    check_rename_choice("theirs", json!({"paths": ["a"]}));
}

#[test]
fn rename_rename_side_at_a_destination_resolves_the_group() {
    check_rename_choice("ours", json!({"paths": ["c"]}));
    check_rename_choice("theirs", json!({"paths": ["b"]}));
}

#[test]
fn rename_rename_resolve_all() {
    check_rename_choice("theirs", json!({"all": true}));
}

#[test]
fn rename_rename_stages_changed_blobs_at_their_destinations() {
    let repo = Repo::new();
    let shared = &repo.0;
    let base_data = b"shared line 1\nshared line 2\nshared line 3\nbase\n";
    let ours_data = b"shared line 1\nshared line 2\nshared line 3\nours\n";
    let theirs_data = b"shared line 1\nshared line 2\nshared line 3\ntheirs\n";
    let root = repo.file_commit(b"a", base_data, &[]);
    let ours = repo.file_commit(b"b", ours_data, &[root]);
    let theirs = repo.file_commit(b"c", theirs_data, &[root]);
    let ws = repo.human_workspace(ours);
    let tree = shared.store.commit_tree(&ours).unwrap();
    let result = op_ws_merge(shared, &json!({"name": "w", "rev": theirs})).unwrap();
    assert_eq!(result["status"], "conflicts");
    assert_eq!(read_live_ws_bytes(shared, &ws, &tree, b"a").unwrap(), None);
    let entries = ws.list_conflicts();
    let stages: Vec<_> = entries.iter().map(|e| (e.path.as_str(), e.porcelain_xy())).collect();
    assert_eq!(stages, [("a", ('D', 'D')), ("b", ('A', 'U')), ("c", ('U', 'A'))]);
    assert!(ws.staged.read().unwrap().is_empty());
    for (path, data) in [(b"b", ours_data.as_slice()), (b"c", theirs_data.as_slice())] {
        assert_eq!(
            read_live_ws_bytes(shared, &ws, &tree, path).unwrap(),
            Some((EntryKind::File, data.to_vec()))
        );
    }
    assert_eq!(entries[0].base, Some(shared.store.write_blob(base_data).unwrap()));
    assert_eq!(entries[1].ours, Some(shared.store.write_blob(ours_data).unwrap()));
    assert_eq!(entries[2].theirs, Some(shared.store.write_blob(theirs_data).unwrap()));
    op_ws_resolve(shared, &json!({"name": "w", "paths": ["a"], "side": "theirs"})).unwrap();
    let result = op_ws_merge(shared, &json!({"name": "w", "action": "continue"})).unwrap();
    assert_eq!(result["tree_oid"], json!(shared.store.commit_tree(&theirs).unwrap()));
}

#[test]
fn rename_rename_side_choice_protects_edits_and_unrelated_conflicts() {
    let repo = Repo::new();
    let shared = &repo.0;
    let root = repo.commit_files(&[(b"a", b"same\n"), (b"other", b"root\n")], &[]);
    let ours = repo.commit_files(&[(b"b", b"same\n"), (b"other", b"ours\n")], &[root]);
    let theirs = repo.commit_files(&[(b"c", b"same\n"), (b"other", b"theirs\n")], &[root]);
    let ws = repo.human_workspace(ours);
    op_ws_merge(shared, &json!({"name":"w","rev":theirs})).unwrap();
    let before = fs::read(ws.dir.join("conflicts.json")).unwrap();
    fs::write(ws.real(b"c"), b"manual work\n").unwrap();
    let request = json!({"name":"w","paths":["a"],"side":"ours"});
    let err = op_ws_resolve(shared, &request).unwrap_err();
    assert!(err.to_string().contains("resolve it explicitly"), "{err}");
    assert_eq!(fs::read(ws.real(b"c")).unwrap(), b"manual work\n");
    assert_eq!(fs::read(ws.dir.join("conflicts.json")).unwrap(), before);
    assert!(ws.staged.read().unwrap().is_empty());

    fs::write(ws.real(b"c"), b"same\n").unwrap();
    let mut plan = OverlayPlan::start(&ws);
    plan.add(
        &shared.store,
        OverlayOp::Write {
            path: b"a".to_vec(),
            kind: EntryKind::File,
            data: b"new unrelated file\n".to_vec(),
        },
    )
    .unwrap();
    plan.publish_selection(shared, &ws).unwrap();
    let resolved = op_ws_resolve(shared, &request).unwrap();
    assert_eq!(resolved["resolved"], json!(["a", "b", "c"]));
    assert_eq!(resolved["remaining"][0]["path"], "other");
    assert_eq!(fs::read(ws.real(b"a")).unwrap(), b"new unrelated file\n");
    assert!(op_ws_merge(shared, &json!({"name":"w","action":"continue"})).is_err());
}

#[test]
fn rename_rename_rejects_overlapping_add_before_installation() {
    let repo = Repo::new();
    let shared = &repo.0;
    let root = repo.file_commit(b"a", b"same\n", &[]);
    let ours = repo.file_commit(b"b", b"same\n", &[root]);
    let theirs = repo.commit_files(&[(b"b", b"unrelated\n"), (b"c", b"same\n")], &[root]);
    let ws = repo.human_workspace(ours);
    let err = op_ws_merge(shared, &json!({"name":"w","rev":theirs})).unwrap_err();
    assert!(err.to_string().contains("overlaps another path"), "{err}");
    assert_eq!(read_merge_head(&ws).unwrap(), None);
    assert!(!ws.has_conflicts());
    assert!(ws.staged.read().unwrap().is_empty());
    assert!(ws.status(&shared.read_ctx(), false).unwrap().is_empty());
    assert_eq!(ws.view.read().unwrap().base, ours);
}

#[test]
fn rename_rename_legacy_single_entry_cannot_restore_the_deleted_source() {
    let repo = Repo::new();
    let shared = &repo.0;
    let ours = repo.file_commit(b"b", b"same\n", &[]);
    let ws = repo.human_workspace(ours);
    let oid = shared.store.write_blob(b"same\n").unwrap();
    let entry = serde_json::from_value(json!({
        "path":"a", "reason":"rename/rename conflict: ours->b vs theirs->c",
        "base":oid, "ours":oid, "theirs":oid
    }))
    .unwrap();
    ws.conflicts.write().unwrap().insert("a".into(), entry);
    ws.save_conflicts().unwrap();
    let ws = repo.reopen(ws);
    let err = op_ws_resolve(shared, &json!({"name":"w","paths":["a"],"side":"ours"})).unwrap_err();
    assert!(err.to_string().contains("abort and retry"), "{err}");
    assert!(ws.has_conflicts());
    assert!(ws.staged.read().unwrap().is_empty());
    assert!(!ws.real(b"a").exists());
}

#[test]
fn rename_rename_abort_removes_the_incoming_destination() {
    let repo = Repo::new();
    let shared = &repo.0;
    let root = repo.file_commit(b"a", b"same\n", &[]);
    let ours = repo.file_commit(b"b", b"same\n", &[root]);
    let theirs = repo.file_commit(b"c", b"same\n", &[root]);
    let ws = repo.human_workspace(ours);
    let start = json!({"name": "w", "rev": theirs});
    op_ws_merge(shared, &start).unwrap();
    let ws = repo.reopen(ws);
    op_ws_merge(shared, &json!({"name": "w", "action": "abort"})).unwrap();
    let tree = shared.store.commit_tree(&ours).unwrap();
    assert_eq!(read_live_ws_bytes(shared, &ws, &tree, b"c").unwrap(), None);
    assert!(ws.status(&shared.read_ctx(), false).unwrap().is_empty());
    assert_eq!(op_ws_merge(shared, &start).unwrap()["status"], "conflicts");
}

#[test]
fn rename_rename_manual_resolution_commits_only_the_selected_files_after_reopen() {
    let repo = Repo::new();
    let shared = &repo.0;
    let root = repo.file_commit(b"a", b"same\n", &[]);
    let ours = repo.file_commit(b"b", b"same\n", &[root]);
    let theirs = repo.file_commit(b"c", b"same\n", &[root]);
    let ws = repo.human_workspace(ours);
    op_ws_merge(shared, &json!({"name":"w","rev":theirs})).unwrap();
    let ws = repo.reopen(ws);
    let mut plan = OverlayPlan::start(&ws);
    plan.add(&shared.store, OverlayOp::Delete { path: b"b".to_vec() })
        .unwrap();
    plan.publish_selection(shared, &ws).unwrap();
    fs::write(ws.real(b"c"), b"custom\n").unwrap();
    ws.mark_dirty();
    let result = op_ws_resolve(shared, &json!({"name":"w","all":true,"side":"merged"})).unwrap();
    assert_eq!(result["remaining"], json!([]));
    let ws = repo.reopen(ws);
    let result = op_ws_merge(shared, &json!({"name":"w","action":"continue"})).unwrap();
    let expected = repo.file_commit(b"c", b"custom\n", &[ours, theirs]);
    assert_eq!(result["tree_oid"], json!(shared.store.commit_tree(&expected).unwrap()));
    assert!(ws.status(&shared.read_ctx(), false).unwrap().is_empty());
}

#[test]
fn rename_rename_across_directories_removes_only_the_other_destination() {
    let repo = Repo::new();
    let shared = &repo.0;
    let root = repo.file_commit(b"old", b"same\n", &[]);
    let ours = repo.file_commit(b"here/ours", b"same\n", &[root]);
    let theirs = repo.commit_files(&[(b"there/theirs", b"same\n"), (b"there/keep", b"keep\n")], &[root]);
    let ws = repo.human_workspace(ours);
    op_ws_merge(shared, &json!({"name": "w", "rev": theirs})).unwrap();
    let ws = repo.reopen(ws);
    let result = op_ws_resolve(shared, &json!({"name":"w","paths":["here/ours"],"side":"ours"})).unwrap();
    assert_eq!(result["remaining"], json!([]));
    let result = op_ws_merge(shared, &json!({"name":"w","action":"continue"})).unwrap();
    let expected = repo.commit_files(
        &[(b"here/ours", b"same\n"), (b"there/keep", b"keep\n")],
        &[ours, theirs],
    );
    assert_eq!(result["tree_oid"], json!(shared.store.commit_tree(&expected).unwrap()));
    assert!(ws.status(&shared.read_ctx(), false).unwrap().is_empty());
}

#[test]
fn change_id_preserves_body_quotes_and_tracks_new_and_amended_revisions() {
    let repo = Repo::new();
    repo.workspace("author", repo.main());
    let old = repo.commit("author", "a", "one", json!({}));
    let body = format!(
        "Quote an older change\n\nGiv-Change-Id: {}\nThis is quoted history.",
        old.id
    );
    let new = repo.commit("author", "b", "two", json!({"new_change":true,"message":body}));
    assert_ne!(old.id, new.id);
    let expected = format!("{body}\n\nGiv-Change-Id: {}\n", new.id);
    assert_eq!(new.latest().unwrap().message, expected);
    let amended = op_ws_commit(&repo.0, &json!({"name":"author","amend":true})).unwrap();
    assert_eq!(amended["change_id"], new.id);
    let meta = MetaStore::open_readonly(&repo.0.repo_dir).unwrap();
    let amended = meta.get_change(&new.id).unwrap();
    assert_eq!(amended.revisions.len(), 2);
    for rev in &amended.revisions {
        let message = repo.0.store.read_commit(&rev.commit_oid).unwrap().message;
        assert_eq!(message, expected);
        assert_eq!(rev.message, message);
        assert_eq!(
            meta.change_id_for_commit(&rev.commit_oid, &message),
            Some(new.id.clone())
        );
    }
}

#[test]
fn change_id_replaces_duplicate_and_invalid_trailers_but_keeps_other_fields() {
    let repo = Repo::new();
    repo.workspace("author", repo.main());
    let original = "Subject\n\nBody\n\nReviewed-by: R\n continued\nGiv-Change-Id: chg_1111111111111111\n\
                    giv-change-id : bad\n\tmore\nGiv-Change-Id:\nSigned-off-by: S\n";
    let change = repo.commit("author", "a", "one", json!({"message":original}));
    let expected = format!(
        "Subject\n\nBody\n\nReviewed-by: R\n continued\nSigned-off-by: S\nGiv-Change-Id: {}\n",
        change.id
    );
    assert_eq!(change.latest().unwrap().message, expected);
    let amended = op_ws_commit(&repo.0, &json!({"name":"author","amend":true,"message":original})).unwrap();
    assert_eq!(amended["change_id"], change.id);
    let revision = repo.0.meta.get_change(&change.id).unwrap();
    assert_eq!(revision.latest().unwrap().message, expected);
    let next = repo.commit("author", "b", "two", json!({"message":expected,"new_change":true}));
    assert_ne!(next.id, change.id);
    assert_eq!(next.latest().unwrap().message, expected.replace(&change.id, &next.id));
}

#[test]
fn change_id_tap_checks_metadata_before_trusting_legacy_messages() {
    let repo = Repo::new();
    repo.workspace("author", repo.main());
    let old = repo.commit("author", "a", "one", json!({}));
    let new = repo.commit("author", "b", "two", json!({"new_change":true}));
    let meta = MetaStore::open_readonly(&repo.0.repo_dir).unwrap();
    let oid = new.latest().unwrap().commit_oid;
    let wrong = format!("Bug\n\nGiv-Change-Id: {}", old.id);
    for message in [wrong.as_str(), "Bug\n\nGiv-Change-Id: bad", "Bug without trailer"] {
        assert_eq!(meta.change_id_for_commit(&oid, message), Some(new.id.clone()));
    }
    assert_eq!(meta.change_id_for_commit(&repo.main(), &wrong), None);
}

#[test]
fn change_id_tap_accepts_only_one_valid_trailer_without_local_history() {
    let repo = Repo::new();
    let classify = |message: &str| repo.0.meta.change_id_for_commit(&repo.main(), message);
    for message in [
        "Giv-Change-Id: chg_1111111111111111",
        "Title\n\nGiv-Change-Id: chg_1111111111111111\n\nQuoted above.",
        "Title\n\nGiv-Change-Id: chg_1111111111111111\nGiv-Change-Id: chg_2222222222222222",
        "Title\n\nGiv-Change-Id: chg_1111111111111111\nGiv-Change-Id: bad",
        "Title\n\nGiv-Change-Id: chg_1111111111111111\n continued",
        "Title\n\nGiv-Change-Id: chg_000000000000000z",
        "Title\n\nGiv-Change-Id: chg_1111",
        "Title\n\nGiv-Change-Id: ",
    ] {
        assert_eq!(classify(message), None, "{message:?}");
    }
    for message in [
        "Title\n\nGiv-Change-Id: chg_1234567890abcdef\n",
        "Title\r\n\r\ngiv-change-id : chg_1234567890abcdef\r\nReviewed-by: Reviewer\r\n",
    ] {
        assert_eq!(classify(message).as_deref(), Some("chg_1234567890abcdef"));
    }
}

#[test]
fn change_id_bisect_attributes_a_legacy_commit_to_its_recorded_revision() {
    let repo = Repo::new();
    repo.workspace("author", repo.main());
    let old = repo.commit("author", "a", "one", json!({}));
    let good = old.latest().unwrap().commit_oid;
    let mut legacy = repo.commit("author", "b", "two", json!({"new_change":true}));
    // Simulate a pre-fix writer. The commit and journal both contain the
    // stale trailer, but the revision belongs to a different Change.
    legacy.id = "chg_0123456789abcdef".into();
    let rev = legacy.revisions.last_mut().unwrap();
    let mut commit = repo.0.store.read_commit(&rev.commit_oid).unwrap();
    commit.message = format!("Legacy bug\n\nGiv-Change-Id: {}\n", old.id);
    let bad = repo.0.store.write_commit(&commit).unwrap();
    repo.0.store.sync_slab().unwrap();
    rev.commit_oid = bad;
    rev.message = commit.message;
    rev.snapshot_id = None;
    repo.0.meta.upsert_change(crate::meta::ChangeEdit::new(legacy)).unwrap();
    let report = crate::tap::run_tap_bisect(crate::tap::TapBisectOptions {
        repo_dir: repo.0.repo_dir.clone(),
        good_rev: good.to_hex(),
        bad_rev: bad.to_hex(),
        target_name: "already-failed".into(),
        config_path: None,
        daemon_socket: None,
        build_dir: None,
        mode: crate::exec::ExecMode::Materialize,
        no_cache: true,
        no_prune: true,
        threads: 1,
    })
    .unwrap();
    assert_eq!(report.culprit_commit, bad);
    assert_eq!(report.culprit_change_id.as_deref(), Some("chg_0123456789abcdef"));
}

#[test]
fn change_id_prefers_the_actual_revision_to_a_noop_landing_alias() {
    let repo = Repo::new();
    repo.workspace("one", repo.main());
    repo.workspace("two", repo.main());
    let first = repo.commit("one", "a", "same", json!({}));
    let second = repo.commit("two", "a", "same", json!({}));
    let result = op_land(&repo.0, &json!({"changes":[first.id, second.id]})).unwrap();
    assert_eq!(result["landed"][1]["noop"], true);
    let alias = format!("Legacy\n\nGiv-Change-Id: {}\n", second.id);
    assert_eq!(repo.0.meta.change_id_for_commit(&repo.main(), &alias), Some(first.id));
}
