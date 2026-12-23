//! `givd`: unified daemon serving the pack-only object store, metadata/ChangeId/stash ledger,
//! FUSE3 thin workspaces (with read-only submodules & transparent LFS), in-process 3-way merge,
//! GitLab bridge, and sub-millisecond JSON-line RPC over Unix socket.

use super::{query_ops, vcs_ops, ws_ops};
pub use super::MaintenanceConfig;

use crate::fs::{Mount, Shared};
use crate::lfs::LfsStore;
use crate::meta::{now_unix, MetaStore, SnapshotDelta};
use crate::oid::Oid;
use crate::path_index::PathIndex;
use crate::setbase;
use crate::store::{EntryKind, ObjectStore, TreePatch};
use crate::submodule::SubmoduleRegistry;
use crate::workspace::{make_dir, Paths, Workspace};
use fuser::{Config, MountOption, Session};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

const MAX_RPC_THREADS: usize = 128;
const MAX_RPC_LINE_BYTES: usize = 16 << 20;
const MAX_DIFF_FILE_BYTES: usize = 32 << 20;
const EPHEMERAL_ROOT_TTL_SECS: i64 = 3_600;
const EPHEMERAL_ROOT_MAX: usize = 4_096;

static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    let fd = SIGNAL_WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = [1u8; 1];
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

fn trigger_shutdown_fd(fd: i32) {
    if fd >= 0 {
        let b = [1u8; 1];
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

fn install_signal_handlers(wake_write_fd: i32) {
    SIGNAL_WAKE_FD.store(wake_write_fd, Ordering::Release);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_shutdown_signal as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

fn restore_default_signal_handlers() {
    SIGNAL_WAKE_FD.store(-1, Ordering::Release);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

fn canonicalize_mountpoint(mountpoint: &Path) -> io::Result<PathBuf> {
    if let Some(parent) = mountpoint.parent() {
        let parent_dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        make_dir(parent_dir, true)?;
        let canon_parent = fs::canonicalize(parent_dir)?;
        if let Some(name) = mountpoint.file_name() {
            return Ok(canon_parent.join(name));
        }
    }
    Ok(mountpoint.to_path_buf())
}

struct RpcPermit {
    sem: Arc<(Mutex<usize>, Condvar)>,
}

impl RpcPermit {
    fn acquire(sem: &Arc<(Mutex<usize>, Condvar)>) -> Self {
        let (lock, cv) = &**sem;
        let mut count = lock.lock().unwrap();
        while *count >= MAX_RPC_THREADS {
            count = cv.wait(count).unwrap();
        }
        *count += 1;
        RpcPermit { sem: sem.clone() }
    }
}

impl Drop for RpcPermit {
    fn drop(&mut self) {
        let (lock, cv) = &*self.sem;
        let mut count = lock.lock().unwrap();
        *count = count.saturating_sub(1);
        cv.notify_one();
    }
}

struct ActiveRpcGuard<'a> {
    shared: &'a Shared,
}

impl<'a> ActiveRpcGuard<'a> {
    fn enter(shared: &'a Shared, shutdown: bool) -> Option<Self> {
        // The accept loop's atomic check is only a hint. Admission and all
        // transitions to draining serialize on the counter's mutex.
        let mut count = shared.active_rpcs.0.lock().unwrap();
        if shared.shutting_down.load(Ordering::Acquire) {
            return None;
        }
        if shutdown {
            shared.shutting_down.store(true, Ordering::Release);
        }
        *count += 1;
        Some(ActiveRpcGuard { shared })
    }
}

fn close_admission(shared: &Shared) {
    let _counter = shared.active_rpcs.0.lock().unwrap();
    shared.shutting_down.store(true, Ordering::Release);
}

fn drain_rpcs(shared: &Shared) {
    let (lock, cv) = &shared.active_rpcs;
    let mut active = lock.lock().unwrap();
    while *active != 0 {
        active = cv.wait(active).unwrap();
    }
}

impl Drop for ActiveRpcGuard<'_> {
    fn drop(&mut self) {
        let (lock, cv) = &self.shared.active_rpcs;
        let mut g = lock.lock().unwrap();
        *g = g.saturating_sub(1);
        if *g == 0 {
            cv.notify_all();
        }
    }
}

fn read_line_bounded<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if buf.len() + take > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("RPC request exceeds {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        }
        if buf.len() + avail.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("RPC request exceeds {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(avail);
        let n = avail.len();
        reader.consume(n);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8 in RPC request: {e}")))
}

pub(crate) fn strip_invalid_rewritten_headers(headers: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(headers.len());
    let mut skipping = false;
    for h in headers {
        if h.starts_with(' ') {
            if !skipping {
                out.push(h);
            }
            continue;
        }
        skipping = h.starts_with("gpgsig ")
            || h.starts_with("gpgsig-sha256 ")
            || h.starts_with("mergetag ");
        if !skipping {
            out.push(h);
        }
    }
    out
}

pub(crate) fn sanitize_author(raw: &str, ts: i64) -> String {
    let clean: String = raw
        .chars()
        .filter(|&c| c != '\n' && c != '\r' && c != '\0')
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return format!("giv-agent <agent@giv.local> {ts} +0000");
    }
    if trimmed.contains('<') && trimmed.contains('>') {
        let has_tz = trimmed
            .split_whitespace()
            .last()
            .is_some_and(|t| {
                (t.starts_with('+') || t.starts_with('-'))
                    && t.len() == 5
                    && t[1..].bytes().all(|b| b.is_ascii_digit())
            });
        if has_tz {
            return trimmed.to_string();
        }
        return format!("{trimmed} {ts} +0000");
    }
    format!("{trimmed} <agent@giv.local> {ts} +0000")
}

/// Safely reads an upper working-tree file for diffing without following symlinks, blocking on FIFOs,
/// or OOMing on huge files. For symlinks, returns the raw symlink target bytes (matching Git).
pub(crate) fn read_upper_diff_bytes(path: &Path) -> io::Result<Option<(Vec<u8>, EntryKind)>> {
    let md = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if md.file_type().is_symlink() {
        let target = fs::read_link(path)?;
        return Ok(Some((target.as_os_str().as_bytes().to_vec(), EntryKind::Link)));
    }
    if !md.file_type().is_file() {
        return Ok(None);
    }
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let fmd = f.metadata()?;
    if !fmd.file_type().is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity((fmd.len() as usize).min(MAX_DIFF_FILE_BYTES));
    f.take((MAX_DIFF_FILE_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_DIFF_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file {} exceeds max diff size ({MAX_DIFF_FILE_BYTES} bytes)", path.display()),
        ));
    }
    use std::os::unix::fs::MetadataExt;
    let kind = if (fmd.mode() & 0o100) != 0 {
        EntryKind::Exec
    } else {
        EntryKind::File
    };
    Ok(Some((bytes, kind)))
}

pub(crate) fn upper_diff_kind(path: &Path) -> io::Result<Option<EntryKind>> {
    let md = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if md.file_type().is_symlink() {
        return Ok(Some(EntryKind::Link));
    }
    if !md.file_type().is_file() {
        return Ok(None);
    }
    use std::os::unix::fs::MetadataExt;
    Ok(Some(if (md.mode() & 0o100) != 0 {
        EntryKind::Exec
    } else {
        EntryKind::File
    }))
}

pub(crate) fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

pub(crate) fn req_str<'a>(v: &'a Value, key: &str) -> io::Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("{key} is required")))
}

