use super::MaintenanceConfig;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) fn test_shared(root: &Path) -> io::Result<std::sync::Arc<crate::fs::Shared>> {
    use crate::fs::{Files, IoTimes, Shared};
    use crate::workspace::Paths;
    use std::sync::atomic::AtomicBool;
    use std::sync::{OnceLock, RwLock};

    let repo_dir = root.join("repo");
    let state = root.join("state");
    let mount = root.join("mount");
    std::fs::create_dir_all(&repo_dir)?;
    std::fs::create_dir_all(&state)?;
    std::fs::create_dir_all(&mount)?;
    let (store, meta) = crate::meta::MetaStore::init_writer(&repo_dir, crate::meta::RepoConfig::default())?;
    let path_index = std::sync::Arc::new(crate::path_index::PathIndex::open(&repo_dir, false)?);

    Ok(std::sync::Arc::new(Shared {
        repo_dir,
        store,
        submodules: crate::submodule::SubmoduleRegistry::empty(),
        lfs: crate::lfs::LfsStore::open(None, None),
        meta,
        path_index,
        state,
        mount,
        control: root.join("control.sock"),
        worker_control: None,
        uid: unsafe { libc::geteuid() },
        gid: unsafe { libc::getegid() },
        threads: 4,
        table: RwLock::new(Default::default()),
        publication: RwLock::new(Default::default()),
        publish_locks: std::array::from_fn(|_| std::sync::Mutex::new(())),
        notifier: OnceLock::new(),
        files: Files::default(),
        paths: std::sync::Arc::new(Paths::default()),
        listed: std::sync::atomic::AtomicU64::new(0),
        requests: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
        write_times: IoTimes::default(),
        fsync_times: IoTimes::default(),
        late_times: false,
        writeback: false,
        dirty_mtime: std::sync::Mutex::new(Default::default()),
        daemon_readonly: false,
        maintenance: MaintenanceConfig::default(),
        ephemeral_roots: std::sync::Mutex::new(Default::default()),
        gc_runs: std::sync::atomic::AtomicU64::new(0),
        last_gc_at: std::sync::atomic::AtomicU64::new(0),
        rss_trims: std::sync::atomic::AtomicU64::new(0),
        shutting_down: AtomicBool::new(false),
        active_rpcs: (std::sync::Mutex::new(0), std::sync::Condvar::new()),
    }))
}

pub(super) struct TempDir(pub PathBuf);

impl TempDir {
    pub(super) fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("giv-{label}-{}", crate::meta::unique_suffix()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
