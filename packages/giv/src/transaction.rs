//! Bridge the repository event batch and a separately stored installation plan.
//! Publication is decided by the complete event batch. Filesystem installation
//! may be retried, but recovery must never publish the repository change again.
use crate::meta::{unique_suffix, MetaStore, Receipt, UncertainPublication};
use crate::oid::{ObjKind, Oid};
use crate::workspace::replace_file;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

#[derive(Serialize, Deserialize)]
struct Plan<T> {
    // Older plans have no transaction ID and retain their original recovery
    // policy. Keep the other fields at top level for GC and older readers.
    #[serde(default)]
    transaction: Option<String>,
    #[serde(flatten)]
    intent: T,
}

pub(crate) enum Decision<T> {
    Legacy(T),
    Unpublished,
    Published(T),
}

#[cfg(all(test, unix))]
thread_local! {
    static SYNC_FAILURE: std::cell::RefCell<Option<(std::path::PathBuf, usize)>> = const { std::cell::RefCell::new(None) };
}

// Fail every sync of this directory after the specified number of successful
// calls. Keep faults local to the calling test, even under parallel execution.
#[cfg(all(test, unix))]
pub(crate) fn fail_dir_sync<T>(dir: &Path, skip: usize, run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            SYNC_FAILURE.set(None);
        }
    }
    let _reset = Reset;
    SYNC_FAILURE.set(Some((dir.to_owned(), skip)));
    run()
}

// A successful rename alone does not make a journal entry durable. An
// error here can leave the new name visible, so callers must fence writes.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(all(test, unix))]
    SYNC_FAILURE.with_borrow_mut(|fault| {
        if let Some((target, skip)) = fault {
            if target == dir {
                if *skip == 0 {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                *skip -= 1;
            }
        }
        Ok(())
    })?;
    fs::File::open(dir)?
        .sync_all()
        .map_err(|e| io::Error::new(e.kind(), format!("cannot sync directory {}: {e}", dir.display())))
}

// Sync each newly created ancestor before acknowledging a child stored in it.
pub(crate) fn ensure_dir(dir: &Path) -> io::Result<()> {
    if !dir.is_dir() {
        if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_dir(parent)?;
        }
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    sync_dir(dir)?;
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        sync_dir(parent)?;
    }
    Ok(())
}

// The writer exclusively owns this temporary name. Only an error with
// the source still present proves the replacement failed. A missing or
// unreadable source means the new state may already be visible. Return
// that error separately so the caller retains both generations, updates
// its view and fences writes until recovery.
pub(crate) fn replace_publication(temp: &Path, path: &Path) -> io::Result<Option<io::Error>> {
    match crate::sys::atomic_replace(temp, path) {
        Ok(()) => Ok(None),
        Err(e) if temp.try_exists().is_ok_and(|exists| exists) => Err(e),
        Err(e) => Ok(Some(e)),
    }
}

pub(crate) fn write_record(path: &Path, data: &[u8]) -> io::Result<()> {
    replace_file(path, data, None)?;
    if let Some(dir) = path.parent() {
        sync_dir(dir)?;
    }
    Ok(())
}

pub(crate) fn prepare(path: &Path, workspace: Option<String>, intent: &impl Serialize) -> io::Result<Receipt> {
    let id = unique_suffix();
    let bytes = serde_json::to_vec(&Plan {
        transaction: Some(id.clone()),
        intent,
    })
    .map_err(io::Error::other)?;
    write_record(path, &bytes)?;
    Ok(Receipt {
        workspace,
        id,
        digest: Oid::hash_git_object(ObjKind::Blob, &bytes),
    })
}

pub(crate) fn decision<T: DeserializeOwned>(
    meta: &MetaStore,
    path: &Path,
    workspace: Option<String>,
) -> io::Result<Option<Decision<T>>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io::Error::new(e.kind(), format!("cannot read {}: {e}", path.display()))),
    };
    let plan: Plan<T> = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid {}: {e}", path.display())))?;
    let Some(id) = plan.transaction else {
        return Ok(Some(Decision::Legacy(plan.intent)));
    };
    let Some(receipt) = meta.receipt(&workspace).filter(|r| r.id == id) else {
        return Ok(Some(Decision::Unpublished));
    };
    if receipt.digest != Oid::hash_git_object(ObjKind::Blob, &bytes) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("published plan differs from its receipt: {}", path.display()),
        ));
    }
    Ok(Some(Decision::Published(plan.intent)))
}

pub(crate) fn uncertain(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<UncertainPublication>())
}

pub(crate) fn remove(path: &Path) -> io::Result<()> {
    fs::remove_file(path)?;
    if let Some(dir) = path.parent() {
        sync_dir(dir)?;
    }
    Ok(())
}