pub(crate) fn opt_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub(crate) fn flag(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true" || s == "1",
        _ => false,
    }
}

pub(crate) fn str_list(v: &Value, key: &str) -> Option<Vec<String>> {
    v.get(key).and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect()
    })
}

pub(crate) fn ms(since: Instant) -> f64 {
    (since.elapsed().as_micros() as f64) / 1000.0
}

pub(crate) fn normalize_branch_ref(raw: &str) -> String {
    if raw.starts_with("refs/") {
        raw.to_string()
    } else {
        format!("refs/heads/{raw}")
    }
}

fn detach_mount(mountpoint: &Path) {
    for helper in ["fusermount3", "fusermount"] {
        if Command::new(helper)
            .arg("-u")
            .arg("-z")
            .arg(mountpoint)
            .status()
            .is_ok_and(|s| s.success())
        {
            return;
        }
    }
}

pub(crate) fn is_mounted(mountpoint: &Path) -> io::Result<bool> {
    let mounts = match fs::read("/proc/self/mountinfo") {
        Ok(bytes) => bytes,
        Err(error) if !cfg!(target_os = "linux") && error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let wanted = mountpoint
        .to_string_lossy()
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012");
    Ok(String::from_utf8_lossy(&mounts).lines().any(|line| {
        let (before, after) = line.split_once(" - ").unwrap_or((line, ""));
        before.split(' ').nth(4) == Some(wanted.as_str()) && after.starts_with("fuse")
    }))
}

fn is_served(mountpoint: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(mountpoint.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) == 0 }
}

fn lock_start(control: &Path) -> io::Result<fs::File> {
    if let Some(parent) = control.parent() {
        make_dir(parent, true)?;
    }
    let path = control.with_extension("lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(file);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
        return Err(err);
    }
    for _ in 0..600 {
        if UnixStream::connect(control).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("another givd already serves {}", control.display()),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("timed out waiting for lock {}", path.display()),
    ))
}

// The control socket and repository locks do not cover another socket,
// another repository or a read-only daemon using the same overlay storage.
pub(crate) fn lock_state(state: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(".giv-state.lock"))?;
    if !crate::sys::try_lock_exclusive(&file)? {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("state directory {} is already in use by another givd", state.display()),
        ));
    }
    Ok(file)
}

pub(crate) const SCRATCH_ROOT: &str = ".giv-scratch-v1";
const SCRATCH_MARKER: &str = ".giv-scratch";
const SCRATCH_VERSION: &[u8] = b"v1\n";

// Only for private scratch and retired workspaces. A copied read-only
// directory must not prevent the next daemon from opening unrelated workspaces.
pub(crate) fn remove_disposable(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
        result => return result,
    }
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        if !path.symlink_metadata()?.is_dir() {
            continue;
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    fs::remove_dir_all(dir)
}

fn sync_scratch_path(path: &Path, is_dir: bool) -> io::Result<()> {
    if is_dir {
        crate::transaction::sync_dir(path)
    } else {
        fs::File::open(path)?.sync_all()
    }
}

fn unrecognized_scratch(scratch: &Path) -> io::Error {
    bad(format!("unrecognized scratch directory {}", scratch.display()))
}

fn create_scratch(state: &Path, scratch: &Path, sync: &mut dyn FnMut(&Path, bool) -> io::Result<()>) -> io::Result<()> {
    let temporary = state.join(format!(".giv-scratch-init-{}", crate::meta::unique_suffix()));
    fs::create_dir(&temporary)?;
    let outcome = (|| -> io::Result<()> {
        let marker = temporary.join(SCRATCH_MARKER);
        {
            let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&marker)?;
            file.write_all(SCRATCH_VERSION)?;
        }
        sync(&marker, false)?;
        sync(&temporary, true)?;
        fs::rename(&temporary, scratch)?;
        sync(state, true)
    })();
    if outcome.is_err() && temporary.symlink_metadata().is_ok() {
        // Only discard our exact unpublished staging directory. If the
        // rename happened before the parent sync failed, keep the complete
        // final directory for the next startup to validate and sync.
        let _ = fs::remove_file(temporary.join(SCRATCH_MARKER));
        let _ = fs::remove_dir(&temporary);
    }
    outcome
}

fn prepare_scratch_with(state: &Path, sync: &mut dyn FnMut(&Path, bool) -> io::Result<()>) -> io::Result<()> {
    // Old versions mixed scratch and persistent workspaces in state/ws.
    // Only reclaim the private scratch namespace created by this version.
    let scratch = state.join(SCRATCH_ROOT);
    let marker = scratch.join(SCRATCH_MARKER);
    match scratch.symlink_metadata() {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(unrecognized_scratch(&scratch));
            }
            let marker_meta = match marker.symlink_metadata() {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(unrecognized_scratch(&scratch)),
                Err(error) => return Err(error),
            };
            if !marker_meta.file_type().is_file() || fs::read(&marker)? != SCRATCH_VERSION {
                return Err(unrecognized_scratch(&scratch));
            }
            // Startup may be the first observer after a power cut. Confirm
            // the complete marker path before exposing scratch workspaces.
            sync(&marker, false)?;
            sync(&scratch, true)?;
            sync(state, true)?;
            // A crashed removal may have moved a persistent workspace
            // here without syncing its old parent. Confirm both names
            // before reclaiming the retired directory and its contents.
            let workspaces = state.join("ws");
            if workspaces.try_exists()? {
                sync(&workspaces, true)?;
            }
            for item in fs::read_dir(&scratch)? {
                let item = item?;
                if item.file_type()?.is_dir() {
                    remove_disposable(&item.path())?;
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => create_scratch(state, &scratch, sync)?,
        Err(error) => return Err(error),
    }
    Ok(())
}

fn prepare_scratch(state: &Path) -> io::Result<()> {
    let mut sync = sync_scratch_path;
    prepare_scratch_with(state, &mut sync)
}

pub(crate) fn validate_ws_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
    {
        return Err(bad("workspace name must be alphanumeric/._-@ and not start with '.'"));
    }
    Ok(())
}

