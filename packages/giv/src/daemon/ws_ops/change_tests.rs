use super::*;
use crate::daemon::{vcs_ops::op_land, SCRATCH_ROOT};
use crate::lfs::LfsStore;
use crate::meta::{unique_suffix, Change, MetaStore};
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
        req["message"] = json!(path);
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
