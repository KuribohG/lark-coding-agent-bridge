use super::*;
use crate::meta::{MetaStore, RepoConfig};
use crate::store::{CommitObj, EntryKind, ObjectStore, TreePatch};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("giv-git-history-{label}-{}", crate::meta::unique_suffix()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn join(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git() -> PathBuf {
    crate::git_shim::find_real_git()
}

fn run_git_at(repo: &Path, args: &[&str]) -> Output {
    Command::new(git())
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap()
}

fn init_bare(repo: &Path) {
    let out = Command::new(git())
        .args(["init", "-q", "--bare"])
        .arg(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git init --bare failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_ok(repo: &Path, args: &[&str]) -> Output {
    let out = run_git_at(repo, args);
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn git_ref(repo: &Path, name: &str) -> Option<String> {
    let out = run_git_at(repo, &["rev-parse", "--verify", "--quiet", name]);
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
}

fn show_file(repo: &Path, spec: &str) -> Vec<u8> {
    git_ok(repo, &["show", spec]).stdout
}

fn fsck(repo: &Path) {
    git_ok(repo, &["fsck", "--full", "--strict", "--no-dangling"]);
}

fn pack_count(repo: &Path) -> usize {
    fs::read_dir(repo.join("objects").join("pack"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
        .count()
}

fn set_file(store: &ObjectStore, tree: Oid, path: &str, data: &[u8]) -> Oid {
    let blob = store.write_blob(data).unwrap();
    store
        .patch_tree(
            tree,
            &[TreePatch::Set {
                path: path.as_bytes().to_vec(),
                kind: EntryKind::File,
                oid: blob,
                size: data.len() as u64,
            }],
        )
        .unwrap()
}

fn commit(store: &ObjectStore, tree: Oid, parent: Option<Oid>, ts: i64, message: &str) -> Oid {
    let identity = format!("History Test <history@example.com> {ts} +0000");
    store
        .write_commit(&CommitObj {
            tree,
            parents: parent.into_iter().collect(),
            author: identity.clone(),
            committer: identity,
            message: message.to_string(),
            extra_headers: Vec::new(),
        })
        .unwrap()
}

#[test]
fn direct_export_accepts_exact_history_limit_and_rejects_100001_commits() {
    let tmp = TestDir::new("large");
    let giv_repo = tmp.join("giv");
    let (store, meta) = MetaStore::init_writer(&giv_repo, RepoConfig::default()).unwrap();

    let tree = set_file(&store, store.empty_tree_oid().unwrap(), "f", b"root\n");
    let mut tip = None;
    let mut at_limit = None;
    for i in 1..=100_001 {
        tip = Some(commit(&store, tree, tip, 1_000_000 + i, &format!("linear {i}")));
        if i == 100_000 {
            at_limit = tip;
        }
    }
    store.sync_slab().unwrap();
    let at_limit = at_limit.unwrap();
    let tip = tip.unwrap();

    let exact_ref = "refs/heads/exact";
    meta.create_ref(exact_ref, at_limit, "test", serde_json::json!({}))
        .unwrap();
    let exact_git = tmp.join("exact.git");
    init_bare(&exact_git);
    let report = export_to_git(&store, &meta, &exact_git, exact_ref, "refs/heads/main", &git()).unwrap();
    assert_eq!(report.exported_commits, 100_000);
    assert_eq!(git_ref(&exact_git, "refs/heads/main").unwrap(), at_limit.to_hex());
    assert_eq!(show_file(&exact_git, "refs/heads/main:f"), b"root\n");
    fsck(&exact_git);

    let over_ref = "refs/heads/over";
    meta.create_ref(over_ref, tip, "test", serde_json::json!({})).unwrap();
    let over_git = tmp.join("over.git");
    init_bare(&over_git);
    let result = export_to_git(&store, &meta, &over_git, over_ref, "refs/heads/main", &git());
    if let Ok(report) = &result {
        let check = run_git_at(&over_git, &["fsck", "--full", "--strict", "--no-dangling"]);
        panic!(
            "unexpected success {report:?}, ref {:?}, packs {}, fsck {}: {} {}",
            git_ref(&over_git, "refs/heads/main"),
            pack_count(&over_git),
            check.status,
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr)
        );
    }
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("100000"), "{err}");
    assert_eq!(meta.get_ref(over_ref), Some(tip));
    assert_eq!(git_ref(&over_git, "refs/heads/main"), None);
    assert_eq!(pack_count(&over_git), 0);
    fsck(&over_git);
}

#[test]
fn direct_export_completes_preloaded_commit_and_tree() {
    let tmp = TestDir::new("preloaded");
    let (store, meta) = MetaStore::init_writer(&tmp.join("giv"), RepoConfig::default()).unwrap();
    let tree = set_file(&store, store.empty_tree_oid().unwrap(), "a", b"not preloaded\n");
    let tip = commit(&store, tree, None, 1_000, "source");
    let branch = "refs/heads/main";
    meta.create_ref(branch, tip, "test", serde_json::json!({})).unwrap();
    let target = tmp.join("target.git");
    init_bare(&target);
    let pack = build_git_packfile_v2(&[store.read_raw(&tip).unwrap(), store.read_raw(&tree).unwrap()]).unwrap();
    install_pack_into_git(&git(), &open_git_repo(&target).unwrap(), &pack).unwrap();
    assert!(!run_git_at(&target, &["fsck", "--full", "--strict", &tip.to_hex()])
        .status
        .success());
    let report = export_to_git(&store, &meta, &target, branch, branch, &git()).unwrap();
    assert_eq!(report.exported_objects, 1);
    assert_eq!(show_file(&target, "refs/heads/main:a"), b"not preloaded\n");
    fsck(&target);
}

#[test]
fn direct_export_installs_physical_empty_tree() {
    let tmp = TestDir::new("empty-tree");
    let (store, meta) = MetaStore::init_writer(&tmp.join("giv"), RepoConfig::default()).unwrap();
    let tip = commit(&store, store.empty_tree_oid().unwrap(), None, 1_000, "empty");
    let target = tmp.join("target.git");
    init_bare(&target);
    let branch = "refs/heads/main";
    meta.create_ref(branch, tip, "test", serde_json::json!({})).unwrap();
    let report = export_to_git(&store, &meta, &target, branch, branch, &git()).unwrap();
    assert_eq!(report.exported_objects, 2);
    fsck(&target);
}