fn detect_late_times(state_dir: &Path) -> bool {
    if let Ok(v) = std::env::var("GIV_LATE_TIMES") {
        return v == "1" || v.eq_ignore_ascii_case("true");
    }
    let Ok(cpath) = std::ffi::CString::new(state_dir.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(cpath.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return false;
    }
    let f_type = unsafe { stat.assume_init().f_type } as u64;
    // FUSE_SUPER_MAGIC (hf3fs mounts as fuseblk/fuse) exhibits delayed mtime settling.
    f_type == 0x6573_5546
}

/// Runs `givd` in the foreground, serving both FUSE workspaces and the Unix-socket control channel.
#[allow(clippy::too_many_arguments)]
pub fn run_daemon(
    repo_dir: PathBuf,
    state_dir: PathBuf,
    control: PathBuf,
    worker_control: Option<PathBuf>,
    mountpoint: PathBuf,
    threads: usize,
    daemon_readonly: bool,
    maintenance: MaintenanceConfig,
) -> io::Result<()> {
    let _lock = lock_start(&control)?;
    let repo_dir = fs::canonicalize(&repo_dir)?;
    crate::transaction::ensure_dir(&state_dir)?;
    let state_dir = fs::canonicalize(&state_dir)?;
    let _state_lock = lock_state(&state_dir)?;
    let mountpoint = canonicalize_mountpoint(&mountpoint)?;
    let _ = fs::create_dir(&mountpoint);

    if is_mounted(&mountpoint)? {
        if is_served(&mountpoint) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is already served by another daemon", mountpoint.display()),
            ));
        }
        log::info!("detaching dead mount at {}", mountpoint.display());
        detach_mount(&mountpoint);
    }
    let mountpoint = fs::canonicalize(&mountpoint)?;

    let (store, meta) = if daemon_readonly {
        let meta = MetaStore::open_readonly(&repo_dir)?;
        let base = meta.config().base_git_dir;
        let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base.as_deref().map(Path::new))?;
        (store, meta)
    } else {
        MetaStore::open_writer(&repo_dir)?
    };
    let cfg = meta.config();
    let base_git = cfg.base_git_dir.as_deref().map(PathBuf::from);
    let submodules = SubmoduleRegistry::open(Some(&repo_dir), base_git.as_deref());
    let lfs = LfsStore::open(Some(&repo_dir), base_git.as_deref());
    let path_index = Arc::new(PathIndex::open(&repo_dir, daemon_readonly)?);
    let late_times = detect_late_times(&state_dir);
    let writeback = if daemon_readonly {
        false
    } else {
        match std::env::var("GIV_WRITEBACK").ok().as_deref() {
            Some("0" | "false" | "off") => false,
            Some("1" | "true" | "on") => true,
            _ => true,
        }
    };

    let shared = Arc::new(Shared {
        repo_dir,
        store,
        submodules,
        lfs,
        meta,
        path_index,
        state: state_dir,
        mount: mountpoint.clone(),
        control: control.clone(),
        worker_control: worker_control.clone(),
        uid: unsafe { libc::geteuid() },
        gid: unsafe { libc::getegid() },
        threads: threads.clamp(4, 128),
        table: RwLock::new(Default::default()),
        publication: RwLock::default(),
        publish_locks: std::array::from_fn(|_| Mutex::new(())),
        notifier: OnceLock::new(),
        files: Default::default(),
        paths: Arc::new(Paths::default()),
        listed: AtomicU64::new(now_unix().max(0) as u64),
        requests: Default::default(),
        write_times: Default::default(),
        fsync_times: Default::default(),
        late_times,
        writeback,
        dirty_mtime: Mutex::new(Default::default()),
        daemon_readonly,
        maintenance,
        ephemeral_roots: Mutex::new(Default::default()),
        gc_runs: AtomicU64::new(0),
        last_gc_at: AtomicU64::new(0),
        rss_trims: AtomicU64::new(0),
        shutting_down: AtomicBool::new(false),
        active_rpcs: (Mutex::new(0), Condvar::new()),
    });

    prepare_scratch(&shared.state)?;
    // A failed recovery must not expose a partial mount or start GC with
    // workspace roots missing from its reachability set.
    if !shared.daemon_readonly {
        super::remove_changes::recover(&shared.meta, &shared.state)?;
        open_all_workspaces(&shared)?;
        super::rename::recover(&shared)?;
        shared.meta.finish_workspace_recovery();
    }

    let _ = fs::remove_file(&control);
    let listener = UnixListener::bind(&control)?;
    unsafe {
        let c = std::ffi::CString::new(control.as_os_str().as_bytes()).unwrap();
        libc::chmod(c.as_ptr(), 0o600);
    }

    let worker_listener = if let Some(ref wsock) = worker_control {
        if let Some(parent) = wsock.parent() {
            make_dir(parent, true)?;
        }
        let _ = fs::remove_file(wsock);
        let wl = UnixListener::bind(wsock)?;
        unsafe {
            let c = std::ffi::CString::new(wsock.as_os_str().as_bytes()).unwrap();
            libc::chmod(c.as_ptr(), 0o600);
        }
        Some(wl)
    } else {
        None
    };

    let mut cfg_fuse = Config::default();
    cfg_fuse.mount_options = vec![
        MountOption::FSName("giv".into()),
        MountOption::Subtype("giv".into()),
        MountOption::DefaultPermissions,
    ];
    cfg_fuse.n_threads = Some(shared.threads);
    cfg_fuse.clone_fd = true;

    let mut session = Session::new(Mount(shared.clone()), &mountpoint, &cfg_fuse)?;
    let _ = shared.notifier.set(session.notifier());
    let mut unmounter = session.unmount_callable();

    // Self-pipe for async-signal-safe SIGTERM/SIGINT & RPC shutdown coordination.
    let mut pipe_fds = [-1i32; 2];
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let wake_read_fd = pipe_fds[0];
    let wake_write_fd = pipe_fds[1];
    unsafe {
        let flags = libc::fcntl(wake_write_fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(wake_write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    install_signal_handlers(wake_write_fd);

    let maint_stop = Arc::new((Mutex::new(false), Condvar::new()));
    let session_done = Arc::new(AtomicBool::new(false));

    let watcher_shared = shared.clone();
    let watcher_maint = maint_stop.clone();
    let watcher_done = session_done.clone();
    let watcher_mount = mountpoint.clone();
    let watcher_control = control.clone();
    let watcher_worker_control = worker_control.clone();
    let watcher = std::thread::spawn(move || {
        let mut buf = [0u8; 16];
        loop {
            let n = unsafe { libc::read(wake_read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
            }
            break;
        }
        restore_default_signal_handlers();
        close_admission(&watcher_shared);
        {
            let mut stopped = watcher_maint.0.lock().unwrap();
            *stopped = true;
            watcher_maint.1.notify_all();
        }
        if !watcher_done.load(Ordering::Acquire) {
            let _ = unmounter.unmount();
            for _ in 0..20 {
                if watcher_done.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if !watcher_done.load(Ordering::Acquire) {
                log::warn!("unmount busy at {}; falling back to lazy detach", watcher_mount.display());
                detach_mount(&watcher_mount);
                for _ in 0..5 {
                    if watcher_done.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            // If an external process still holds cwd/fd inside the lazily-detached mount,
            // Linux will keep `/dev/fuse` open until we exit. Drain active RPCs, seal the slab,
            // clean up sockets, and exit cleanly instead of hanging unkillably on SIGTERM.
            if !watcher_done.load(Ordering::Acquire) {
                drain_rpcs(&watcher_shared);
                if watcher_done.load(Ordering::Acquire) {
                    return;
                }
                if !watcher_shared.daemon_readonly {
                    if let Err(e) = watcher_shared.store.seal_on_shutdown() {
                        log::warn!("busy-mount seal_on_shutdown failed: {e}");
                    }
                }
                let _ = fs::remove_file(&watcher_control);
                if let Some(ref wsock) = watcher_worker_control {
                    let _ = fs::remove_file(wsock);
                }
                log::warn!(
                    "exiting givd after lazy detach at {} (external process still held open reference)",
                    watcher_mount.display()
                );
                std::process::exit(0);
            }
        }
    });

    let rpc_sem = Arc::new((Mutex::new(0usize), Condvar::new()));

    let ctrl_shared = shared.clone();
    let ctrl_sem = rpc_sem.clone();
    std::thread::spawn(move || {
        accept_loop(listener, ctrl_shared, ctrl_sem, wake_write_fd, false);
    });

    if let Some(wl) = worker_listener {
        let w_shared = shared.clone();
        let w_sem = rpc_sem.clone();
        std::thread::spawn(move || {
            accept_loop(wl, w_shared, w_sem, wake_write_fd, true);
        });
    }


    let auto_snap_secs: u64 = std::env::var("GIV_AUTO_SNAP_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    let maint_handle = if !shared.daemon_readonly
        && (maintenance.gc_interval_secs > 0 || maintenance.max_rss_mb > 0 || auto_snap_secs > 0)
    {
        let m_shared = shared.clone();
        let m_stop = maint_stop.clone();
        Some(std::thread::spawn(move || {
            run_maintenance_loop(m_shared, m_stop, auto_snap_secs)
        }))
    } else {
        None
    };

    log::info!(
        "givd ready: repo={} mount={} control={} threads={} readonly={} late_times={} gc_interval={}s",
        shared.repo_dir.display(),
        shared.mount.display(),
        shared.control.display(),
        shared.threads,
        shared.daemon_readonly,
        shared.late_times,
        shared.maintenance.gc_interval_secs
    );

    let res = session.run();
    close_admission(&shared);
    session_done.store(true, Ordering::Release);
    trigger_shutdown_fd(wake_write_fd);

    {
        let mut stopped = maint_stop.0.lock().unwrap();
        *stopped = true;
        maint_stop.1.notify_all();
    }
    if let Some(h) = maint_handle {
        let _ = h.join();
    }
    // A busy-mount fallback may already be draining. It must finish
    // before the main thread seals the store or closes its wake pipe.
    let _ = watcher.join();
    drain_rpcs(&shared);
    if !shared.daemon_readonly {
        if let Err(e) = shared.store.seal_on_shutdown() {
            log::warn!("seal_on_shutdown failed: {e}");
        }
    }
    let _ = fs::remove_file(&control);
    if let Some(ref wsock) = worker_control {
        let _ = fs::remove_file(wsock);
    }
    restore_default_signal_handlers();
    unsafe {
        libc::close(wake_write_fd);
        libc::close(wake_read_fd);
    }
    res
}

fn accept_loop(
    listener: UnixListener,
    shared: Arc<Shared>,
    rpc_sem: Arc<(Mutex<usize>, Condvar)>,
    wake_write_fd: i32,
    is_worker: bool,
) {
    loop {
        if shared.shutting_down.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if shared.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                let permit = RpcPermit::acquire(&rpc_sem);
                let sh = shared.clone();
                if let Err(e) = std::thread::Builder::new()
                    .name(if is_worker { "giv-rpc-w".into() } else { "giv-rpc".into() })
                    .spawn(move || {
                        let _permit = permit;
                        let _ = serve_conn(stream, &sh, wake_write_fd, is_worker);
                    })
                {
                    log::warn!("failed to spawn RPC handler thread: {e}");
                }
            }
            Err(e) => {
                if shared.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                let transient = matches!(
                    e.raw_os_error(),
                    Some(libc::EINTR | libc::EAGAIN | libc::EMFILE | libc::ENFILE | libc::ECONNABORTED)
                );
                if transient {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                log::warn!("accept loop terminating on error: {e}");
                break;
            }
        }
    }
}

fn open_all_workspaces(shared: &Arc<Shared>) -> io::Result<()> {
    let ws_root = shared.state.join("ws");
    crate::transaction::ensure_dir(&ws_root)?;
    let mut dirs = Vec::new();
    for e in fs::read_dir(&ws_root)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            dirs.push(e.path());
        }
    }
    let started = Instant::now();
    let count = dirs.len();
    let queue = Mutex::new(dirs);
    let pending = Mutex::new(Vec::new());
    let workers = shared.threads.min(count.max(1)).max(1);
    std::thread::scope(|scope| -> io::Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(scope.spawn(|| -> io::Result<()> {
                loop {
                    let Some(dir) = queue.lock().unwrap().pop() else { return Ok(()) };
                    let slot = shared.table.write().unwrap().alloc_slot()?;
                    let ws = Workspace::open(
                        dir.clone(),
                        slot,
                        |n, ro, human, tok| shared.marker_json(n, ro, human, tok),
                        shared.paths.clone(),
                    )
                    .map_err(|e| io::Error::new(e.kind(), format!("cannot reopen {}: {e}", dir.display())))?;
                    ws_ops::validate_operation_state(&ws)
                        .map_err(|e| io::Error::new(e.kind(), format!("cannot reopen {}: {e}", dir.display())))?;
                    let ws = Arc::new(ws);
                    if let Some(intent) = setbase::recovery_plan(shared, &ws)
                        .map_err(|e| io::Error::new(e.kind(), format!("cannot reopen {}: {e}", dir.display())))?
                    {
                        pending.lock().unwrap().push((ws.clone(), intent));
                    }
                    let mut tbl = shared.table.write().unwrap();
                    tbl.by_name.insert(ws.name.clone(), slot);
                    tbl.by_token.insert(ws.token.clone(), slot);
                    tbl.by_slot.insert(slot, ws);
                }
            }));
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| io::Error::other("workspace recovery thread panicked"))??;
        }
        Ok(())
    })?;
    for (ws, intent) in pending.into_inner().unwrap() {
        setbase::recover_base(shared, &ws, intent)?;
    }
    for ws in shared.table.read().unwrap().by_slot.values() {
        ws.sync_state()?;
        ws.cleanup_state_temps()?;
    }
    log::info!("reopened {count} workspaces in {:.1} ms", ms(started));
    Ok(())
}

/// Enforces strict least-privilege authorization on the worker control socket:
/// - Only workspace-scoped / read-only / obs ops are permitted (never admin/daemon ops).
/// - Requests must present a valid per-workspace capability `token` from `.giv-ws`.
/// - Any `name` or `workspace` parameter MUST match the workspace bound to that token.
fn authorize_worker(shared: &Shared, op: &str, req: &Value) -> io::Result<()> {
    let allowed = matches!(
        op,
        "ws_status"
            | "ws_snap"
            | "ws_commit"
            | "ws_commit_captured"
            | "ls_files"
            | "diff"
            | "log"
            | "blame"
            | "describe"
            | "show_path"
            | "cat_file"
            | "ls_tree"
            | "merge_base"
            | "rev_list"
            | "check_ignore"
            | "resolve_rev"
            | "refs"
            | "stat"
            | "snap_get"
            | "change_show"
            | "change_diff"
            | "obs_record"
            | "obs_query"
    );
    if !allowed {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            match op {
                "ws_stage" => {
                    "giv add is unavailable in agent workspaces. Use `giv commit -m <message>` (self-staging)"
                        .to_string()
                }
                "ws_sync" => {
                    "Only the workflow can synchronize an agent workspace. Submit or claim through the workflow."
                        .to_string()
                }
                _ => format!("op `{op}` is restricted to admin control socket"),
            },
        ));
    }
    let tok = opt_str(req, "token").filter(|s| !s.is_empty()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "worker control socket requires a valid workspace capability token",
        )
    })?;
    let authed_ws = {
        let tbl = shared.table.read().unwrap();
        tbl.by_token
            .get(tok)
            .and_then(|slot| tbl.by_slot.get(slot))
            .map(|w| w.name.clone())
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid or expired workspace capability token",
        )
    })?;
    for key in ["name", "workspace"] {
        if let Some(target_ws) = opt_str(req, key) {
            if target_ws != authed_ws {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("capability token for workspace `{authed_ws}` cannot access workspace `{target_ws}`"),
                ));
            }
        }
    }
    Ok(())
}

