use super::lifecycle_fixture::{test_shared, TempDir};
use super::ws_ops::remove_with_io;
use crate::daemon::ws_ops::op_ws_remove;
use crate::workspace::Workspace;
use serde_json::json;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

fn test_workspace(shared: &Arc<crate::fs::Shared>) -> (PathBuf, Arc<Workspace>) {
    fs::create_dir_all(shared.state.join("ws")).unwrap();
    fs::create_dir_all(shared.state.join(crate::daemon::SCRATCH_ROOT)).unwrap();
    let base = shared.store.empty_tree_oid().unwrap();
    let directory = shared.state.join("ws/w");
    let workspace = Workspace::create(
        "w".to_owned(),
        1,
        directory.clone(),
        base,
        base,
        false,
        true,
        true,
        None,
        None,
        None,
        "old-token".to_owned(),
        b"marker".to_vec(),
        shared.paths.clone(),
    )
    .unwrap();
    let workspace = Arc::new(workspace);
    let mut table = shared.table.write().unwrap();
    table.by_name.insert("w".to_owned(), 1);
    table.by_slot.insert(1, workspace.clone());
    table.by_token.insert("old-token".to_owned(), 1);
    (directory, workspace)
}

#[test]
fn persistent_removal_syncs_the_move_and_both_parents_without_abandon() {
    let tmp = TempDir::new("sync-remove");
    let shared = test_shared(&tmp.0).unwrap();
    let (directory, _) = test_workspace(&shared);
    let scratch = shared.state.join(crate::daemon::SCRATCH_ROOT);
    let retired = scratch.join(".removed-1");
    let mut calls = Vec::new();
    remove_with_io(
        &shared,
        &json!({"name": "w"}),
        |a, b| fs::rename(a, b),
        |path| {
            assert!(!directory.exists());
            assert!(retired.exists());
            calls.push(path.to_owned());
            crate::transaction::sync_dir(path)
        },
    )
    .unwrap();
    assert_eq!(calls, vec![retired, scratch, shared.state.join("ws")]);
    assert!(!directory.exists());
}

#[test]
fn failed_move_or_sync_restores_the_persistent_directory_before_retry() {
    for fail_at in 0..=3 {
        let tmp = TempDir::new("retry-remove");
        let shared = test_shared(&tmp.0).unwrap();
        let (directory, ws) = test_workspace(&shared);
        let request = json!({"name": "w"});
        let mut calls = Vec::new();
        let error = remove_with_io(
            &shared,
            &request,
            |a, b| {
                fs::rename(a, b)?;
                if fail_at == 0 && a == directory {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                Ok(())
            },
            |path| {
                calls.push(path.to_path_buf());
                if calls.len() == fail_at {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                crate::transaction::sync_dir(path)
            },
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert!(directory.join("meta.json").exists());
        assert_eq!(
            &calls[fail_at..],
            &[
                directory.clone(),
                shared.state.join("ws"),
                shared.state.join(crate::daemon::SCRATCH_ROOT)
            ]
        );
        ws.check_recovery().unwrap();
        assert!(shared.table.read().unwrap().by_name.contains_key("w"));
        op_ws_remove(&shared, &request).unwrap();
        assert!(!directory.exists());
    }
}

#[test]
fn uncertain_rollback_fences_the_registered_workspace() {
    let tmp = TempDir::new("rollback");
    let shared = test_shared(&tmp.0).unwrap();
    let (directory, ws) = test_workspace(&shared);
    let error = remove_with_io(
        &shared,
        &json!({"name":"w"}),
        |a, b| fs::rename(a, b),
        |_| Err(io::Error::from_raw_os_error(libc::EIO)),
    )
    .unwrap_err();
    assert!(error.to_string().contains("restart givd"));
    assert!(directory.exists());
    assert!(ws.recovery_required.load(Ordering::Acquire));
    assert!(ws.check_recovery().is_err());
    assert!(shared.table.read().unwrap().by_name.contains_key("w"));
    assert!(crate::gc::Roots::live(&shared).is_err());
}
