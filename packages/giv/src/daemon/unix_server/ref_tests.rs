//! Exercise shim requests against the real RPC dispatcher without a kernel mount.

use crate::daemon::{self, ws_ops};
use crate::fs::Shared;
use crate::lfs::LfsStore;
use crate::meta::{unique_suffix, MetaStore, RepoConfig};
use crate::oid::Oid;
use crate::path_index::PathIndex;
use crate::store::{CommitObj, EntryKind, TreePatch};
use crate::submodule::SubmoduleRegistry;
use serde_json::json;
use std::fs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

const MAIN: &str = "refs/heads/main";
const TOPIC: &str = "refs/heads/topic";

struct Repo {
    root: PathBuf,
    _dir: fs::File,
    shared: Arc<Shared>,
    server: Option<thread::JoinHandle<()>>,
    base: Oid,
    next: Oid,
}

impl Repo {
    fn new() -> Self {
        Self::with_config(|_| RepoConfig::default())
    }

    fn with_config(config: impl FnOnce(&std::path::Path) -> RepoConfig) -> Self {
        let root = std::env::temp_dir().join(format!("giv-refs-{}", unique_suffix()));
        fs::create_dir(&root).unwrap();
        let dir = fs::File::open(&root).unwrap();
        // The absolute test directory can be longer than sockaddr_un.sun_path.
        #[cfg(target_os = "linux")]
        let control = PathBuf::from(format!("/proc/self/fd/{}/ctl", std::os::fd::AsRawFd::as_raw_fd(&dir)));
        #[cfg(not(target_os = "linux"))]
        let control = root.join("ctl");
        let listener = UnixListener::bind(&control).unwrap();
        let repo_dir = root.join("repo");
        let (store, meta) = MetaStore::init_writer(&repo_dir, config(&root)).unwrap();
        let state = root.join("state");
        fs::create_dir_all(state.join("ws")).unwrap();
        fs::create_dir(state.join(daemon::SCRATCH_ROOT)).unwrap();
        let shared = Arc::new(Shared {
            path_index: Arc::new(PathIndex::open(&repo_dir, false).unwrap()),
            repo_dir,
            store,
            meta,
            submodules: SubmoduleRegistry::open(None, None),
            lfs: LfsStore::open(None, None),
            state,
            mount: root.join("mount"),
            control,
            worker_control: None,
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
        });
        let commit = |data: &[u8], parents| {
            let patch = TreePatch::Set {
                path: b"f".to_vec(),
                kind: EntryKind::File,
                oid: shared.store.write_blob(data).unwrap(),
                size: data.len() as u64,
            };
            let tree = shared
                .store
                .patch_tree(shared.store.empty_tree_oid().unwrap(), &[patch])
                .unwrap();
            shared
                .store
                .write_commit(&CommitObj {
                    tree,
                    parents,
                    author: "A <a@example.org> 1 +0000".into(),
                    committer: "A <a@example.org> 1 +0000".into(),
                    message: "test\n".into(),
                    extra_headers: vec![],
                })
                .unwrap()
        };
        let base = commit(b"base\n", vec![]);
        let next = commit(b"next\n", vec![base]);
        shared.store.sync_slab().unwrap();
        shared.meta.create_ref(MAIN, base, "test", json!({})).unwrap();
        shared
            .meta
            .create_ref("refs/heads/next", next, "test", json!({}))
            .unwrap();
        ws_ops::op_ws_create(&shared, &json!({"name":"w", "branch":"main", "human":true})).unwrap();
        let ws = daemon::find_ws(&shared, "w").unwrap();
        let mut marker: serde_json::Value = serde_json::from_slice(&ws.marker_bytes).unwrap();
        marker["socket"] = json!("ctl");
        fs::write(root.join(".giv-ws"), marker.to_string()).unwrap();
        let service = shared.clone();
        let server = thread::spawn(move || loop {
            let (stream, _) = listener.accept().unwrap();
            if service.shutting_down.load(Ordering::Acquire) {
                break;
            }
            super::serve_conn(stream, &service, -1, false).unwrap();
        });
        Self {
            root,
            _dir: dir,
            shared,
            server: Some(server),
            base,
            next,
        }
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        self.shared.shutting_down.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.shared.control);
        self.server.take().unwrap().join().unwrap();
        fs::remove_dir_all(&self.root).unwrap();
    }
}