fn serve_conn(stream: UnixStream, shared: &Arc<Shared>, wake_write_fd: i32, is_worker: bool) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let reader = BufReader::new(stream.try_clone()?);
    serve_lines(reader, stream, shared, wake_write_fd, is_worker)
}

fn serve_lines(
    mut reader: impl BufRead,
    mut stream: impl Write,
    shared: &Arc<Shared>,
    wake_write_fd: i32,
    is_worker: bool,
) -> io::Result<()> {
    loop {
        let Some(line) = read_line_bounded(&mut reader, MAX_RPC_LINE_BYTES)? else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let active;
        let reply = match serde_json::from_str::<Value>(trimmed) {
            Ok(req) => {
                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                let shutdown = op == "shutdown" && !is_worker;
                active = ActiveRpcGuard::enter(shared, shutdown);
                if active.is_none() {
                    json!({ "ok": false, "error": "givd is shutting down" })
                } else if shutdown {
                    trigger_shutdown_fd(wake_write_fd);
                    stream.write_all(b"{\"ok\":true}\n")?;
                    return stream.flush();
                } else if op == "shutdown" {
                    json!({ "ok": false, "error": "op `shutdown` is restricted to admin control socket" })
                } else {
                    let auth = if is_worker {
                        authorize_worker(shared, op, &req)
                    } else {
                        Ok(())
                    };
                    match auth.and_then(|()| handle_op(shared, op, &req, is_worker)) {
                        Ok(mut v) => {
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("ok".into(), Value::Bool(true));
                            }
                            v
                        }
                        Err(e) => {
                            let mut response = json!({ "ok": false, "error": e.to_string() });
                            if super::is_reference_error(&e) {
                                response["error_code"] = json!("invalid_reference");
                            }
                            response
                        }
                    }
                }
            }
            Err(e) => json!({ "ok": false, "error": format!("invalid json: {e}") }),
        };
        let mut out = reply.to_string();
        out.push('\n');
        stream.write_all(out.as_bytes())?;
        stream.flush()?;
    }
    Ok(())
}

