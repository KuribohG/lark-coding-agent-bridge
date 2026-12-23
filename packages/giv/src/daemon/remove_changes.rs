//! Durable intent for abandoning the changes of a workspace that is being removed.
//!
//! Removal and metadata publication are separate durability boundaries. The
//! intent is synced before the directory is retired. Recovery closes the exact
//! ChangeIds only when that original workspace is gone, so a later workspace
//! reusing the same name is never modified.

use crate::meta::{ChangeStatus, MetaStore};
use crate::workspace::{read_optional_json, WorkspaceMeta};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const PREFIX: &str = "workspace-remove-";
const SUFFIX: &str = ".json";

#[derive(Serialize, Deserialize)]
struct RemovalIntent {
    workspace: String,
    token: String,
    directory: PathBuf,
    changes: Vec<String>,
}

fn read_intent(path: &Path) -> io::Result<RemovalIntent> {
    let bytes = fs::read(path)?;
    let intent: RemovalIntent = serde_json::from_slice(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid {}: {error}", path.display()),
        )
    })?;
    super::validate_ws_name(&intent.workspace)?;
    if intent.token.is_empty()
        || !["ws", super::SCRATCH_ROOT]
            .iter()
            .any(|parent| intent.directory == Path::new(parent).join(&intent.workspace))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid workspace path in {}", path.display()),
        ));
    }
    Ok(intent)
}

pub(super) fn prepare(
    meta: &MetaStore,
    state: &Path,
    workspace: &str,
    token: &str,
    directory: &Path,
) -> io::Result<Option<PathBuf>> {
    let changes = meta.open_change_ids(workspace);
    if changes.is_empty() {
        return Ok(None);
    }
    let relative = directory.strip_prefix(state).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "workspace {} is outside daemon state {}",
                directory.display(),
                state.display()
            ),
        )
    })?;
    let path = state.join(format!("{PREFIX}{}{SUFFIX}", crate::meta::unique_suffix()));
    let intent = RemovalIntent {
        workspace: workspace.to_owned(),
        token: token.to_owned(),
        directory: relative.to_path_buf(),
        changes,
    };
    let bytes = serde_json::to_vec(&intent).map_err(io::Error::other)?;
    if let Err(error) = crate::transaction::write_record(&path, &bytes) {
        let _ = fs::remove_file(&path);
        let _ = crate::transaction::sync_dir(state);
        return Err(error);
    }
    Ok(Some(path))
}

fn original_workspace_removed(intent: &RemovalIntent, state: &Path) -> io::Result<bool> {
    let directory = state.join(&intent.directory);
    match directory.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
        Ok(md) if !md.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected workspace directory at {}", directory.display()),
            ));
        }
        Ok(_) => {}
    }
    match read_optional_json::<WorkspaceMeta>(&directory, "meta.json")? {
        Some(meta) if meta.name == intent.workspace && meta.token.is_some() => {
            Ok(meta.token.as_deref() != Some(intent.token.as_str()))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot verify workspace identity in {}", directory.display()),
        )),
    }
}

pub(super) fn abandon_removed(meta: &MetaStore, path: &Path) -> io::Result<()> {
    let intent = read_intent(path)?;
    let state = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{} has no parent", path.display())))?;
    if original_workspace_removed(&intent, state)? {
        meta.close_changes_by_ids(&intent.workspace, &intent.changes, ChangeStatus::Abandoned)?;
    }
    Ok(())
}

pub(super) fn complete(meta: &MetaStore, path: &Path) -> io::Result<()> {
    abandon_removed(meta, path)?;
    crate::transaction::remove(path)
}