// Both frontends use process::exit. Run them in a child with the same build
// and a relative socket path, independent of the parent's TMPDIR length.
#[test]
fn client() {
    if let Ok(args) = std::env::var("GIV_REF_TEST_ARGS") {
        let args: Vec<String> = serde_json::from_str(&args).unwrap();
        crate::cli::run(&args);
    }
}

impl Repo {
    fn run(&self, args: &[&str]) -> Output {
        Command::new(std::env::current_exe().unwrap())
            .current_dir(&self.root)
            .args(["--exact", "daemon::unix_server::ref_tests::client", "--nocapture"])
            .env("GIV_REF_TEST_ARGS", json!(args).to_string())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    fn reject(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(!out.status.success(), "unexpected success for {args:?}: {out:?}");
    }

    fn create_topic(&self, oid: Oid) {
        self.shared.meta.create_ref(TOPIC, oid, "test", json!({})).unwrap();
    }
}

#[test]
fn delete_without_workspace_requires_explicit_force() {
    let r = Repo::new();
    r.create_topic(r.next);
    r.reject(&["--control", "ctl", "branch", "-d", "topic"]);
    assert_eq!(r.shared.meta.get_ref(TOPIC), Some(r.next));
    r.ok(&["--control", "ctl", "branch", "-D", "topic"]);
    assert_eq!(r.shared.meta.get_ref(TOPIC), None);
    r.reject(&["--control", "ctl", "branch", "-D", "topic"]);
    r.reject(&["--control", "ctl", "branch", "-D", "main"]);
    assert_eq!(r.shared.meta.get_ref(MAIN), Some(r.base));
}

#[test]
fn delete_merged_ancestor_and_reject_missing_or_unresolved_head() {
    let r = Repo::new();
    r.create_topic(r.base);
    r.ok(&["git-shim", "switch", "--detach", "next"]);
    r.ok(&["--control", "ctl", "--ws", "w", "branch", "-d", "topic"]);
    assert_eq!(r.shared.meta.get_ref(TOPIC), None);
    r.reject(&["git-shim", "branch", "-d", "topic"]);
    r.create_topic(r.base);
    r.reject(&["--control", "ctl", "--ws", "unknown", "branch", "-d", "topic"]);
    assert_eq!(r.shared.meta.get_ref(TOPIC), Some(r.base));
    r.ok(&["git-shim", "branch", "-d", "topic"]);
    assert_eq!(r.shared.meta.get_ref(TOPIC), None);
}

#[test]
fn delete_rechecks_tip_after_a_concurrent_publication() {
    let r = Repo::new();
    r.create_topic(r.base);
    thread::scope(|scope| {
        let publisher = r.shared.publication.read().unwrap();
        let deletion = scope.spawn(|| {
            daemon::rpc_call(
                &r.shared.control,
                &json!({"op":"ref_del", "workspace":"w", "name": TOPIC}),
            )
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while *r.shared.active_rpcs.0.lock().unwrap() == 0 {
            assert!(!deletion.is_finished() && std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        r.shared
            .meta
            .set_ref_cas(TOPIC, Some(r.base), r.next, "peer", "commit", json!({}))
            .unwrap();
        drop(publisher);
        let out = deletion.join().unwrap();
        assert!(out.is_err(), "{out:?}");
    });
    assert_eq!(r.shared.meta.get_ref(TOPIC), Some(r.next));
    r.reject(&["git-shim", "branch", "-d", "topic"]);
    r.reject(&["git-shim", "branch", "-D", "main"]);
    r.ok(&["git-shim", "branch", "-D", "topic"]);
    assert_eq!(r.shared.meta.get_ref(TOPIC), None);
}

#[test]
fn delete_refuses_missing_branch_and_unknown_workspace() {
    let r = Repo::new();
    r.reject(&["--control", "ctl", "--ws", "w", "branch", "-d", "topic"]);
    r.create_topic(r.base);
    r.reject(&["--control", "ctl", "--ws", "missing", "branch", "-d", "topic"]);
    r.shared
        .meta
        .create_ref("refs/tags/v1", r.next, "test", json!({}))
        .unwrap();
    r.reject(&["git-shim", "branch", "-D", "refs/tags/v1"]);
    assert_eq!(r.shared.meta.get_ref("refs/tags/v1"), Some(r.next));
    r.ok(&["git-shim", "tag", "-d", "v1"]);
    assert_eq!(r.shared.meta.get_ref("refs/tags/v1"), None);
    assert_eq!(r.shared.meta.get_ref(TOPIC), Some(r.base));
    assert!(daemon::rpc_call(&r.shared.control, &json!({"op":"ref_del", "name": TOPIC})).is_err());
    r.ok(&["git-shim", "branch", "-d", "topic"]);
    assert_eq!(r.shared.meta.get_ref(TOPIC), None);
}

impl Repo {
    fn with_origin(remote: bool) -> Self {
        Self::with_config(|root| {
            let target = root.join("origin.git");
            let created = Command::new(crate::git_shim::find_real_git())
                .args(["init", "-q", "--bare", "--template=", "-b", "main"])
                .arg(&target)
                .output()
                .unwrap();
            assert!(created.status.success(), "{created:?}");
            RepoConfig {
                base_git_dir: (!remote).then(|| target.display().to_string()),
                git_remote: remote.then(|| format!("file://{}", target.display())),
                ..Default::default()
            }
        })
    }

    fn commit_on_main(&self) -> Oid {
        ws_ops::op_ws_commit(
            &self.shared,
            &json!({"name":"w", "allow_empty":true, "require_staged":false, "message":"local"}),
        )
        .unwrap();
        let tip = self.shared.meta.get_ref(MAIN).unwrap();
        assert_ne!(tip, self.base);
        tip
    }
}

#[test]
fn fetch_short_and_full_names_only_move_tracking_refs() {
    for (src, dst) in [
        ("main", "refs/remotes/origin/main"),
        (MAIN, "refs/remotes/origin/main"),
        ("HEAD", "refs/remotes/origin/HEAD"),
    ] {
        let r = Repo::with_origin(false);
        r.ok(&["git-shim", "push", "origin", "main"]);
        let tip = r.commit_on_main();
        let mut expected = r.shared.meta.list_refs();
        expected.insert(dst.to_string(), r.base);
        r.ok(&["git-shim", "fetch", "origin", src]);
        assert_eq!(r.shared.meta.list_refs(), expected, "{src}");
        let w = daemon::find_ws(&r.shared, "w").unwrap();
        assert_eq!(w.view.read().unwrap().base, tip);
        assert_eq!(w.target_ref.read().unwrap().as_deref(), Some(MAIN));
    }
}

#[test]
fn fetch_after_concurrent_commit_cannot_rewind_main() {
    let r = Repo::with_origin(false);
    r.ok(&["git-shim", "push", "origin", "main"]);
    thread::scope(|scope| {
        let publisher = r.shared.publication.write().unwrap();
        let fetch = scope.spawn(|| r.ok(&["git-shim", "fetch", "origin", MAIN]));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while *r.shared.active_rpcs.0.lock().unwrap() == 0 {
            assert!(!fetch.is_finished() && std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        let tip = r.commit_on_main();
        drop(publisher);
        fetch.join().unwrap();
        assert_eq!(r.shared.meta.get_ref(MAIN), Some(tip));
        assert_eq!(r.shared.meta.get_ref("refs/remotes/origin/main"), Some(r.base));
    });
}

#[test]
fn fetch_rejects_unsupported_refspecs_before_import() {
    let r = Repo::with_origin(false);
    r.ok(&["git-shim", "push", "origin", "main"]);
    r.commit_on_main();
    let expected = r.shared.meta.list_refs();
    for args in [
        &["git-shim", "fetch", "origin", "main:refs/heads/main"][..],
        &["git-shim", "fetch", "origin", "+refs/heads/main:refs/heads/main"],
        &["git-shim", "fetch", "origin", MAIN, "extra"],
        &["git-shim", "fetch", "origin", ":main"],
    ] {
        r.reject(args);
        assert_eq!(r.shared.meta.list_refs(), expected);
    }
}