pub(crate) fn find_ws(shared: &Shared, name: &str) -> io::Result<Arc<Workspace>> {
    let tbl = shared.table.read().unwrap();
    tbl.by_name
        .get(name)
        .and_then(|s| tbl.by_slot.get(s))
        .cloned()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no workspace `{name}`")))
}

/// Resolves a revision spec (`HEAD`, `HEAD^`, `HEAD~3`, `<rev>^{tree}`, `@<num>`, ref, change_id,
/// snapshot_id, full/short SHA) to an `Oid`.
pub(crate) fn resolve_rev_spec(shared: &Shared, ws_name: Option<&str>, spec: &str) -> io::Result<Oid> {
    let spec = spec.trim();
    if let Some(base_spec) = spec.strip_suffix("^{tree}") {
        let oid = resolve_rev_spec(shared, ws_name, base_spec)?;
        return shared.store.commit_tree(&oid);
    }
    if let Some(base_spec) = spec.strip_suffix("^{commit}") {
        return resolve_rev_spec(shared, ws_name, base_spec);
    }

    if let Some(pos) = spec.find(|c| c == '^' || c == '~') {
        let mut cur = resolve_rev_spec(shared, ws_name, &spec[..pos])?;
        let mut rest = &spec[pos..];
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix('^') {
                let digits_end = after
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(after.len());
                let idx: usize = if digits_end == 0 {
                    1
                } else {
                    after[..digits_end].parse().unwrap_or(1)
                };
                if idx > 0 {
                    let c = shared.store.read_commit(&cur)?;
                    cur = *c.parents.get(idx - 1).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("commit {} has no parent #{idx}", cur.short(12)),
                        )
                    })?;
                }
                rest = &after[digits_end..];
            } else if let Some(after) = rest.strip_prefix('~') {
                let digits_end = after
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(after.len());
                let steps: usize = if digits_end == 0 {
                    1
                } else {
                    after[..digits_end].parse().unwrap_or(1)
                };
                for _ in 0..steps {
                    let c = shared.store.read_commit(&cur)?;
                    cur = *c.parents.first().ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("commit {} has no parent", cur.short(12)),
                        )
                    })?;
                }
                rest = &after[digits_end..];
            } else {
                return Err(bad(format!("unsupported revision syntax: {spec}")));
            }
        }
        return Ok(cur);
    }

    if spec == "HEAD" || spec == "@" {
        if let Some(wn) = ws_name {
            let ws = find_ws(shared, wn)?;
            let base = ws.view.read().unwrap().base;
            return Ok(base);
        }
        return shared
            .meta
            .main_oid()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HEAD/main is not set"));
    }

    if let Some(oid) = shared.meta.resolve_named(spec) {
        // A closed change may still name a collected draft. Even a cached
        // commit or tree cannot make that OID safe to publish again.
        shared.store.object_header(&oid)?;
        return Ok(oid);
    }
    if let Some(snap) = shared.meta.get_snapshot(spec) {
        return ensure_snapshot_tree(shared, &snap);
    }
    if let Some(oid) = shared.store.resolve_oid_prefix(spec)? {
        return Ok(oid);
    }
    Err(io::Error::new(io::ErrorKind::NotFound, format!("unknown revision `{spec}`")))
}

pub(crate) fn ensure_snapshot_tree(shared: &Shared, snap: &crate::meta::Snapshot) -> io::Result<Oid> {
    if let Some(t) = snap.tree_oid {
        return Ok(t);
    }
    let _tx = shared.store.begin_write_tx();
    let mut patches = Vec::with_capacity(snap.changes.len());
    for d in &snap.changes {
        match d {
            SnapshotDelta::Set {
                path,
                executable,
                symlink,
                oid,
                size,
            } => patches.push(TreePatch::Set {
                path: path.as_bytes().to_vec(),
                kind: if *symlink {
                    EntryKind::Link
                } else if *executable {
                    EntryKind::Exec
                } else {
                    EntryKind::File
                },
                oid: *oid,
                size: *size,
            }),
            SnapshotDelta::Delete { path } => patches.push(TreePatch::Delete {
                path: path.as_bytes().to_vec(),
            }),
        }
    }
    let tree_oid = shared.store.patch_tree(snap.base_tree, &patches)?;
    shared.store.sync_slab()?;
    shared.meta.set_snapshot_tree(&snap.id, tree_oid)?;
    Ok(tree_oid)
}

