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
        "git {:?} failed: {} {}",
        args,
        String::from_utf8_lossy(&out.stdout),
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
    let report = export_to_git(
        &store,
        &meta,
        &LfsStore::open(None, None),
        &exact_git,
        exact_ref,
        "refs/heads/main",
        &git(),
    )
    .unwrap();
    assert_eq!(report.exported_commits, 100_000);
    assert_eq!(git_ref(&exact_git, "refs/heads/main").unwrap(), at_limit.to_hex());
    assert_eq!(show_file(&exact_git, "refs/heads/main:f"), b"root\n");
    fsck(&exact_git);

    let over_ref = "refs/heads/over";
    meta.create_ref(over_ref, tip, "test", serde_json::json!({})).unwrap();
    let over_git = tmp.join("over.git");
    init_bare(&over_git);
    let result = export_to_git(
        &store,
        &meta,
        &LfsStore::open(None, None),
        &over_git,
        over_ref,
        "refs/heads/main",
        &git(),
    );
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
    let report = export_to_git(
        &store,
        &meta,
        &LfsStore::open(None, None),
        &target,
        branch,
        branch,
        &git(),
    )
    .unwrap();
    assert_eq!(report.exported_objects, 1);
    assert_eq!(show_file(&target, "refs/heads/main:a"), b"not preloaded\n");
    fsck(&target);
}

#[test]
fn pinned_export_completes_preloaded_tree_before_returning_success() {
    let tmp = TestDir::new("partial-pinned");
    let (store, _meta) = MetaStore::init_writer(&tmp.join("giv"), RepoConfig::default()).unwrap();
    let tree = set_file(&store, store.empty_tree_oid().unwrap(), "a", b"missing leaf\n");
    let parent = commit(&store, tree, None, 1_000, "source");
    let tip = commit(&store, store.empty_tree_oid().unwrap(), Some(parent), 1_001, "delete");
    let pack = build_git_packfile_v2(&[store.read_raw(&parent).unwrap(), store.read_raw(&tree).unwrap()]).unwrap();
    for dst in [None, Some(MAIN)] {
        let target = tmp.join(if dst.is_none() { "objects.git" } else { "published.git" });
        init_bare(&target);
        install_pack_into_git(&git(), &open_git_repo(&target).unwrap(), &pack).unwrap();
        let check = || run_git_at(&target, &["fsck", "--full", "--strict", "--no-dangling", &tip.to_hex()]);
        let report = export_commit_to_git(&store, &LfsStore::open(None, None), &target, tip, dst, &git()).unwrap();
        let result = check();
        assert!(result.status.success(), "report={report:?}, fsck={result:?}");
        assert_eq!(git_ref(&target, MAIN), dst.map(|_| tip.to_hex()));
        assert_eq!(show_file(&target, &format!("{tip}^:a")), b"missing leaf\n");
    }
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
    let report = export_to_git(
        &store,
        &meta,
        &LfsStore::open(None, None),
        &target,
        branch,
        branch,
        &git(),
    )
    .unwrap();
    assert_eq!(report.exported_objects, 2);
    fsck(&target);
}

const MAIN: &str = "refs/heads/main";

struct Divergence {
    store: ObjectStore,
    meta: MetaStore,
    target: PathBuf,
    base: Oid,
    remote: Oid,
    local_tree: Oid,
    remote_tree: Oid,
    tmp: TestDir,
}

impl Divergence {
    fn new() -> Self {
        let tmp = TestDir::new("replay");
        let (store, meta) = MetaStore::init_writer(&tmp.join("giv"), RepoConfig::default()).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let base = commit(&store, empty, None, 1_000, "base");
        let remote_tree = set_file(&store, empty, "remote", b"remote\n");
        let remote = commit(&store, remote_tree, Some(base), 2_000, "remote");
        let local_tree = set_file(&store, empty, "b", b"local\n");
        let target = tmp.join("remote.git");
        init_bare(&target);
        export_commit_to_git(&store, &LfsStore::open(None, None), &target, remote, Some(MAIN), &git()).unwrap();
        Self {
            store,
            meta,
            target,
            base,
            remote,
            local_tree,
            remote_tree,
            tmp,
        }
    }

