use super::*;
use crate::store::{CommitObj, Tree};
use std::cell::Cell;
use std::sync::mpsc::{self, Sender};
use std::thread;

const LIMIT: Duration = Duration::from_secs(10);

// Local to the GC thread so concurrently running tests never share a barrier.
thread_local! {
    static AT_GATE: Cell<Option<Sender<()>>> = const { Cell::new(None) };
}

pub(in crate::daemon) fn before_gc_publication() {
    if let Some(sender) = AT_GATE.take() {
        sender.send(()).unwrap();
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("giv-publication-{}", crate::meta::unique_suffix()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    // Run the daemon handlers and maintenance thread without mounting FUSE.
    fn open(&self) -> Arc<Shared> {
        let repo = self.0.join("repo");
        let state = self.0.join("state");
        fs::create_dir_all(&state).unwrap();
        let (store, meta) = if repo.exists() {
            MetaStore::open_writer(&repo).unwrap()
        } else {
            MetaStore::init_writer(&repo, Default::default()).unwrap()
        };
        let shared = Arc::new(Shared {
            submodules: SubmoduleRegistry::open(Some(&repo), None),
            lfs: LfsStore::open(Some(&repo), None),
            path_index: Arc::new(PathIndex::open(&repo, false).unwrap()),
            repo_dir: repo,
            store,
            meta,
            state,
            mount: self.0.join("mount"),
            control: self.0.join("ctl"),
            worker_control: None,
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
            threads: 2,
            table: Default::default(),
            publication: Default::default(),
            publish_locks: std::array::from_fn(|_| Mutex::new(())),
            notifier: OnceLock::new(),
            files: Default::default(),
            paths: Arc::new(Paths::default()),
            listed: Default::default(),
            requests: Default::default(),
            write_times: Default::default(),
            fsync_times: Default::default(),
            late_times: false,
            writeback: false,
            dirty_mtime: Default::default(),
            daemon_readonly: false,
            maintenance: MaintenanceConfig {
                gc_interval_secs: 1,
                auto_compact_segments: 1,
                compact_grace_secs: 0,
                ..Default::default()
            },
            ephemeral_roots: Default::default(),
            gc_runs: Default::default(),
            last_gc_at: Default::default(),
            rss_trims: Default::default(),
            shutting_down: Default::default(),
            active_rpcs: Default::default(),
        });
        prepare_scratch(&shared.state).unwrap();
        open_all_workspaces(&shared).unwrap();
        shared.meta.finish_workspace_recovery();
        shared
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seed(store: &ObjectStore, meta: &MetaStore) -> Oid {
    let tree = store.write_tree(Tree::from_entries(vec![])).unwrap();
    let commit = store
        .write_commit(&CommitObj {
            tree,
            parents: vec![],
            author: "Test <test@example.org> 1 +0000".into(),
            committer: "Test <test@example.org> 1 +0000".into(),
            message: "seed\n".into(),
            extra_headers: vec![],
        })
        .unwrap();
    store.sync_slab().unwrap();
    meta.create_ref("refs/heads/main", commit, "test", json!({})).unwrap();
    commit
}

fn check_lock_order(automatic: bool) {
    let fixture = Fixture::new();
    let shared = fixture.open();
    let base = seed(&shared.store, &shared.meta);
    let generation = shared.store.stats().manifest_generation;
    handle_op(&shared, "ws_create", &json!({"name":"w","branch":"main"}), false).unwrap();
    let remote = fixture.0.join("remote");
    {
        let (store, meta) = MetaStore::init_writer(&remote, Default::default()).unwrap();
        seed(&store, &meta);
    }

    // Pause a publisher between handle_op's read lock and the handler's
    // transaction/import. GC must reach the outer gate with both still free.
    let publisher = shared.publication.read().unwrap();
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let (arrived, at_gate) = mpsc::channel();
    let (finished, gc_done) = mpsc::channel();
    let gc = {
        let shared = shared.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            AT_GATE.set(Some(arrived));
            if automatic {
                run_maintenance_loop(shared, stop, 0);
            } else {
                handle_op(&shared, "compact", &json!({"gc":true}), false).unwrap();
            }
            finished.send(()).unwrap();
        })
    };
    at_gate.recv_timeout(LIMIT).unwrap();
    let (published, result) = mpsc::channel();
    let writer = {
        let shared = shared.clone();
        thread::spawn(move || {
            let commit =
                ws_ops::op_ws_commit(&shared, &json!({"name":"w","message":"next","allow_empty":true})).unwrap();
            crate::daemon::share::exchange(&shared, &json!({"store":remote,"branch":"main"}), false).unwrap();
            published.send(commit).unwrap();
        })
    };
    let progress = result.recv_timeout(LIMIT);
    // Release the simulated reader even on a timeout so inversion failures
    // cannot strand either thread in the test process.
    drop(publisher);
    *stop.0.lock().unwrap() = true;
    stop.1.notify_all();
    gc_done.recv_timeout(LIMIT).unwrap();
    gc.join().unwrap();
    writer.join().unwrap();
    let commit = progress.expect("GC held the store locks while waiting for publication");
    let oid = Oid::from_hex(commit["commit_oid"].as_str().unwrap()).unwrap();
    assert!(shared.store.stats().manifest_generation > generation);
    if automatic {
        assert_eq!(shared.gc_runs.load(Ordering::Relaxed), 1);
    }
    drop(shared);
    let reopened = fixture.open();
    assert_eq!(find_ws(&reopened, "w").unwrap().view.read().unwrap().base, oid);
    let tip = reopened.store.read_commit(&oid).unwrap();
    assert_eq!(tip.parents, vec![base]);
    reopened.store.read_commit(&base).unwrap();
    reopened.store.tree(&tip.tree).unwrap();
}

#[test]
fn manual_gc_waits_for_publishers_before_taking_store_locks() {
    check_lock_order(false);
}

#[test]
fn automatic_gc_and_shutdown_wait_for_publishers_without_deadlock() {
    check_lock_order(true);
}

thread_local! {
    static RESUME_GC: Cell<Option<Sender<()>>> = const { Cell::new(None) };
    static AT_SWITCH: Cell<Option<(Sender<()>, mpsc::Receiver<()>)>> = const { Cell::new(None) };
}

// An unguarded publisher must run to completion before GC resumes. A guarded
// one can only proceed after the index switch, so let GC finish at that point.
pub(super) fn before_publish(shared: &Shared) {
    if let Some(resume) = RESUME_GC.take() {
        if shared.publication.try_read().is_err() {
            resume.send(()).unwrap();
        } else {
            RESUME_GC.set(Some(resume));
        }
    }
}

pub(in crate::daemon) fn before_gc_switch() {
    if let Some((ready, resume)) = AT_SWITCH.take() {
        ready.send(()).unwrap();
        resume.recv_timeout(LIMIT).unwrap();
    }
}

// Produce a real detached graft, then lose only the in-memory TTL pin by
// reopening the repository. Neither the graft nor its file has another root.
fn detached_graft(fixture: &Fixture) -> Oid {
    let shared = fixture.open();
    let store = &shared.store;
    let base = seed(store, &shared.meta);
    let mut child = store.read_commit(&base).unwrap();
    child.parents.push(base);
    let onto = store.write_commit(&child).unwrap();
    child.tree = store
        .patch_tree(
            child.tree,
            &[TreePatch::Set {
                path: b"file".to_vec(),
                kind: EntryKind::File,
                oid: store.write_blob(b"payload").unwrap(),
                size: 7,
            }],
        )
        .unwrap();
    let head = store.write_commit(&child).unwrap();
    let request = json!({"base":base,"head":head,"onto":onto});
    let result = handle_op(&shared, "graft", &request, false).unwrap();
    assert_eq!(result["commits"], 1);
    let graft = Oid::from_hex(result["head"].as_str().unwrap()).unwrap();
    assert_ne!(graft, head);
    assert_ne!(graft, onto);
    graft
}

fn adopt(shared: &Arc<Shared>, op: &str, graft: Oid) -> io::Result<Value> {
    let request = match op {
        "ws_create" => json!({"op":op,"name":"w","base":graft}),
        "ws_sync" => json!({"op":op,"name":"w","target":graft}),
        _ => json!({"op":op,"name":"refs/heads/recovered","oid":graft}),
    };
    handle_op(shared, op, &request, false)
}

fn verify_adoption(shared: &Shared, op: &str, graft: Oid, result: &io::Result<Value>) {
    let published = if op.starts_with("ws_") {
        find_ws(shared, "w").ok().map(|ws| ws.view.read().unwrap().base)
    } else {
        shared.meta.get_ref("refs/heads/recovered")
    };
    if let Err(error) = result {
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let original = if op == "ws_sync" { shared.meta.main_oid() } else { None };
        assert_eq!(published, original, "{op} left a partial publication");
        assert!(!shared.store.has_object(&graft).unwrap());
        return;
    }
    assert_eq!(published, Some(graft));
    let store = &shared.store;
    let commit = store
        .read_commit(&graft)
        .unwrap_or_else(|e| panic!("{op} lost {graft}: {e}"));
    let parent = store.read_commit(&commit.parents[0]).unwrap();
    store.tree(&parent.tree).unwrap();
    assert_eq!(parent.parents, vec![shared.meta.main_oid().unwrap()]);
    store.read_commit(&parent.parents[0]).unwrap();
    let file = store.lookup_path(&commit.tree, b"file").unwrap().unwrap();
    assert_eq!(store.blob(&file.oid).unwrap().as_slice(), b"payload");
}

fn race_adoption(op: &str, automatic: bool) {
    let fixture = Fixture::new();
    let graft = detached_graft(&fixture);
    let shared = fixture.open();
    if op == "ws_sync" {
        handle_op(&shared, "ws_create", &json!({"name":"w"}), false).unwrap();
    }
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let (ready, captured) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let gc = {
        let shared = shared.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            AT_SWITCH.set(Some((ready, wait)));
            if automatic {
                run_maintenance_loop(shared, stop, 0);
            } else {
                let req = json!({"gc":true,"keep_snapshots":0,"grace_secs":3600});
                handle_op(&shared, "compact", &req, false).unwrap();
            }
        })
    };
    captured.recv_timeout(LIMIT).unwrap();
    assert!(shared.store.has_object(&graft).unwrap());
    *stop.0.lock().unwrap() = true;
    RESUME_GC.set(Some(resume));
    let result = adopt(&shared, op, graft);
    if let Some(resume) = RESUME_GC.take() {
        resume.send(()).unwrap();
    }
    gc.join().unwrap();
    assert!(
        !shared.store.has_object(&graft).unwrap(),
        "GC did not collect the unrooted graft"
    );
    shared.store.trim_caches(0.9);
    verify_adoption(&shared, op, graft, &result);
    drop(shared);
    verify_adoption(&fixture.open(), op, graft, &result);
}