fn handle_op(shared: &Arc<Shared>, op: &str, req: &Value, is_worker: bool) -> io::Result<Value> {
    // Both wire versions share the same read-only checks, locking and verified implementation.
    let op = match op {
        "export_git_v2" => "export_git",
        "sync_remote_v2" => "sync_remote",
        other => other,
    };
    let writes_repo = matches!(
        op,
        "ws_snap"
            | "ws_commit"
            | "ws_commit_captured"
            | "share_push"
            | "share_pull"
            | "ws_stage"
            | "git_stage"
            | "ws_unstage"
            | "ws_restore"
            | "git_restore"
            | "ws_reset"
            | "ws_merge"
            | "ws_cherry_pick"
            | "ws_rebase"
            | "ws_revert"
            | "ws_clean"
            | "git_clean"
            | "clean_with_excludes"
            | "ws_resolve"
            | "ws_stash_push"
            | "git_stash_push"
            | "ws_stash_apply"
            | "ws_stash_drop"
            | "ws_rewind"
            | "merge_tree"
            | "graft"
            | "land"
            | "revert"
            | "ref_set"
            | "ref_create"
            | "ref_del"
            | "branch_delete"
            | "ref_rename"
            | "import_git"
            | "export_git"
            | "git_push_head"
            | "sync_remote"
            | "compact"
            | "undo"
            | "change_close"
            | "change_reparent"
            | "stack_sync"
    );
    if shared.daemon_readonly && writes_repo {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("op `{op}` is disabled on a --readonly givd instance"),
        ));
    }
    // A publisher can make an object visible in several steps, e.g. snapshot
    // then stash, or ref then workspace. Take this before any per-workspace locks.
    // Materialization can nest a snapshot-tree transaction inside its own
    // transaction. Exclude a GC writer queuing between the two read locks.
    let publishes = writes_repo
        || matches!(
            op,
            "ws_create" | "ws_clone" | "ws_remove" | "ws_sync" | "snap_mount" | "snap_materialize"
        );
    let deletes_ref = matches!(op, "ref_del" | "branch_delete");
    let publication = (publishes && !deletes_ref && !matches!(op, "compact" | "ref_rename")).then(|| {
        #[cfg(test)]
        publication_tests::before_publish(shared);
        shared.publication.read().unwrap()
    });
    let deletion = deletes_ref.then(|| shared.publication.write().unwrap());
    if publishes {
        shared.meta.check_checkpoint()?;
    } else if !matches!(op, "stat" | "shutdown") {
        shared.meta.check_view()?;
    }
    if publication.as_ref().is_some_and(|guard| guard.rename_pending)
        || deletion.as_ref().is_some_and(|guard| guard.rename_pending)
    {
        return Err(io::Error::other(
            "branch rename incomplete; restart givd before writing",
        ));
    }
    match op {
        // Workspace & human interactive operations
        "git_write_version" => Ok(json!({ "version": 1 })),
        "ws_create" => ws_ops::op_ws_create(shared, req),
        "ws_clone" => ws_ops::op_ws_clone(shared, req),
        "ws_remove" => ws_ops::op_ws_remove(shared, req),
        "ws_list" => ws_ops::op_ws_list(shared),
        "ws_sync" => ws_ops::op_ws_sync(shared, req),
        "ws_status" => ws_ops::op_ws_status(shared, req),
        "ws_snap" => ws_ops::op_ws_snap(shared, req),
        "ws_commit" | "ws_commit_captured" => ws_ops::op_ws_commit(shared, req),
        "share_push" | "share_pull" => super::share::exchange(shared, req, op == "share_push"),
        "ws_stage" | "git_stage" => ws_ops::op_ws_stage(shared, req),
        "ws_unstage" => ws_ops::op_ws_unstage(shared, req),
        "ws_restore" | "git_restore" => ws_ops::op_ws_restore(shared, req),
        "ws_reset" => ws_ops::op_ws_reset(shared, req),
        "ws_merge" => ws_ops::op_ws_merge(shared, req),
        "ws_cherry_pick" => ws_ops::op_ws_cherry_pick(shared, req),
        "ws_rebase" => ws_ops::op_ws_rebase(shared, req),
        "ws_revert" => ws_ops::op_ws_revert(shared, req),
        "ws_clean" | "git_clean" | "clean_with_excludes" => ws_ops::op_ws_clean(shared, req),
        "ws_resolve" => ws_ops::op_ws_resolve(shared, req),
        "ws_stash_push" | "git_stash_push" => ws_ops::op_ws_stash_push(shared, req),
        "ws_stash_list" => ws_ops::op_ws_stash_list(shared, req),
        "ws_stash_apply" => ws_ops::op_ws_stash_apply(shared, req),
        "ws_stash_drop" => ws_ops::op_ws_stash_drop(shared, req),
        "ws_sparse" => ws_ops::op_ws_sparse(shared, req),
        "ws_history" => ws_ops::op_ws_history(shared, req),
        "ws_rewind" => ws_ops::op_ws_rewind(shared, req),
        "ws_trace" => ws_ops::op_ws_trace(shared, req),
        "snap_mount" => ws_ops::op_snap_mount(shared, req),
        "snap_get" => ws_ops::op_snap_get(shared, req),
        "snap_list" => ws_ops::op_snap_list(shared),
        "snap_materialize" => ws_ops::op_snap_materialize(shared, req),

        // VCS / landing / Git bridge / GC operations
        "change_list" => vcs_ops::op_change_list(shared, req),
        "change_show" => vcs_ops::op_change_show(shared, req),
        "change_diff" => vcs_ops::op_change_diff(shared, req),
        "change_close" => vcs_ops::op_change_close(shared, req),
        "change_reparent" => vcs_ops::op_change_reparent(shared, req),
        "stack_show" => vcs_ops::op_stack_show(shared, req),
        "stack_sync" => vcs_ops::op_stack_sync(shared, req),
        "merge_tree" => vcs_ops::op_merge_tree(shared, req),
        "graft" => vcs_ops::op_graft(shared, req),
        "land" => vcs_ops::op_land(shared, req),
        "revert" => vcs_ops::op_revert(shared, req),
        "ref_set" | "ref_create" => vcs_ops::op_ref_set(shared, req),
        "ref_del" | "branch_delete" => vcs_ops::op_ref_del(shared, req),
        "ref_rename" => vcs_ops::op_ref_rename(shared, req),
        "import_git" => vcs_ops::op_import_git(shared, req),
        "export_git" => vcs_ops::op_export_git(shared, req),
        "git_push_head" => vcs_ops::op_git_push_head(shared, req),
        "sync_remote" => vcs_ops::op_sync_remote(shared, req),
        "compact" => vcs_ops::op_compact(shared, req),
        "refresh" => {
            let new_objs = shared.store.refresh()?;
            let new_events = shared.meta.refresh()?;
            let new_idx = shared.path_index.refresh().unwrap_or(0);
            Ok(json!({ "new_objects": new_objs, "new_events": new_events, "new_path_index": new_idx }))
        }
        "index_history" => {
            let rev = opt_str(req, "rev").unwrap_or("HEAD");
            let ws = opt_str(req, "workspace");
            let max_commits = req.get("limit").and_then(Value::as_u64).unwrap_or(5000) as usize;
            let tip = resolve_rev_spec(shared, ws, rev)?;
            let indexed = shared.path_index.ensure_indexed(&shared.store, &tip, max_commits)?;
            Ok(json!({ "tip": tip, "newly_indexed": indexed, "stats": shared.path_index.stats() }))
        }
        "op_log" => {
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            Ok(json!({ "ops": shared.meta.op_log(limit) }))
        }
        "undo" => {
            let op_id = req.get("op_id").and_then(Value::as_u64);
            let actor = opt_str(req, "actor").unwrap_or("cli");
            let undone = shared.meta.undo_op(&shared.store, op_id, actor)?;
            Ok(json!({ "undone": undone, "main": shared.meta.main_oid() }))
        }

        // Read-only query & observation operations
        "obs_record" => query_ops::op_obs_record(shared, req, is_worker),
        "obs_query" => query_ops::op_obs_query(shared, req),
        "resolve_rev" => query_ops::op_resolve_rev(shared, req),
        "blame" => query_ops::op_blame(shared, req),
        "describe" => query_ops::op_describe(shared, req),
        "show_path" => query_ops::op_show_path(shared, req),
        "cat_file" => query_ops::op_cat_file(shared, req),
        "ls_files" | "diff" | "log" | "rev_list" | "check_ignore" => {
            let mut response = match op {
                "ls_files" => query_ops::op_ls_files(shared, req),
                "diff" => query_ops::op_diff(shared, req),
                "log" => query_ops::op_log(shared, req),
                "check_ignore" => query_ops::op_check_ignore(shared, req),
                _ => query_ops::op_rev_list(shared, req),
            }?;
            if flag(req, "git_paths") {
                response["git_paths"] = json!(true);
                response["git_query_version"] = json!(2);
            }
            Ok(response)
        }
        "ls_tree" => query_ops::op_ls_tree(shared, req),
        "merge_base" => query_ops::op_merge_base(shared, req),
        "refs" => Ok(json!({ "refs": shared.meta.list_refs(), "main_rev": shared.meta.main_rev() })),
        "stat" => query_ops::op_stat(shared, is_worker),
        _ => Err(bad(format!("unknown op `{op}`"))),
    }
}