    fn export(&self, tip: Oid) -> io::Result<ExportReport> {
        self.store.sync_slab()?;
        self.meta.create_ref(MAIN, tip, "test", serde_json::json!({}))?;
        export_to_git(
            &self.store,
            &self.meta,
            &LfsStore::open(None, None),
            &self.target,
            MAIN,
            MAIN,
            &git(),
        )
    }

    fn assert_unpublished(&self, tip: Oid) {
        assert_eq!(self.meta.get_ref(MAIN), Some(tip));
        assert_eq!(self.meta.get_ref("refs/giv/remote-import"), None);
        assert_eq!(git_ref(&self.target, MAIN), Some(self.remote.to_hex()));
        assert_eq!(pack_count(&self.target), 1);
        fsck(&self.target);
    }
}

#[test]
fn replay_rejects_merge_discarding_second_parent_file() {
    let f = Divergence::new();
    let b = commit(&f.store, f.local_tree, Some(f.base), 1_001, "add b");
    let other_tree = set_file(&f.store, f.store.empty_tree_oid().unwrap(), "c", b"discarded\n");
    let p = commit(&f.store, other_tree, Some(f.base), 1_002, "add c");
    let mut merge = f.store.read_commit(&b).unwrap();
    merge.parents = vec![b, p];
    merge.message = "resolve by discarding c".into();
    let m = f.store.write_commit(&merge).unwrap();
    let result = f.export(m);
    if result.is_ok() {
        panic!(
            "unexpectedly replayed merge: {}",
            String::from_utf8_lossy(&git_ok(&f.target, &["ls-tree", "--name-only", MAIN]).stdout)
        );
    }
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("non-linear"), "{err}");
    f.assert_unpublished(m);
}

#[test]
fn replay_limit_keeps_first_delta_and_both_refs_consistent() {
    for n in [9_999, 10_000, 10_001] {
        let f = Divergence::new();
        let mut tip = f.base;
        for i in 1..=n {
            tip = commit(&f.store, f.local_tree, Some(tip), 1_000 + i as i64, "local");
        }
        let result = f.export(tip);
        if n > 10_000 {
            if let Ok(report) = result {
                panic!(
                    "unexpectedly published truncated history {report:?}, files: {}",
                    String::from_utf8_lossy(&git_ok(&f.target, &["ls-tree", "--name-only", MAIN]).stdout)
                );
            }
            let err = result.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(err.to_string().contains("10000"), "{err}");
            f.assert_unpublished(tip);
            continue;
        }
        let report = result.unwrap();
        assert!(report.rebased_on_remote);
        assert_eq!(report.exported_commits, n);
        assert_eq!(f.meta.get_ref(MAIN), Some(report.to_oid));
        assert_eq!(git_ref(&f.target, MAIN), Some(report.to_oid.to_hex()));
        assert_eq!(
            f.store.commit_tree(&report.to_oid).unwrap(),
            set_file(&f.store, f.remote_tree, "b", b"local\n")
        );
        assert_eq!(show_file(&f.target, "refs/heads/main:b"), b"local\n");
        assert_eq!(show_file(&f.target, "refs/heads/main:remote"), b"remote\n");
        fsck(&f.target);
    }
}

#[test]
fn fast_forward_preserves_merge_and_its_resolution() {
    let f = Divergence::new();
    let side = commit(&f.store, f.local_tree, Some(f.base), 1_001, "add b");
    let mut merge = f.store.read_commit(&f.remote).unwrap();
    merge.parents = vec![f.remote, side];
    merge.message = "keep remote".into();
    let m = f.store.write_commit(&merge).unwrap();
    let report = f.export(m).unwrap();
    assert!(!report.rebased_on_remote);
    assert_eq!(report.to_oid, m);
    assert_eq!(git_ref(&f.target, MAIN), Some(m.to_hex()));
    assert_eq!(git_ok(&f.target, &["ls-tree", "--name-only", MAIN]).stdout, b"remote\n");
    fsck(&f.target);
}

