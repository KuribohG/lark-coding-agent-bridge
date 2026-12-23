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

#[cfg(unix)]
#[test]
fn baseline_config_directory_sync_errors_preserve_git_access_on_reopen() {
    use crate::transaction::fail_dir_sync;

    let fixture = Repo(std::env::temp_dir().join(format!("giv-init-sync-{}", unique_suffix())));
    let base = fixture.0.join("base.git");
    fs::create_dir_all(&base).unwrap();
    let git = gix::init_bare(&base).unwrap();
    let data = b"only in the Git baseline";
    let oid = Oid::from_hex(&git.write_blob(data).unwrap().to_string()).unwrap();
    drop(git);
    let config = RepoConfig {
        base_git_dir: Some(base.to_string_lossy().into_owned()),
        default_ref: "refs/heads/trunk".into(),
        ..Default::default()
    };
    let repo = fixture.0.join("new.giv");
    // Fail after the config rename, before any import can publish refs.
    let result = fail_dir_sync(&repo, 1, || MetaStore::init_writer(&repo, config.clone()));
    assert!(matches!(result, Err(ref e) if e.raw_os_error() == Some(libc::EIO)));
    let path = repo.join("config.json");
    let installed = fs::read(&path).unwrap();
    assert!(!repo.join("meta/events.jsonl").exists());
    assert_eq!(
        MetaStore::open_readonly(&repo).unwrap().config().base_git_dir,
        config.base_git_dir
    );
    fail_dir_sync(&repo, 0, || {
        // A rewrite must surface the error at the publication site itself.
        assert_eq!(
            write_atomic_json(&path, &config).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        assert!(MetaStore::open_writer(&repo).is_err());
    });
    assert!(matches!(
        MetaStore::init_writer(&repo, RepoConfig::default()),
        Err(ref e) if e.kind() == io::ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read(&path).unwrap(), installed);
    let (store, meta) = MetaStore::open_writer(&repo).unwrap();
    assert_eq!(meta.config().base_git_dir, config.base_git_dir);
    assert_eq!(meta.default_ref(), config.default_ref);
    assert!(!store.has_in_slab(&oid));
    assert_eq!(store.read_raw(&oid).unwrap().1, data);
}

#[cfg(unix)]
#[test]
fn baseline_init_syncs_parent_before_publishing_config() {
    let fixture = Repo(std::env::temp_dir().join(format!("giv-init-parent-{}", unique_suffix())));
    fs::create_dir(&fixture.0).unwrap();
    let repo = fixture.0.join("new.giv");
    crate::transaction::fail_dir_sync(&fixture.0, 0, || {
        assert!(MetaStore::init_writer(&repo, RepoConfig::default()).is_err());
    });
    assert!(!repo.join("config.json").exists());
    MetaStore::init_writer(&repo, RepoConfig::default()).unwrap();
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

fn revision(n: u8) -> ChangeRevision {
    ChangeRevision {
        rev: u32::from(n),
        base_commit: Oid([n - 1; 20]),
        commit_oid: Oid([n; 20]),
        tree_oid: Oid([n; 20]),
        snapshot_id: None,
        changed_paths: vec!["f".to_owned()],
        message: format!("revision {n}"),
        author: "writer".into(),
        created_at: i64::from(n),
    }
}

#[test]
fn revisions_extend_full_records_across_refresh_and_checkpoint() {
    let (repo, meta) = Repo::create();
    let mut original = draft("a");
    original.revisions.push(revision(1));
    meta.upsert_change(ChangeEdit::new(original)).unwrap();
    meta.upsert_change(ChangeEdit::new(draft("parent"))).unwrap();
    let peer = MetaStore::open_readonly(&repo.0).unwrap();
    let path = repo.log("events.jsonl");
    let stale = meta.open_revision("a").unwrap();
    let publish = |n| {
        let mut edit = meta.open_revision("a").unwrap();
        edit.parent_change_id = Some("parent".into());
        meta.commit_snapshot_and_change(None, edit, revision(n), None, RevisionKind::Commit, None)
            .unwrap();
    };
    for n in 2..=64 {
        publish(n);
    }
    let log = fs::read_to_string(&path).unwrap();
    assert_eq!(log.matches("\"revisions\"").count(), 2);
    assert_eq!(log.matches("\"append_revision\"").count(), 63);
    assert!(meta
        .commit_snapshot_and_change(None, stale, revision(2), None, RevisionKind::Commit, None)
        .is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), log);
    assert_eq!(peer.refresh().unwrap(), 63);
    assert_eq!(peer.get_change("a").unwrap().revisions.len(), 64);
    meta.compact_meta(None, None, &Default::default()).unwrap();
    assert!(!fs::read_to_string(&path).unwrap().contains("\"append_revision\""));
    publish(65);
    peer.refresh().unwrap();
    let reopened = MetaStore::open_readonly(&repo.0).unwrap();
    for reader in [&peer, &reopened, &meta] {
        let change = reader.get_change("a").unwrap();
        assert_eq!(change.parent_change_id.as_deref(), Some("parent"));
        assert_eq!(change.revisions.len(), 65);
        for (i, r) in change.revisions.iter().enumerate() {
            assert_eq!(r.rev as usize, i + 1);
            assert_eq!(r.commit_oid, Oid([(i + 1) as u8; 20]));
        }
    }
}

#[test]
fn incomplete_or_invalid_revision_cannot_publish_a_partial_batch() {
    let (repo, meta) = Repo::create();
    let mut change = draft("a");
    change.revisions.push(revision(1));
    meta.upsert_change(ChangeEdit::new(change)).unwrap();
    let base = Oid([1; 20]);
    meta.create_ref(OLD, base, "writer", serde_json::json!({})).unwrap();
    let peer = MetaStore::open_readonly(&repo.0).unwrap();
    let path = repo.log("events.jsonl");
    let prefix = fs::read_to_string(&path).unwrap();
    let receipt = Receipt {
        workspace: Some("a".into()),
        id: unique_suffix(),
        digest: base,
    };
    let snap = Snapshot {
        id: "pending".into(),
        base_commit: base,
        base_tree: base,
        tree_oid: None,
        changes: vec![],
        workspace: "a".into(),
        label: None,
        created_at: 2,
    };
    meta.commit_snapshot_and_change(
        Some(snap),
        meta.open_revision("a").unwrap(),
        revision(2),
        Some((OLD, base)),
        RevisionKind::Commit,
        Some(&receipt),
    )
    .unwrap();
    drop(meta);
    let complete = fs::read_to_string(&path).unwrap();
    let batch = &complete[prefix.len()..];
    let check_unpublished = || {
        assert_eq!(peer.get_ref(OLD), Some(base));
        assert_eq!(peer.get_change("a").unwrap().revisions.len(), 1);
        assert!(peer.get_snapshot("pending").is_none());
        assert_eq!(peer.receipt(&receipt.workspace), None);
    };
    fs::write(&path, complete.trim_end()).unwrap();
    assert_eq!(peer.refresh().unwrap(), 0);
    check_unpublished();
    drop(MetaStore::open(&repo.0).unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), prefix);
    for broken in [
        batch.replace("\"id\":\"a\"", "\"id\":\"missing\""),
        batch.replace("\"rev\":2", "\"rev\":3"),
        batch.replace(&format!("\"previous\":\"{base}\""), "\"previous\":null"),
    ] {
        assert_ne!(broken, batch);
        let damaged = format!("{prefix}{broken}");
        fs::write(&path, &damaged).unwrap();
        assert_eq!(peer.refresh().unwrap_err().kind(), io::ErrorKind::InvalidData);
        check_unpublished();
        assert!(MetaStore::open(&repo.0).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
    }
    fs::write(&path, complete).unwrap();
    assert_eq!(peer.refresh().unwrap(), 3);
    assert_eq!(peer.get_ref(OLD), Some(Oid([2; 20])));
    assert_eq!(peer.get_change("a").unwrap().revisions.len(), 2);
    assert!(peer.get_snapshot("pending").is_some());
    assert_eq!(peer.receipt(&receipt.workspace), Some(receipt.clone()));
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
        .commit_snapshot_and_change(
            None,
            RevisionEdit::existing(&b),
            revision(1),
            None,
            RevisionKind::Commit,
            None
        )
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

#[cfg(unix)]
#[test]
fn checkpoint_directory_sync_failure_fences_publications_until_reopen() {
    let (repo, meta) = Repo::create();
    for id in ["expired", "pinned"] {
        meta.put_snapshot(Snapshot {
            id: id.into(),
            base_commit: Oid([1; 20]),
            base_tree: Oid([2; 20]),
            tree_oid: None,
            changes: vec![],
            workspace: "trial".into(),
            label: None,
            created_at: 1,
        })
        .unwrap();
    }
    let peer = MetaStore::open_readonly(&repo.0).unwrap();
    assert!(peer.get_snapshot("expired").is_some());
    let error = crate::transaction::fail_dir_sync(&repo.0.join("meta"), 0, || {
        meta.compact_meta(Some(0), None, &HashSet::from(["pinned".into()]))
    })
    .unwrap_err();
    peer.refresh().unwrap();
    let fresh = MetaStore::open_readonly(&repo.0).unwrap();
    for view in [&peer, &fresh, &meta] {
        assert!(view.get_snapshot("expired").is_none());
        assert!(view.get_snapshot("pinned").is_some());
    }
    let events = fs::read(repo.log("events.jsonl")).unwrap();
    let tree = Oid([3; 20]);
    let update = meta.set_snapshot_tree("expired", tree);
    assert!(
        meta.get_snapshot("expired").is_none(),
        "stale snapshot, tree update: {update:?}"
    );
    assert!(update.is_err());
    assert!(crate::transaction::uncertain(&error));
    assert!(meta.check_checkpoint().is_err());
    assert!(meta.refresh().is_err());
    assert_eq!(meta.state.read().unwrap().events, peer.state.read().unwrap().events);
    assert!(meta.get_snapshot("pinned").is_some());
    assert!(!meta.state.read().unwrap().snapshot_seq.contains_key("expired"));
    assert!(meta.set_snapshot_tree("pinned", tree).is_err());
    assert!(meta
        .record_op("test", "me", None, None, None, serde_json::Value::Null)
        .is_err());
    assert!(meta.compact_meta(Some(0), None, &Default::default()).is_err());
    assert_eq!(fs::read(repo.log("events.jsonl")).unwrap(), events);
    assert!(!repo.log("ops.jsonl").exists());
    drop(meta);

    crate::transaction::fail_dir_sync(&repo.0.join("meta"), 0, || {
        assert!(MetaStore::open(&repo.0).is_err());
    });
    let (_store, reopened) = MetaStore::open_writer(&repo.0).unwrap();
    assert!(reopened.get_snapshot("expired").is_none());
    assert_eq!(
        reopened.set_snapshot_tree("expired", tree).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(reopened.get_snapshot("pinned").unwrap().tree_oid, None);
    reopened.set_snapshot_tree("pinned", tree).unwrap();
    assert_eq!(peer.refresh().unwrap(), 1);
    assert_eq!(peer.get_snapshot("pinned").unwrap().tree_oid, Some(tree));
    reopened.compact_meta(None, None, &Default::default()).unwrap();
    peer.refresh().unwrap();
    let fresh = MetaStore::open_readonly(&repo.0).unwrap();
    for view in [&peer, &fresh, &reopened] {
        assert!(view.get_snapshot("expired").is_none());
        assert_eq!(view.get_snapshot("pinned").unwrap().tree_oid, Some(tree));
    }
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

#[test]
fn peer_refresh_follows_multiple_equal_length_checkpoints_of_both_logs() {
    let (repo, writer) = Repo::create();
    writer
        .create_ref(OLD, Oid([1; 20]), "a", serde_json::json!({}))
        .unwrap();
    let peer = MetaStore::open_readonly(&repo.0).unwrap();
    let mut guard = writer.state.write().unwrap();
    let state = &mut *guard;
    let mut op = state.ops.back().unwrap().clone();
    for value in 2..8 {
        let oid = Oid([value; 20]);
        let event = MetaEvent::SetRef {
            name: OLD.into(),
            oid,
            main_rev: None,
            make_default: false,
        };
        let events = format!("{}\n", journal::checkpoint_line(&event, vec![]).unwrap());
        op.after_oid = Some(oid);
        let ops = format!("{}\n", serde_json::to_string(&op).unwrap());
        // A lagging peer can miss several replacements. Once its last file
        // has been unlinked, the allocator may recycle that inode immediately.
        for _ in 0..2 {
            for (cursor, path, bytes) in [
                (&mut state.events, repo.log("events.jsonl"), events.as_bytes()),
                (&mut state.ops_log, repo.log("ops.jsonl"), ops.as_bytes()),
            ] {
                assert!(cursor.install_checkpoint(&path, bytes).unwrap().is_none());
            }
        }
        for _ in 0..2 {
            peer.refresh().unwrap();
            let view = peer.state.read().unwrap();
            assert_eq!(view.refs[OLD], oid);
            assert_eq!(view.ops.len(), 1);
            assert_eq!(view.ops.back().unwrap().after_oid, Some(oid));
        }
    }
}