pub(crate) fn proc_rss_kb() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

pub(crate) fn pin_ephemeral_root(
    // The caller must already hold the root-publisher barrier before resolving
    // or reading an object that compaction could otherwise reclaim.
    _tx: &crate::store::WriteTxGuard<'_>,
    shared: &Shared,
    oid: Oid,
    is_commit: bool,
) {
    let now = now_unix();
    let mut roots = shared.ephemeral_roots.lock().unwrap();
    while roots.len() >= EPHEMERAL_ROOT_MAX {
        roots.pop_front();
    }
    roots.push_back((now, oid, is_commit));
}

pub(crate) fn live_roots(shared: &Shared) -> io::Result<crate::gc::Roots> {
    // An unsynced checkpoint can still roll back to the previous GC roots.
    shared.meta.check_checkpoint()?;
    let mut roots = crate::gc::Roots::live(shared)?;
    {
        let cutoff = now_unix().saturating_sub(EPHEMERAL_ROOT_TTL_SECS);
        let mut eph = shared.ephemeral_roots.lock().unwrap();
        eph.retain(|&(ts, _, _)| ts >= cutoff);
        for &(_, oid, is_commit) in eph.iter() {
            if is_commit {
                roots.commits.push(oid);
            } else {
                roots.trees.push(oid);
            }
        }
    }
    Ok(roots)
}