// P's blob is missing. A reverse breadth-first traversal of M(P, X(P))
// writes X before discovering the failure in P.
fn interrupted_import(legacy_slab: bool, copy: bool) {
    let tmp = TestDir::new("interrupted");
    let git_path = tmp.join("source.git");
    init_bare(&git_path);
    let (src, _) = MetaStore::init_writer(&tmp.join("source"), RepoConfig::default()).unwrap();
    let empty = src.empty_tree_oid().unwrap();
    let p_tree = set_file(&src, empty, "original", b"required\n");
    let blob = src.lookup_path_shallow(&p_tree, b"original").unwrap().unwrap().oid;
    let p = commit(&src, p_tree, None, 1_000, "root");
    let x = commit(&src, empty, Some(p), 1_001, "x");
    let mut merge = src.read_commit(&x).unwrap();
    merge.parents = vec![p, x];
    let m = src.write_commit(&merge).unwrap();
    let install = |ids: &[Oid]| {
        let objects: Vec<_> = ids.iter().map(|id| src.read_raw(id).unwrap()).collect();
        let pack = build_git_packfile_v2(&objects).unwrap();
        install_pack_into_git(&git(), &open_git_repo(&git_path).unwrap(), &pack).unwrap();
    };
    install(&[p_tree, p, empty, x, m]);
    let local = tmp.join("local");
    {
        let (store, meta) = MetaStore::init_writer(&local, RepoConfig::default()).unwrap();
        if legacy_slab {
            // Model the durable prefix left by the old importer.
            for id in [empty, x] {
                let (kind, raw) = src.read_raw(&id).unwrap();
                store.put_object_with_oid(kind, id, &raw).unwrap();
            }
        } else {
            let result = import_from_git(&store, &meta, &git_path, &m.to_hex(), MAIN, copy, false);
            assert!(result.is_err());
            assert!(!store.has_in_slab(&x), "child durable before parent");
        }
        assert!(!store.has_in_slab(&p));
        assert!(meta.get_ref(MAIN).is_none());
        store.sync_slab().unwrap();
    }
    if legacy_slab {
        let (store, meta) = MetaStore::open_writer(&local).unwrap();
        assert!(import_from_git(&store, &meta, &git_path, &x.to_hex(), MAIN, copy, false).is_err());
        assert!(meta.get_ref(MAIN).is_none());
    }
    install(&[blob]);
    {
        let (store, meta) = MetaStore::open_writer(&local).unwrap();
        let report = import_from_git(&store, &meta, &git_path, &x.to_hex(), MAIN, copy, false).unwrap();
        assert_eq!(report.commit_oid, x);
    }
    fs::rename(&git_path, tmp.join("unavailable")).unwrap();
    let (store, meta) = MetaStore::open_writer(&local).unwrap();
    assert_eq!(meta.get_ref(MAIN), Some(x));
    assert_eq!(store.read_commit(&x).unwrap().parents, vec![p]);
    assert_eq!(store.read_commit(&p).unwrap().tree, p_tree);
    assert_eq!(
        store.lookup_path_shallow(&p_tree, b"original").unwrap().unwrap().oid,
        blob
    );
    assert_eq!(store.read_raw(&blob).unwrap().1, b"required\n");
}

#[test]
fn import_writes_parents_before_children_even_at_unequal_depth() {
    interrupted_import(false, true);
}

#[test]
fn import_repairs_legacy_incomplete_slab_on_retry() {
    interrupted_import(true, true);
    interrupted_import(true, false);
}