#[test]
fn ref_set_cannot_publish_a_collected_graft() {
    race_adoption("ref_set", false);
}

#[test]
fn ref_create_cannot_publish_a_collected_graft() {
    race_adoption("ref_create", false);
}

#[test]
fn workspace_cannot_adopt_a_collected_graft() {
    race_adoption("ws_create", false);
}

#[test]
fn periodic_gc_excludes_ref_and_workspace_adoptions() {
    for op in ["ref_set", "ref_create", "ws_create", "ws_sync"] {
        race_adoption(op, true);
    }
}

#[test]
fn adoption_before_capture_survives_gc_and_restart() {
    for op in ["ref_set", "ref_create", "ws_create", "ws_sync"] {
        let fixture = Fixture::new();
        let graft = detached_graft(&fixture);
        let shared = fixture.open();
        if op == "ws_sync" {
            handle_op(&shared, "ws_create", &json!({"name":"w"}), false).unwrap();
        }
        let published = Ok(adopt(&shared, op, graft).unwrap());
        handle_op(&shared, "compact", &json!({"gc":true}), false).unwrap();
        shared.store.trim_caches(0.9);
        verify_adoption(&shared, op, graft, &published);
        drop(shared);
        verify_adoption(&fixture.open(), op, graft, &published);
    }
}