pub(super) fn recover(meta: &MetaStore, state: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(state) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut journals = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(PREFIX) && name.ends_with(SUFFIX) {
            if !entry.file_type()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "workspace removal journal {} is not a regular file",
                        entry.path().display()
                    ),
                ));
            }
            journals.push(entry.path());
        }
    }
    journals.sort();
    // Confirm which persistent workspaces survived an interrupted move
    // before closing any changes or clearing the recovery intent.
    if !journals.is_empty() {
        crate::transaction::sync_dir(&state.join("ws"))?;
    }
    for journal in journals {
        complete(meta, &journal)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{Change, ChangeEdit, RepoConfig};
    use crate::oid::Oid;

    use crate::daemon::lifecycle_fixture::TempDir;

    fn add_open_change(meta: &MetaStore, id: &str, workspace: &str) {
        meta.upsert_change(ChangeEdit::new(Change {
            id: id.to_owned(),
            status: ChangeStatus::Open,
            workspace: Some(workspace.to_owned()),
            parent_change_id: None,
            landed_oid: None,
            landed_rev: None,
            revisions: Vec::new(),
        }))
        .unwrap();
    }

    #[test]
    fn recovery_closes_captured_changes_without_touching_rebuilt_workspace() {
        let tmp = TempDir::new("recover");
        let repo = tmp.0.join("repo");
        let state = tmp.0.join("state");
        let directory = state.join("ws/w");
        fs::create_dir_all(&directory).unwrap();
        let meta = MetaStore::init(&repo, RepoConfig::default()).unwrap();
        add_open_change(&meta, "chg_one", "w");
        add_open_change(&meta, "chg_two", "w");
        add_open_change(&meta, "chg_other", "other");
        let journal = prepare(&meta, &state, "w", "old-token", &directory).unwrap().unwrap();
        fs::remove_dir_all(&directory).unwrap();
        drop(meta);

        let reopened = MetaStore::open(&repo).unwrap();
        add_open_change(&reopened, "chg_new", "w");
        recover(&reopened, &state).unwrap();
        assert_eq!(reopened.get_change("chg_one").unwrap().status, ChangeStatus::Abandoned);
        assert_eq!(reopened.get_change("chg_two").unwrap().status, ChangeStatus::Abandoned);
        assert_eq!(reopened.get_change("chg_other").unwrap().status, ChangeStatus::Open);
        assert_eq!(reopened.get_change("chg_new").unwrap().status, ChangeStatus::Open);
        assert!(!journal.exists());

        drop(reopened);
        let final_meta = MetaStore::open(&repo).unwrap();
        assert_eq!(
            final_meta.get_change("chg_one").unwrap().status,
            ChangeStatus::Abandoned
        );
        assert_eq!(final_meta.get_change("chg_new").unwrap().status, ChangeStatus::Open);
    }

    #[test]
    fn recovery_distinguishes_a_rebuilt_workspace_by_its_token() {
        let tmp = TempDir::new("token");
        let repo = tmp.0.join("repo");
        let state = tmp.0.join("state");
        let directory = state.join("ws/w");
        fs::create_dir_all(&directory).unwrap();
        let meta = MetaStore::init(&repo, RepoConfig::default()).unwrap();
        add_open_change(&meta, "chg_old", "w");
        let journal = prepare(&meta, &state, "w", "old-token", &directory).unwrap().unwrap();
        fs::remove_dir_all(&directory).unwrap();
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("meta.json"),
            serde_json::to_vec(&WorkspaceMeta {
                name: "w".to_owned(),
                base: Oid::ZERO,
                root: Oid::ZERO,
                generation: 1,
                readonly: false,
                human: true,
                change_id: None,
                snapshot_id: None,
                target_ref: None,
                token: Some("new-token".to_owned()),
                upper_inventory: true,
            })
            .unwrap(),
        )
        .unwrap();
        add_open_change(&meta, "chg_new", "w");

        recover(&meta, &state).unwrap();
        assert_eq!(meta.get_change("chg_old").unwrap().status, ChangeStatus::Abandoned);
        assert_eq!(meta.get_change("chg_new").unwrap().status, ChangeStatus::Open);
        assert!(!journal.exists());
    }

    #[test]
    fn missing_workspace_identity_preserves_the_intent_and_changes() {
        let tmp = TempDir::new("no-identity");
        let repo = tmp.0.join("repo");
        let state = tmp.0.join("state");
        let directory = state.join("ws/w");
        fs::create_dir_all(&directory).unwrap();
        let meta = MetaStore::init(&repo, RepoConfig::default()).unwrap();
        add_open_change(&meta, "chg_one", "w");
        let journal = prepare(&meta, &state, "w", "old-token", &directory).unwrap().unwrap();

        assert!(recover(&meta, &state).is_err());
        assert_eq!(meta.get_change("chg_one").unwrap().status, ChangeStatus::Open);
        assert!(journal.exists());
    }

    #[test]
    fn missing_workspace_parent_cannot_prove_removal() {
        let tmp = TempDir::new("missing-parent");
        let repo = tmp.0.join("repo");
        let state = tmp.0.join("state");
        let directory = state.join("ws/w");
        fs::create_dir_all(&directory).unwrap();
        let meta = MetaStore::init(&repo, RepoConfig::default()).unwrap();
        add_open_change(&meta, "chg_one", "w");
        let journal = prepare(&meta, &state, "w", "old-token", &directory).unwrap().unwrap();
        fs::rename(state.join("ws"), state.join("displaced")).unwrap();
        assert!(recover(&meta, &state).is_err());
        assert_eq!(meta.get_change("chg_one").unwrap().status, ChangeStatus::Open);
        assert!(journal.exists());
    }

    #[test]
    fn failed_change_close_keeps_intent_and_retry_is_idempotent() {
        let tmp = TempDir::new("retry");
        let repo = tmp.0.join("repo");
        let state = tmp.0.join("state");
        let directory = state.join("ws/w");
        fs::create_dir_all(&directory).unwrap();
        let meta = MetaStore::init(&repo, RepoConfig::default()).unwrap();
        add_open_change(&meta, "chg_one", "w");
        let journal = prepare(&meta, &state, "w", "old-token", &directory).unwrap().unwrap();
        fs::remove_dir_all(&directory).unwrap();

        let events = repo.join("meta/events.jsonl");
        let saved = repo.join("meta/events.jsonl.saved");
        fs::rename(&events, &saved).unwrap();
        fs::create_dir(&events).unwrap();
        assert!(complete(&meta, &journal).is_err());
        assert!(journal.exists());
        assert_eq!(meta.get_change("chg_one").unwrap().status, ChangeStatus::Open);

        fs::remove_dir(&events).unwrap();
        fs::rename(&saved, &events).unwrap();
        complete(&meta, &journal).unwrap();
        assert!(!journal.exists());
        assert_eq!(meta.get_change("chg_one").unwrap().status, ChangeStatus::Abandoned);

        drop(meta);
        let reopened = MetaStore::open(&repo).unwrap();
        assert_eq!(reopened.get_change("chg_one").unwrap().status, ChangeStatus::Abandoned);
    }
}