#[test]
fn import_can_still_link_an_immutable_git_base_without_copying() {
    let f = Divergence::new();
    let config = RepoConfig {
        base_git_dir: Some(f.target.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let (store, meta) = MetaStore::init_writer(&f.tmp.join("linked"), config).unwrap();
    let report = import_from_git(&store, &meta, &f.target, MAIN, MAIN, false, false).unwrap();
    assert_eq!(report.imported_objects, 0);
    assert!(report.fast_linked);
    assert_eq!(store.read_commit(&f.remote).unwrap().parents, vec![f.base]);
    assert!(!store.has_in_slab(&f.remote));
}

#[test]
fn tag_batch_failure_reports_published_branch_and_allows_retry() {
    let f = Divergence::new();
    let side = commit(&f.store, f.local_tree, Some(f.base), 1_001, "only on tagged branch");
    export_commit_to_git(
        &f.store,
        &LfsStore::open(None, None),
        &f.target,
        side,
        Some("refs/tags/side"),
        &git(),
    )
    .unwrap();
    git_ok(
        &f.target,
        &[
            "-c",
            "user.name=Graph",
            "-c",
            "user.email=test@example.invalid",
            "tag",
            "-a",
            "annotated",
            "-m",
            "release",
            MAIN,
        ],
    );
    git_ok(&f.target, &["tag", "tree", &f.remote_tree.to_hex()]);
    let repo = f.tmp.join("local");
    let (store, meta) = MetaStore::init_writer(&repo, RepoConfig::default()).unwrap();
    let primary = || import_from_git(&store, &meta, &f.target, MAIN, MAIN, true, false).unwrap();
    let tags = || import_requested_tags(&store, &meta, &f.target, true, MAIN);
    primary();
    let events = repo.join("meta/events.jsonl");
    let saved = repo.join("meta/saved");
    fs::rename(&events, &saved).unwrap();
    fs::create_dir(&events).unwrap();
    let error = tags().unwrap_err().to_string();
    assert!(
        error.contains("imported refs/heads/main, but tag import failed"),
        "{error}"
    );
    assert_eq!(meta.get_ref(MAIN), Some(f.remote));
    assert_eq!(meta.get_ref("refs/tags/side"), None);
    assert_eq!(meta.get_ref("refs/tags/annotated"), None);
    fs::remove_dir(&events).unwrap();
    fs::rename(&saved, &events).unwrap();
    primary();
    assert_eq!(tags().unwrap(), 2);
    assert_eq!(tags().unwrap(), 0);
    let reopened = MetaStore::open_readonly(&repo).unwrap();
    assert_eq!(reopened.get_ref("refs/tags/side"), Some(side));
    assert_eq!(reopened.get_ref("refs/tags/annotated"), Some(f.remote));
    assert_eq!(reopened.get_ref("refs/tags/tree"), None);
    assert_eq!(store.commit_tree(&side).unwrap(), f.local_tree);
    assert_eq!(
        store
            .read_raw(&store.lookup_path_shallow(&f.local_tree, b"b").unwrap().unwrap().oid)
            .unwrap()
            .1,
        b"local\n"
    );
}

#[test]
fn tag_lookup_error_is_not_a_successful_partial_batch() {
    let f = Divergence::new();
    git_ok(&f.target, &["tag", "valid", MAIN]);
    let broken = f.target.join("refs/tags/broken");
    fs::write(&broken, format!("{}\n", "7".repeat(40))).unwrap();
    let request = || import_requested_tags(&f.store, &f.meta, &f.target, true, MAIN);
    let error = request().unwrap_err().to_string();
    assert!(error.contains("tag import failed"), "{error}");
    assert!(f.meta.get_ref("refs/tags/valid").is_none());
    fs::remove_file(broken).unwrap();
    assert_eq!(request().unwrap(), 1);
    assert_eq!(f.meta.get_ref("refs/tags/valid"), Some(f.remote));
}

fn landed_change(store: &ObjectStore, id: &str, oid: Oid) -> crate::meta::Change {
    use crate::meta::{Change, ChangeRevision, ChangeStatus};
    let commit = store.read_commit(&oid).unwrap();
    Change {
        id: id.into(),
        status: ChangeStatus::Landed,
        workspace: None,
        parent_change_id: None,
        landed_oid: Some(oid),
        landed_rev: Some(1),
        revisions: vec![ChangeRevision {
            rev: 1,
            base_commit: commit.parents[0],
            commit_oid: oid,
            tree_oid: commit.tree,
            snapshot_id: None,
            changed_paths: vec![],
            message: commit.message,
            author: commit.author,
            created_at: 1_001,
        }],
    }
}

#[test]
fn rewritten_landed_changes_keep_old_revisions_across_restart_and_checkpoint() {
    use crate::meta::{ChangeEdit, ChangeStatus};
    let f = Divergence::new();
    let first = commit(&f.store, f.local_tree, Some(f.base), 1_001, "first");
    let tree = set_file(&f.store, f.local_tree, "second", b"two");
    let tip = commit(
        &f.store,
        tree,
        Some(first),
        1_002,
        "second\n\nGiv-Change-Id: unrelated\n",
    );
    for (id, oid) in [("first", first), ("second", tip), ("unrelated", f.remote)] {
        f.meta
            .upsert_change(ChangeEdit::new(landed_change(&f.store, id, oid)))
            .unwrap();
    }
    let mut draft = landed_change(&f.store, "draft", first);
    draft.status = ChangeStatus::Open;
    draft.landed_oid = None;
    draft.landed_rev = None;
    f.meta.upsert_change(ChangeEdit::new(draft)).unwrap();

    let new_tip = f.export(tip).unwrap().to_oid;
    let new_first = f.store.read_commit(&new_tip).unwrap().parents[0];
    assert_ne!(new_tip, tip);
    assert_ne!(new_first, first);
    let verify = || {
        let meta = MetaStore::open_readonly(&f.tmp.join("giv")).unwrap();
        assert_eq!(meta.resolve_named("@1"), Some(tip));
        assert_eq!(meta.resolve_named("@2"), Some(new_tip));
        assert_eq!(meta.resolve_named(MAIN), Some(new_tip));
        assert_eq!(meta.resolve_named("unrelated"), Some(f.remote));
        assert_eq!(meta.resolve_named("draft"), Some(first));
        for (id, before, after, parent) in [
            ("first", first, new_first, f.remote),
            ("second", tip, new_tip, new_first),
        ] {
            assert_eq!(meta.resolve_named(id), Some(after));
            let change = meta.get_change(id).unwrap();
            assert_eq!(change.landed_oid, Some(after));
            assert_eq!(change.landed_rev, Some(1));
            assert_eq!(change.revisions.len(), 2);
            assert_eq!(change.revisions[0].commit_oid, before);
            let revision = change.latest().unwrap();
            assert_eq!(revision.rev, 2);
            assert_eq!(revision.commit_oid, after);
            assert_eq!(revision.tree_oid, f.store.commit_tree(&after).unwrap());
            assert_eq!(revision.base_commit, parent);
        }
    };
    verify();
    export_to_git(
        &f.store,
        &f.meta,
        &LfsStore::open(None, None),
        &f.target,
        MAIN,
        MAIN,
        &git(),
    )
    .unwrap();
    f.meta.compact_meta(None, None, &Default::default()).unwrap();
    verify();
}

#[test]
fn export_rewrite_is_atomic_with_source_cas_and_journal_recovery() {
    use crate::meta::ChangeEdit;
    let f = Divergence::new();
    let old = commit(&f.store, f.local_tree, Some(f.base), 1_001, "old");
    let merged = set_file(&f.store, f.remote_tree, "b", b"local\n");
    let new = commit(&f.store, merged, Some(f.remote), 1_001, "old");
    let rewrites = HashMap::from([(
        old,
        ExportRewrite {
            base_commit: f.remote,
            commit_oid: new,
            tree_oid: merged,
        },
    )]);
    f.meta.create_ref(MAIN, old, "test", serde_json::json!({})).unwrap();
    f.meta
        .upsert_change(ChangeEdit::new(landed_change(&f.store, "change", old)))
        .unwrap();
    let path = f.tmp.join("giv/meta/events.jsonl");
    let before = fs::read(&path).unwrap();
    let publish = |expected| f.meta.publish_export_rebase(MAIN, expected, new, f.remote, &rewrites);
    assert_eq!(publish(f.base).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(f.meta.resolve_named("change"), Some(old));
    publish(old).unwrap();
    let complete = fs::read(&path).unwrap();
    let crash_dir = f.tmp.join("crash");
    fs::create_dir_all(crash_dir.join("meta")).unwrap();
    let crash_log = crash_dir.join("meta/events.jsonl");
    fs::write(&crash_log, &complete[..complete.len() - 1]).unwrap();
    let recovered = MetaStore::open(&crash_dir).unwrap();
    assert_eq!(fs::read(&crash_log).unwrap(), before);
    assert_eq!(recovered.get_ref(MAIN), Some(old));
    assert_eq!(recovered.resolve_named("change"), Some(old));
    assert_eq!(recovered.get_change("change").unwrap().revisions.len(), 1);
}