#[test]
fn undo_cannot_republish_a_collected_tip() {
    let fixture = Fixture::new();
    let graft = detached_graft(&fixture);
    let shared = fixture.open();
    adopt(&shared, "ref_create", graft).unwrap();
    let main = shared.meta.main_oid().unwrap();
    adopt(&shared, "ref_set", main).unwrap();
    handle_op(&shared, "undo", &json!({}), false).unwrap();
    assert_eq!(shared.meta.get_ref("refs/heads/recovered"), Some(graft));
    let moved = adopt(&shared, "ref_set", main).unwrap();
    handle_op(&shared, "compact", &json!({"gc":true}), false).unwrap();
    assert!(!shared.store.has_object(&graft).unwrap());
    let undo = handle_op(&shared, "undo", &json!({"op_id":moved["op_id"]}), false);
    assert_eq!(undo.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(shared.meta.get_ref("refs/heads/recovered"), Some(main));
}

fn collected_draft(shared: &Arc<Shared>) -> (String, Oid) {
    seed(&shared.store, &shared.meta);
    handle_op(shared, "ws_create", &json!({"name":"draft"}), false).unwrap();
    let ws = find_ws(shared, "draft").unwrap();
    fs::write(ws.upper_dir.join("draft.txt"), b"orphaned payload").unwrap();
    ws.view.write().unwrap().add_upper(b"draft.txt", false);
    ws.mark_dirty();
    let request = json!({"name":"draft","message":"abandoned","all":true});
    let draft = handle_op(shared, "ws_commit", &request, false).unwrap();
    let oid = Oid::from_hex(draft["commit_oid"].as_str().unwrap()).unwrap();
    let commit = shared.store.read_commit(&oid).unwrap();
    assert!(shared.store.lookup_path(&commit.tree, b"draft.txt").unwrap().is_some());
    let remove = json!({"name":"draft","abandon_changes":true});
    handle_op(shared, "ws_remove", &remove, false).unwrap();
    let change = draft["change_id"].as_str().unwrap();
    assert_eq!(resolve_rev_spec(shared, None, change).unwrap(), oid);
    handle_op(shared, "compact", &json!({"gc":true,"keep_snapshots":0}), false).unwrap();
    assert!(!shared.store.has_object(&oid).unwrap());
    assert_eq!(shared.meta.resolve_named(change), Some(oid));
    (change.to_owned(), oid)
}

#[test]
fn abandoned_change_cannot_republish_a_collected_draft() {
    let fixture = Fixture::new();
    let shared = fixture.open();
    let (change, _) = collected_draft(&shared);
    let create = json!({"name":"w","base":change});
    let set = json!({"name":"refs/heads/recovered","rev":change});
    let ws = handle_op(&shared, "ws_create", &create, false);
    let branch = handle_op(&shared, "ref_set", &set, false);
    assert_eq!(ws.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(branch.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(find_ws(&shared, "w").is_err());
    assert!(shared.meta.get_ref("refs/heads/recovered").is_none());
}

#[test]
fn change_close_cannot_publish_an_expired_landed_oid() {
    let fixture = Fixture::new();
    let shared = fixture.open();
    let (change, oid) = collected_draft(&shared);
    let close = json!({"change":change,"status":"landed","landed_oid":oid});
    let result = handle_op(&shared, "change_close", &close, false);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(shared.meta.get_change(&change).unwrap().landed_oid.is_none());
    let main = shared.meta.main_oid().unwrap();
    let close = json!({"change":change,"status":"landed","landed_oid":main});
    handle_op(&shared, "change_close", &close, false).unwrap();
    assert_eq!(shared.meta.resolve_named(&change), Some(main));
}

#[test]
fn land_cannot_fast_forward_to_a_cached_collected_revision() {
    let fixture = Fixture::new();
    let shared = fixture.open();
    let (change, _) = collected_draft(&shared);
    let main = shared.meta.main_oid();
    let result = handle_op(&shared, "land", &json!({"changes":[change]}), false);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(shared.meta.main_oid(), main);
}

#[test]
fn stack_sync_cannot_adopt_a_collected_parent_from_change_history() {
    let fixture = Fixture::new();
    let shared = fixture.open();
    let (parent, _) = collected_draft(&shared);
    handle_op(
        &shared,
        "change_close",
        &json!({"change":parent,"status":"landed"}),
        false,
    )
    .unwrap();
    handle_op(&shared, "ws_create", &json!({"name":"child"}), false).unwrap();
    let request = json!({"name":"child","message":"child","allow_empty":true});
    let child = handle_op(&shared, "ws_commit", &request, false).unwrap();
    let change = child["change_id"].as_str().unwrap();
    let request = json!({"change":change,"parent":parent});
    handle_op(&shared, "change_reparent", &request, false).unwrap();
    let result = handle_op(&shared, "stack_sync", &json!({"change":change}), false);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(shared.meta.get_change(change).unwrap().revisions.len(), 1);
}
