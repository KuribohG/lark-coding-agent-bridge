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
            ws_ops::op_ws_stage(&shared, &json!({"name":"w","all":true})).unwrap();
            let commit = ws_ops::op_ws_commit(&shared, &json!({"name":"w","message":"next","allow_empty":true})).unwrap();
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
