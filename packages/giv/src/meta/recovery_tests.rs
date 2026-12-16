use super::*;

struct Repo(PathBuf);

impl Repo {
    fn create() -> (Self, MetaStore) {
        let repo = Self(std::env::temp_dir().join(format!("giv-recovery-{}", unique_suffix())));
        let meta = MetaStore::init(&repo.0, RepoConfig::default()).unwrap();
        (repo, meta)
    }

    fn log(&self, name: &str) -> PathBuf {
        self.0.join("meta").join(name)
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const OLD: &str = "refs/heads/old";
const NEW: &str = "refs/heads/new";

fn draft(id: &str) -> Change {
    Change {
        id: id.to_owned(),
        status: ChangeStatus::Open,
        workspace: Some(id.to_owned()),
        parent_change_id: None,
        landed_oid: None,
        landed_rev: None,
        revisions: Vec::new(),
    }
}

#[test]
fn stale_land_and_commit_cannot_overwrite_a_concurrent_close() {
    let (repo, meta) = Repo::create();
    let base = Oid([1; 20]);
    let next = Oid([2; 20]);
    meta.create_ref(OLD, base, "writer", serde_json::json!({})).unwrap();
    let a = meta.upsert_change(ChangeEdit::new(draft("a"))).unwrap();
    let b = meta.upsert_change(ChangeEdit::new(draft("b"))).unwrap();
    let mut close = ChangeEdit::existing(b.clone());
    close.change.status = ChangeStatus::Abandoned;
    meta.upsert_change(close).unwrap();
    let before = fs::read(repo.log("events.jsonl")).unwrap();
    let edits = [a, b.clone()].map(|ch| {
        let mut edit = ChangeEdit::existing(ch);
        edit.change.status = ChangeStatus::Landed;
        edit
    });
    assert!(meta.land(OLD, base, next, edits.into(), serde_json::json!({})).is_err());
    assert!(meta
        .commit_snapshot_and_change(None, ChangeEdit::existing(b), None, RevisionKind::Commit, None)
        .is_err());
    assert_eq!(meta.get_ref(OLD), Some(base));
    assert_eq!(meta.get_change("a").unwrap().status, ChangeStatus::Open);
    assert_eq!(meta.get_change("b").unwrap().status, ChangeStatus::Abandoned);
    assert_eq!(fs::read(repo.log("events.jsonl")).unwrap(), before);
}

#[test]
fn reparent_rechecks_the_graph_and_noop_land_rechecks_the_tip() {
    let (_repo, meta) = Repo::create();
    let a = meta.upsert_change(ChangeEdit::new(draft("a"))).unwrap();
    let b = meta.upsert_change(ChangeEdit::new(draft("b"))).unwrap();
    let mut first = ChangeEdit::existing(a);
    let mut second = ChangeEdit::existing(b.clone());
    first.change.parent_change_id = Some("b".to_owned());
    second.change.parent_change_id = Some("a".to_owned());
    meta.upsert_change(first).unwrap();
    assert!(meta.upsert_change(second).unwrap_err().to_string().contains("cycle"));
    let old = Oid([1; 20]);
    meta.create_ref(OLD, Oid([2; 20]), "other", serde_json::json!({}))
        .unwrap();
    let mut noop = ChangeEdit::existing(b);
    noop.change.status = ChangeStatus::Landed;
    assert!(meta.land(OLD, old, old, vec![noop], serde_json::json!({})).is_err());
    assert_eq!(meta.get_change("b").unwrap().status, ChangeStatus::Open);
}

#[test]
fn complete_invalid_record_never_truncates_following_history() {
    for name in ["events.jsonl", "ops.jsonl"] {
        let (repo, meta) = Repo::create();
        meta.create_ref(OLD, Oid([1; 20]), "a", serde_json::json!({})).unwrap();
        let path = repo.log(name);
        let prefix = fs::read(&path).unwrap();
        meta.create_ref(NEW, Oid([2; 20]), "a", serde_json::json!({})).unwrap();
        drop(meta);
        let mut damaged = fs::read(&path).unwrap();
        damaged.splice(prefix.len()..prefix.len(), b"{bad record}\n".iter().copied());
        fs::write(&path, &damaged).unwrap();
        for writable in [true, false] {
            let result = MetaStore::open_mode(&repo.0, !writable);
            assert!(
                matches!(result, Err(ref e) if e.kind() == io::ErrorKind::InvalidData && e.to_string().contains(name))
            );
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
    }
}

#[test]
fn failed_checkpoint_keeps_snapshot_and_sequence_for_retry() {
    let (repo, meta) = Repo::create();
    let snap = meta
        .put_snapshot(Snapshot {
            id: "saved".into(),
            base_commit: Oid([1; 20]),
            base_tree: Oid([2; 20]),
            tree_oid: None,
            changes: vec![],
            workspace: "trial".into(),
            label: None,
            created_at: 1,
        })
        .unwrap();
    let events = repo.log("events.jsonl");
    let backup = repo.log("events.saved");
    fs::rename(&events, &backup).unwrap();
    fs::create_dir(&events).unwrap();
    assert!(meta.compact_meta(Some(0), None, &Default::default()).is_err());
    fs::remove_dir(&events).unwrap();
    fs::rename(&backup, &events).unwrap();
    assert!(meta.get_snapshot(&snap.id).is_some());
    assert_eq!(fs::read_dir(repo.0.join("meta")).unwrap().count(), 1);
    assert_eq!(
        meta.compact_meta(Some(0), None, &Default::default())
            .unwrap()
            .pruned_snapshots,
        1
    );
    assert!(!meta.state.read().unwrap().snapshot_seq.contains_key(&snap.id));
    assert!(MetaStore::open_readonly(&repo.0)
        .unwrap()
        .get_snapshot(&snap.id)
        .is_none());
}

#[test]
fn peer_and_restart_never_apply_half_a_rename() {
    let (repo, primary) = Repo::create();
    let id = Oid([1; 20]);
    primary.create_ref(OLD, id, "a", serde_json::json!({})).unwrap();
    let path = repo.log("events.jsonl");
    let prefix = fs::read(&path).unwrap();
    let peer = MetaStore::open_readonly(&repo.0).unwrap();
    let receipt = Receipt {
        workspace: None,
        id: unique_suffix(),
        digest: Oid([7; 20]),
    };
    primary.rename_ref(OLD, NEW, false, "a", Some(&receipt)).unwrap();
    drop(primary);
    let complete = fs::read(&path).unwrap();
    let batch = &complete[prefix.len()..];
    // Existing readers can still decode each complete tagged event.
    for line in batch.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        serde_json::from_slice::<MetaEvent>(line).unwrap();
    }
    let first = batch.iter().position(|&b| b == b'\n').unwrap() + 1;
    assert!(first < batch.len());
    for cut in [first, batch.len() - 1] {
        fs::write(&path, &complete[..prefix.len() + cut]).unwrap();
        assert_eq!(peer.refresh().unwrap(), 0);
        assert_eq!(peer.get_ref(OLD), Some(id));
        assert_eq!(peer.get_ref(NEW), None);
        assert_eq!(peer.receipt(&None), None);
        let recovered = MetaStore::open(&repo.0).unwrap();
        assert_eq!(recovered.receipt(&None), None);
        assert_eq!(recovered.get_ref(OLD), Some(id));
        assert_eq!(recovered.get_ref(NEW), None);
        assert_eq!(fs::read(&path).unwrap(), prefix);
    }
    fs::write(&path, &complete).unwrap();
    assert_eq!(peer.refresh().unwrap(), 2);
    assert_eq!(peer.get_ref(OLD), None);
    assert_eq!(peer.get_ref(NEW), Some(id));
    assert_eq!(peer.receipt(&None), Some(receipt.clone()));
    assert_eq!(peer.refresh().unwrap(), 0);

    let recovered = MetaStore::open(&repo.0).unwrap();
    recovered
        .set_ref_cas(NEW, Some(id), Oid([2; 20]), "b", "move", serde_json::json!({}))
        .unwrap();
    recovered.compact_meta(None, None, &Default::default()).unwrap();
    drop(recovered);
    let restarted = MetaStore::open(&repo.0).unwrap();
    assert_eq!(restarted.receipt(&None), Some(receipt.clone()));
    assert_eq!(restarted.get_ref(NEW), Some(Oid([2; 20])));
    restarted.installed(&receipt);
    restarted.compact_meta(None, None, &Default::default()).unwrap();
    drop(restarted);
    assert_eq!(MetaStore::open(&repo.0).unwrap().receipt(&None), None);
}

#[test]
fn failed_peer_reload_keeps_the_previous_checkpoint() {
    let (repo, primary) = Repo::create();
    primary
        .create_ref(OLD, Oid([1; 20]), "a", serde_json::json!({}))
        .unwrap();
    let peer = MetaStore::open_readonly(&repo.0).unwrap();
    let replacement = repo.log("replacement");
    fs::write(&replacement, b"not a checkpoint\n").unwrap();
    crate::sys::atomic_replace(&replacement, &repo.log("events.jsonl")).unwrap();
    assert_eq!(peer.refresh().unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert_eq!(peer.get_ref(OLD), Some(Oid([1; 20])));
}

#[test]
fn missing_or_changed_journal_blocks_new_publications() {
    let (repo, primary) = Repo::create();
    primary
        .create_ref(OLD, Oid([1; 20]), "a", serde_json::json!({}))
        .unwrap();
    let path = repo.log("events.jsonl");
    let backup = repo.log("events.saved");
    fs::rename(&path, &backup).unwrap();
    assert!(primary
        .create_ref(NEW, Oid([2; 20]), "a", serde_json::json!({}))
        .is_err());
    assert!(!path.exists());
    fs::rename(&backup, &path).unwrap();
    let good = fs::read(&path).unwrap();
    fs::write(&path, b"torn").unwrap();
    assert!(primary.set_last_exported(Oid([3; 20])).is_err());
    assert!(primary.compact_meta(None, None, &Default::default()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"torn");
    fs::write(&path, good).unwrap();
    primary
        .create_ref(NEW, Oid([2; 20]), "a", serde_json::json!({}))
        .unwrap();
    assert_eq!(primary.refresh().unwrap(), 0);
}

#[test]
fn default_branch_rename_survives_peer_refresh_and_checkpoint_with_stale_config() {
    let (repo, primary) = Repo::create();
    let id = Oid([3; 20]);
    let old = primary.default_ref();
    primary.create_ref(&old, id, "a", serde_json::json!({})).unwrap();
    let config = repo.0.join("config.json");
    let previous = fs::read(&config).unwrap();
    let peer = MetaStore::open_readonly(&repo.0).unwrap();
    primary.rename_ref(&old, NEW, false, "a", None).unwrap();
    assert_eq!(MetaStore::read_config(&repo.0).unwrap().default_ref, NEW);
    fs::write(&config, previous).unwrap();
    for checkpoint in [false, true] {
        if checkpoint {
            primary.compact_meta(None, None, &Default::default()).unwrap();
        }
        peer.refresh().unwrap();
        let reopened = MetaStore::open_readonly(&repo.0).unwrap();
        for store in [&primary, &peer, &reopened] {
            assert_eq!(store.default_ref(), NEW);
            assert_eq!(store.main_oid(), Some(id));
            assert_eq!(store.main_rev(), 1);
            assert_eq!(store.get_ref(&old), None);
        }
    }
}