fn run_maintenance_loop(shared: Arc<Shared>, stop: Arc<(Mutex<bool>, Condvar)>, auto_snap_secs: u64) {
    let maint = shared.maintenance;
    let gc_interval = if maint.gc_interval_secs > 0 {
        maint.gc_interval_secs
    } else {
        0
    };
    let tick_secs = match (gc_interval > 0, auto_snap_secs > 0) {
        (true, true) => gc_interval.min(auto_snap_secs).max(1),
        (true, false) => gc_interval.max(1),
        (false, true) => auto_snap_secs.max(1),
        (false, false) => 30,
    };
    let interval = Duration::from_secs(tick_secs);
    let mut last_gc_tick = Instant::now();
    let mut last_snap_tick = Instant::now();
    let mut last_meta_bytes: u64 = 0;
    loop {
        {
            let guard = stop.0.lock().unwrap();
            if *guard {
                break;
            }
            let (g, _) = stop.1.wait_timeout(guard, interval).unwrap();
            if *g {
                break;
            }
        }
        // Debounced periodic auto-snapshots for dirty writable workspaces.
        let snap_due = auto_snap_secs > 0
            && last_snap_tick.elapsed() + Duration::from_millis(20) >= Duration::from_secs(auto_snap_secs);
        if snap_due {
            last_snap_tick = Instant::now();
            let now_s = now_unix().max(0) as u64;
            let workspaces: Vec<Arc<Workspace>> = shared.table.read().unwrap().by_slot.values().cloned().collect();
            for ws in workspaces {
                if ws.readonly || !ws.human {
                    continue;
                }
                let ep = ws.dirty_epoch.load(Ordering::Relaxed);
                let snapped = ws.last_snapped_epoch.load(Ordering::Relaxed);
                let last_w = ws.last_write_ts.load(Ordering::Relaxed);
                if ep != snapped && last_w > 0 && now_s.saturating_sub(last_w) >= 2 {
                    let _publication = shared.publication.read().unwrap();
                    let _ = ws_ops::take_auto_snapshot(&shared, &ws, "auto:periodic", false);
                }
            }
        }
        if gc_interval == 0 && maint.max_rss_mb == 0 {
            continue;
        }
        if gc_interval > 0
            && last_gc_tick.elapsed() + Duration::from_millis(20) < Duration::from_secs(gc_interval)
            && maint.max_rss_mb == 0
        {
            continue;
        }
        last_gc_tick = Instant::now();
        let mut did_work = false;
        let mut just_pruned_meta = false;

        if let Ok(unlinked) = shared.store.sweep_retired() {
            if unlinked > 0 {
                log::info!("maintenance: swept {unlinked} expired retired pack segment(s)");
                did_work = true;
            }
        }

        if maint.gc_interval_secs > 0 {
            let age = (maint.snapshot_ttl_secs > 0).then_some(maint.snapshot_ttl_secs);
            let keep = (maint.keep_snapshots > 0).then_some(maint.keep_snapshots);
            let ev_bytes = shared.meta.events_file_bytes();
            let pins = crate::gc::Roots::snapshot_pins(&shared);
            let pruneable = shared.meta.pruneable_snapshot_count(age, keep, &pins);
            let size_grown = maint.auto_compact_events_bytes > 0
                && ev_bytes >= maint.auto_compact_events_bytes
                && ev_bytes >= last_meta_bytes.saturating_add(maint.auto_compact_events_bytes / 2);
            if pruneable > 0 || size_grown {
                let _publication = shared.publication.write().unwrap();
                let pins = crate::gc::Roots::snapshot_pins(&shared);
                match shared.meta.compact_meta(age, keep, &pins) {
                    Ok(rep) => {
                        last_meta_bytes = rep.after_bytes;
                        if rep.pruned_snapshots > 0 {
                            just_pruned_meta = true;
                        }
                        log::info!(
                            "maintenance: meta checkpoint {} -> {} bytes, pruned {} snapshots ({} left)",
                            rep.before_bytes,
                            rep.after_bytes,
                            rep.pruned_snapshots,
                            rep.after_snapshots
                        );
                        did_work = true;
                    }
                    Err(e) => log::warn!("maintenance: meta checkpoint failed: {e}"),
                }
            }

            let seg_count = shared.store.segment_count();
            let has_uncompacted_work =
                seg_count > 2 || shared.store.active_segment_bytes() > 0 || just_pruned_meta;
            if maint.auto_compact_segments > 0 && seg_count >= maint.auto_compact_segments && has_uncompacted_work {
                match vcs_ops::compact_online(&shared, true, maint.compact_grace_secs, None) {
                    Ok((rep, _)) => {
                        log::info!(
                            "maintenance: compacted {} -> {} segments (kept {}, reclaimed {}, deferred {}, gen {})",
                            rep.before_segments,
                            rep.after_segments,
                            rep.kept_objects,
                            rep.reclaimed_objects,
                            rep.deferred_segments,
                            rep.manifest_generation
                        );
                        did_work = true;
                    }
                    Err(e) => log::warn!("maintenance: slab compact failed: {e}"),
                }
            }
        }

        if maint.max_rss_mb > 0 {
            let rss_kb = proc_rss_kb();
            if rss_kb > maint.max_rss_mb * 1024 {
                shared.store.trim_caches(0.35);
                shared.rss_trims.fetch_add(1, Ordering::Relaxed);
                log::info!(
                    "maintenance: trimmed LRU caches (VmRSS={} MiB > watermark {} MiB)",
                    rss_kb / 1024,
                    maint.max_rss_mb
                );
            }
        }

        if did_work {
            shared.gc_runs.fetch_add(1, Ordering::Relaxed);
            shared.last_gc_at.store(now_unix().max(0) as u64, Ordering::Relaxed);
        }
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

#[cfg(test)]
pub(super) mod publication_tests;

#[cfg(test)]
mod ref_tests;

#[cfg(test)]
mod scratch_tests {
    use super::*;
    use std::path::PathBuf;

    struct StateDir(PathBuf);

    impl StateDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!("giv-scratch-{label}-{}", crate::meta::unique_suffix()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for StateDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn injected() -> io::Result<()> {
        Err(io::Error::other("injected sync failure"))
    }

    #[test]
    fn scratch_creation_publishes_only_after_file_and_directory_sync() {
        let state = StateDir::new("create");
        let scratch = state.path().join(SCRATCH_ROOT);
        let marker = scratch.join(SCRATCH_MARKER);
        let first = {
            let mut calls = Vec::new();
            let mut sync = |path: &Path, is_dir: bool| {
                calls.push((path.to_path_buf(), is_dir));
                sync_scratch_path(path, is_dir)
            };
            prepare_scratch_with(state.path(), &mut sync).unwrap();
            calls
        };

        assert_eq!(fs::read(&marker).unwrap(), SCRATCH_VERSION);
        assert_eq!(first.len(), 3);
        assert!(!first[0].1 && first[0].0.ends_with(SCRATCH_MARKER));
        assert!(first[1].1 && first[1].0.starts_with(state.path()));
        assert_eq!(first[2], (state.path().to_path_buf(), true));
        assert_eq!(fs::read_dir(state.path()).unwrap().count(), 1);

        let second = {
            let mut calls = Vec::new();
            let mut sync = |path: &Path, is_dir: bool| {
                calls.push((path.to_path_buf(), is_dir));
                sync_scratch_path(path, is_dir)
            };
            prepare_scratch_with(state.path(), &mut sync).unwrap();
            calls
        };
        assert_eq!(
            second,
            vec![(marker, false), (scratch, true), (state.path().to_path_buf(), true)]
        );
    }

    #[test]
    fn failed_initial_sync_never_publishes_a_partial_scratch() {
        for fail_marker in [true, false] {
            let state = StateDir::new(if fail_marker { "fail-marker" } else { "fail-dir" });
            let scratch = state.path().join(SCRATCH_ROOT);
            let mut sync = |path: &Path, is_dir: bool| {
                let failed = if fail_marker {
                    !is_dir && path.ends_with(SCRATCH_MARKER)
                } else {
                    is_dir && path != state.path()
                };
                if failed {
                    injected()
                } else {
                    sync_scratch_path(path, is_dir)
                }
            };

            assert!(prepare_scratch_with(state.path(), &mut sync).is_err());
            assert!(!scratch.exists());
            assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn parent_sync_failure_keeps_the_complete_scratch_for_restart() {
        let state = StateDir::new("parent");
        let scratch = state.path().join(SCRATCH_ROOT);
        let marker = scratch.join(SCRATCH_MARKER);
        let mut failed = false;
        let mut sync = |path: &Path, is_dir: bool| {
            if is_dir && path == state.path() && scratch.exists() {
                failed = true;
                injected()
            } else {
                sync_scratch_path(path, is_dir)
            }
        };

        assert!(prepare_scratch_with(state.path(), &mut sync).is_err());
        assert!(failed);
        assert_eq!(fs::read(&marker).unwrap(), SCRATCH_VERSION);

        prepare_scratch(state.path()).unwrap();
        assert_eq!(fs::read(&marker).unwrap(), SCRATCH_VERSION);
    }

    #[test]
    fn existing_scratch_must_sync_before_cleanup_or_service() {
        for target in ["marker", "scratch", "state", "ws"] {
            let state = StateDir::new(target);
            let scratch = state.path().join(SCRATCH_ROOT);
            let marker = scratch.join(SCRATCH_MARKER);
            prepare_scratch(state.path()).unwrap();
            fs::create_dir(state.path().join("ws")).unwrap();
            let stale = scratch.join(".removed-stale");
            fs::create_dir(&stale).unwrap();
            fs::write(stale.join("payload"), b"stale").unwrap();
            let mut sync = |path: &Path, is_dir: bool| {
                let selected = match target {
                    "marker" => path == marker,
                    "scratch" => path == scratch,
                    "state" => path == state.path(),
                    "ws" => path == state.path().join("ws"),
                    _ => unreachable!(),
                };
                if selected {
                    injected()
                } else {
                    sync_scratch_path(path, is_dir)
                }
            };

            assert!(prepare_scratch_with(state.path(), &mut sync).is_err());
            assert_eq!(fs::read(&marker).unwrap(), SCRATCH_VERSION);
            assert_eq!(fs::read(stale.join("payload")).unwrap(), b"stale");

            prepare_scratch(state.path()).unwrap();
            assert!(!stale.exists());
        }
    }

    #[test]
    fn unknown_scratch_marker_is_rejected_without_changes() {
        for contents in [None, Some(&b""[..]), Some(&b"user-data\n"[..])] {
            let state = StateDir::new("unknown");
            let scratch = state.path().join(SCRATCH_ROOT);
            let marker = scratch.join(SCRATCH_MARKER);
            let sentinel = scratch.join("keep");
            fs::create_dir(&scratch).unwrap();
            fs::write(&sentinel, b"do not remove").unwrap();
            if let Some(contents) = contents {
                fs::write(&marker, contents).unwrap();
            }
            let marker_before = fs::read(&marker).ok();

            let error = prepare_scratch(state.path()).unwrap_err();
            assert!(error.to_string().contains("unrecognized scratch directory"));
            assert_eq!(fs::read(&sentinel).unwrap(), b"do not remove");
            assert_eq!(fs::read(&marker).ok(), marker_before);
        }
    }
}

#[cfg(test)]
mod shutdown_tests;
