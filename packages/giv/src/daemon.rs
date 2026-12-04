//! `givd`: unified daemon serving the pack-only object store, metadata/ChangeId ledger,
//! FUSE3 thin workspaces + read-only snapshots, in-process 3-way merge/landing, GitLab bridge,
//! and sub-millisecond JSON-line RPC over Unix socket (used by bridge, `giv` CLI, and `git` shim).

use crate::fs::{MaintenanceConfig, Mount, Shared};
use crate::git_bridge;
use crate::ignore::IgnoreRules;
use crate::merge;
use crate::meta::{now_unix, Change, ChangeRevision, ChangeStatus, MetaStore, Observation, SnapshotDelta};
use crate::oid::{make_id, Oid};
use crate::setbase::{self, SyncMode, SyncOutcome};
use crate::store::{CommitObj, EntryKind, ObjectStore, TreePatch};
use crate::workspace::{generate_token, make_dir, materialize_tree, Paths, StatusKind, Workspace};
use fuser::{Config, MountOption, Session};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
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
const MAX_WORKER_OBS_META_BYTES: usize = 64 << 10;

static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);
static CHANGE_ID_SEQ: AtomicU64 = AtomicU64::new(1);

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
    fn enter(shared: &'a Shared) -> Self {
        let (lock, _) = &shared.active_rpcs;
        *lock.lock().unwrap() += 1;
        ActiveRpcGuard { shared }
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

fn strip_invalid_rewritten_headers(headers: Vec<String>) -> Vec<String> {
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

fn sanitize_author(raw: &str, ts: i64) -> String {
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
            .is_some_and(|t| (t.starts_with('+') || t.starts_with('-')) && t.len() == 5 && t[1..].bytes().all(|b| b.is_ascii_digit()));
        if has_tz {
            return trimmed.to_string();
        }
        return format!("{trimmed} {ts} +0000");
    }
    format!("{trimmed} <agent@giv.local> {ts} +0000")
}

/// Safely reads an upper working-tree file for diffing without following symlinks, blocking on FIFOs,
/// or OOMing on huge files. For symlinks, returns the raw symlink target bytes (matching Git).
fn read_upper_diff_bytes(path: &Path) -> io::Result<Option<(Vec<u8>, EntryKind)>> {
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

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn req_str<'a>(v: &'a Value, key: &str) -> io::Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("{key} is required")))
}

fn opt_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn flag(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true" || s == "1",
        _ => false,
    }
}

fn ms(since: Instant) -> f64 {
    (since.elapsed().as_micros() as f64) / 1000.0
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

fn is_mounted(mountpoint: &Path) -> bool {
    let Ok(mounts) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let wanted = mountpoint.to_string_lossy().replace(' ', "\\040");
    mounts.lines().any(|line| {
        let (before, after) = line.split_once(" - ").unwrap_or((line, ""));
        before.split(' ').nth(4) == Some(wanted.as_str()) && after.starts_with("fuse")
    })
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

fn validate_ws_name(name: &str) -> io::Result<()> {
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
    make_dir(&state_dir, true)?;
    let state_dir = fs::canonicalize(&state_dir)?;
    let mountpoint = canonicalize_mountpoint(&mountpoint)?;
    let _ = fs::create_dir(&mountpoint);

    if is_mounted(&mountpoint) {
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

    // On --readonly daemons, scrub any orphaned ephemeral scratch overlays left from a prior crash.
    if daemon_readonly {
        let ws_root = state_dir.join("ws");
        if ws_root.exists() {
            let _ = fs::remove_dir_all(&ws_root);
        }
    }

    let meta = if daemon_readonly {
        MetaStore::open_readonly(&repo_dir)?
    } else {
        MetaStore::open(&repo_dir)?
    };
    let cfg = meta.config();
    let base_git = cfg.base_git_dir.as_deref().map(PathBuf::from);
    let store = if daemon_readonly {
        ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())?
    } else {
        ObjectStore::open(&repo_dir.join("objects"), base_git.as_deref())?
    };
    let late_times = detect_late_times(&state_dir);

    let shared = Arc::new(Shared {
        repo_dir,
        store,
        meta,
        state: state_dir,
        mount: mountpoint.clone(),
        control: control.clone(),
        worker_control: worker_control.clone(),
        uid: unsafe { libc::geteuid() },
        gid: unsafe { libc::getegid() },
        threads: threads.clamp(4, 128),
        table: RwLock::new(Default::default()),
        loaded: (Mutex::new(false), Condvar::new()),
        notifier: OnceLock::new(),
        files: Default::default(),
        paths: Arc::new(Paths::default()),
        listed: AtomicU64::new(now_unix().max(0) as u64),
        requests: Default::default(),
        late_times,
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

    // Bind socket(s) BEFORE opening workspaces so callers immediately see the daemon and block on `wait_loaded`.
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

    // Watcher thread handles graceful unmount (with lazy-unmount fallback on EBUSY) when either
    // `SIGTERM`/`SIGINT` arrives or the admin `shutdown` RPC triggers `wake_write_fd`.
    let watcher_shared = shared.clone();
    let watcher_maint = maint_stop.clone();
    let watcher_done = session_done.clone();
    let watcher_mount = mountpoint.clone();
    std::thread::spawn(move || {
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
        watcher_shared.shutting_down.store(true, Ordering::Release);
        {
            let mut stopped = watcher_maint.0.lock().unwrap();
            *stopped = true;
            watcher_maint.1.notify_all();
        }
        if !watcher_done.load(Ordering::Acquire) {
            let _ = unmounter.unmount();
            // If a process holds an open cwd/fd inside the mountpoint, standard unmount returns EBUSY;
            // fall back to lazy unmount so `session.run()` exits instead of leaving a zombie daemon.
            for _ in 0..20 {
                if watcher_done.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if !watcher_done.load(Ordering::Acquire) {
                log::warn!("unmount busy at {}; falling back to lazy detach", watcher_mount.display());
                detach_mount(&watcher_mount);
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

    // Reopen persisted workspaces in parallel, finishing any interrupted syncs (primary daemon only).
    if !shared.daemon_readonly {
        open_all_workspaces(&shared)?;
    }
    shared.mark_loaded();

    // Spawn automatic background maintenance loop (expired segment sweep, meta checkpoint/TTL,
    // slab compaction with grace window, and RSS cache-watermark trimming).
    let maint_handle = if !shared.daemon_readonly && (maintenance.gc_interval_secs > 0 || maintenance.max_rss_mb > 0) {
        let m_shared = shared.clone();
        let m_stop = maint_stop.clone();
        Some(std::thread::spawn(move || run_maintenance_loop(m_shared, m_stop)))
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
    session_done.store(true, Ordering::Release);
    shared.shutting_down.store(true, Ordering::Release);

    // Stop maintenance thread and drain active RPCs BEFORE sealing the active slab segment and unlinking sockets.
    {
        let mut stopped = maint_stop.0.lock().unwrap();
        *stopped = true;
        maint_stop.1.notify_all();
    }
    if let Some(h) = maint_handle {
        let _ = h.join();
    }
    {
        let (lock, cv) = &shared.active_rpcs;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut g = lock.lock().unwrap();
        while *g > 0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                log::warn!("shutdown: {} active RPC(s) did not finish within 5s", *g);
                break;
            };
            let (ng, _) = cv.wait_timeout(g, rem).unwrap();
            g = ng;
        }
    }

    if !shared.daemon_readonly {
        if let Err(e) = shared.store.seal_on_shutdown() {
            log::warn!("seal_on_shutdown failed: {e}");
        }
    }
    let _ = fs::remove_file(&control);
    if let Some(ref wsock) = worker_control {
        let _ = fs::remove_file(wsock);
    }
    SIGNAL_WAKE_FD.store(-1, Ordering::Release);
    trigger_shutdown_fd(wake_write_fd);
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
    make_dir(&ws_root, true)?;
    let mut dirs = Vec::new();
    for e in fs::read_dir(&ws_root)? {
        let p = e?.path();
        if p.join("meta.json").exists() {
            dirs.push(p);
        }
    }
    let started = Instant::now();
    let count = dirs.len();
    let queue = Mutex::new(dirs);
    let pending = Mutex::new(Vec::new());
    let workers = shared.threads.min(count.max(1)).max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let Some(dir) = queue.lock().unwrap().pop() else { break };
                let slot = {
                    let mut tbl = shared.table.write().unwrap();
                    match tbl.alloc_slot() {
                        Ok(s) => s,
                        Err(e) => {
                            log::error!("failed to allocate slot for {}: {e}", dir.display());
                            continue;
                        }
                    }
                };
                match Workspace::open(
                    dir.clone(),
                    slot,
                    |n, ro, tok| shared.marker_json(n, ro, tok),
                    shared.paths.clone(),
                ) {
                    Ok((ws, pend)) => {
                        let ws = Arc::new(ws);
                        let mut tbl = shared.table.write().unwrap();
                        tbl.by_name.insert(ws.name.clone(), slot);
                        tbl.by_token.insert(ws.token.clone(), slot);
                        tbl.by_slot.insert(slot, ws.clone());
                        if let Some(p) = pend {
                            pending.lock().unwrap().push((ws, p));
                        }
                    }
                    Err(e) => log::error!("failed to reopen {}: {e}", dir.display()),
                }
            });
        }
    });
    for (ws, req) in pending.into_inner().unwrap() {
        let mode = opt_str(&req, "mode").and_then(SyncMode::parse).unwrap_or(SyncMode::Reset);
        if let (Some(base_s), Some(root_s)) = (opt_str(&req, "base"), opt_str(&req, "root")) {
            if let (Ok(base), Ok(root)) = (Oid::from_hex(base_s), Oid::from_hex(root_s)) {
                let _ = setbase::set_base(shared, &ws, base, root, mode, true);
            }
        }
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
            | "ls_files"
            | "diff"
            | "log"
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
            | "obs_record"
            | "obs_query"
    );
    if !allowed {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("op `{op}` is restricted to admin control socket"),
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

fn serve_conn(
    mut stream: UnixStream,
    shared: &Arc<Shared>,
    wake_write_fd: i32,
    is_worker: bool,
) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::new(stream.try_clone()?);
    loop {
        let Some(line) = read_line_bounded(&mut reader, MAX_RPC_LINE_BYTES)? else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(trimmed) {
            Ok(req) => {
                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                if op == "shutdown" {
                    if is_worker {
                        json!({ "ok": false, "error": "op `shutdown` is restricted to admin control socket" })
                    } else {
                        let resp = json!({"ok": true}).to_string();
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(b"\n");
                        let _ = stream.flush();
                        shared.shutting_down.store(true, Ordering::Release);
                        trigger_shutdown_fd(wake_write_fd);
                        return Ok(());
                    }
                } else {
                    shared.wait_loaded();
                    if shared.shutting_down.load(Ordering::Acquire) {
                        json!({ "ok": false, "error": "givd is shutting down" })
                    } else {
                        let _active = ActiveRpcGuard::enter(shared);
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
                            Err(e) => json!({ "ok": false, "error": e.to_string() }),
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

/// Sends one JSON request to a running `givd` over Unix socket and parses its JSON response.
pub fn rpc_call(control: &Path, req: &Value) -> io::Result<Value> {
    let mut stream = UnixStream::connect(control)?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
    let mut s = req.to_string();
    s.push('\n');
    stream.write_all(s.as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "givd closed socket without reply"));
    }
    let val: Value = serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = val.get("error").and_then(Value::as_str).unwrap_or("unknown givd error");
        return Err(io::Error::other(msg.to_string()));
    }
    Ok(val)
}

fn find_ws(shared: &Shared, name: &str) -> io::Result<Arc<Workspace>> {
    let tbl = shared.table.read().unwrap();
    tbl.by_name
        .get(name)
        .and_then(|s| tbl.by_slot.get(s))
        .cloned()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no workspace `{name}`")))
}

/// Resolves a revision spec (`HEAD`, `HEAD^`, `HEAD~3`, `<rev>^{tree}`, `@<num>`, ref, change_id,
/// snapshot_id, full/short SHA) to `(oid, kind_str)`.
fn resolve_rev_spec(shared: &Shared, ws_name: Option<&str>, spec: &str) -> io::Result<Oid> {
    let spec = spec.trim();
    if let Some(base_spec) = spec.strip_suffix("^{tree}") {
        let oid = resolve_rev_spec(shared, ws_name, base_spec)?;
        return shared.store.commit_tree(&oid);
    }
    if let Some(base_spec) = spec.strip_suffix("^{commit}") {
        return resolve_rev_spec(shared, ws_name, base_spec);
    }

    // Handle trailing `^` / `~N` chains.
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
                        io::Error::new(io::ErrorKind::NotFound, format!("commit {} has no parent #{idx}", cur.short(12)))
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
                        io::Error::new(io::ErrorKind::NotFound, format!("commit {} has no parent", cur.short(12)))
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
        return Ok(oid);
    }
    if let Some(snap) = shared.meta.get_snapshot(spec) {
        return Ok(ensure_snapshot_tree(shared, &snap)?);
    }
    if let Some(oid) = shared.store.resolve_oid_prefix(spec)? {
        return Ok(oid);
    }
    Err(io::Error::new(io::ErrorKind::NotFound, format!("unknown revision `{spec}`")))
}

fn ensure_snapshot_tree(shared: &Shared, snap: &crate::meta::Snapshot) -> io::Result<Oid> {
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
                oid,
                size,
            } => patches.push(TreePatch::Set {
                path: path.as_bytes().to_vec(),
                kind: if *executable { EntryKind::Exec } else { EntryKind::File },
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
    if shared.daemon_readonly
        && matches!(
            op,
            "ws_snap"
                | "ws_commit"
                | "merge_tree"
                | "graft"
                | "land"
                | "revert"
                | "ref_set"
                | "ref_del"
                | "import_git"
                | "export_git"
                | "sync_remote"
                | "compact"
                | "undo"
                | "change_close"
        )
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("op `{op}` is disabled on a --readonly givd instance"),
        ));
    }
    match op {
        "ws_create" => op_ws_create(shared, req),
        "ws_remove" => op_ws_remove(shared, req),
        "ws_list" => op_ws_list(shared),
        "ws_sync" => op_ws_sync(shared, req),
        "ws_status" => op_ws_status(shared, req),
        "ws_snap" => op_ws_snap(shared, req),
        "ws_commit" => op_ws_commit(shared, req),
        "snap_mount" => op_snap_mount(shared, req),
        "snap_get" => op_snap_get(shared, req),
        "snap_list" => op_snap_list(shared),
        "snap_materialize" => op_snap_materialize(shared, req),
        "change_list" => op_change_list(shared, req),
        "change_show" => op_change_show(shared, req),
        "change_close" => op_change_close(shared, req),
        "merge_tree" => op_merge_tree(shared, req),
        "graft" => op_graft(shared, req),
        "land" => op_land(shared, req),
        "revert" => op_revert(shared, req),
        "ref_set" => op_ref_set(shared, req),
        "ref_del" => op_ref_del(shared, req),
        "obs_record" => op_obs_record(shared, req, is_worker),
        "obs_query" => op_obs_query(shared, req),
        "resolve_rev" => op_resolve_rev(shared, req),
        "ls_files" => op_ls_files(shared, req),
        "diff" => op_diff(shared, req),
        "log" => op_log(shared, req),
        "show_path" => op_show_path(shared, req),
        "cat_file" => op_cat_file(shared, req),
        "ls_tree" => op_ls_tree(shared, req),
        "merge_base" => op_merge_base(shared, req),
        "rev_list" => op_rev_list(shared, req),
        "check_ignore" => op_check_ignore(shared, req),
        "refs" => Ok(json!({ "refs": shared.meta.list_refs(), "main_rev": shared.meta.main_rev() })),
        "import_git" => op_import_git(shared, req),
        "export_git" => op_export_git(shared, req),
        "sync_remote" => op_sync_remote(shared, req),
        "compact" => op_compact(shared, req),
        "refresh" => {
            let new_objs = shared.store.refresh()?;
            let new_events = shared.meta.refresh()?;
            Ok(json!({ "new_objects": new_objs, "new_events": new_events }))
        }
        "op_log" => {
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            Ok(json!({ "ops": shared.meta.op_log(limit) }))
        }
        "undo" => {
            let op_id = req.get("op_id").and_then(Value::as_u64);
            let actor = opt_str(req, "actor").unwrap_or("cli");
            let undone = shared.meta.undo_op(op_id, actor)?;
            Ok(json!({ "undone": undone, "main": shared.meta.main_oid() }))
        }
        "stat" => op_stat(shared, is_worker),
        _ => Err(bad(format!("unknown op `{op}`"))),
    }
}

fn op_ws_create(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    validate_ws_name(name)?;
    let scratch = flag(req, "scratch");
    if shared.daemon_readonly && !scratch && req.get("readonly") == Some(&Value::Bool(false)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot create writable workspace on a --readonly givd instance (pass scratch=true for an ephemeral local overlay)",
        ));
    }
    let readonly = if scratch {
        false
    } else {
        flag(req, "readonly") || shared.daemon_readonly
    };
    let target_ref = opt_str(req, "target_ref").map(str::to_string);
    let change_id = opt_str(req, "change_id").map(str::to_string);

    let (base_commit, root_tree, snapshot_id) = if let Some(sid) = opt_str(req, "snapshot") {
        let mut snap_opt = shared.meta.get_snapshot(sid);
        if shared.daemon_readonly && snap_opt.as_ref().is_none_or(|s| s.tree_oid.is_none()) {
            let _ = shared.meta.refresh();
            let _ = shared.store.refresh();
            snap_opt = shared.meta.get_snapshot(sid);
        }
        let snap = snap_opt
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
        let tree = if shared.daemon_readonly {
            snap.tree_oid.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("snapshot `{sid}` has no materialized tree_oid for readonly mount"),
                )
            })?
        } else {
            ensure_snapshot_tree(shared, &snap)?
        };
        (snap.base_commit, tree, Some(snap.id))
    } else {
        let base_spec = opt_str(req, "base").unwrap_or("HEAD");
        if shared.daemon_readonly {
            // Refresh before resolving so mutable refs (e.g. `main`, `HEAD`) are never stale.
            let _ = shared.meta.refresh();
            let _ = shared.store.refresh();
        }
        let base_commit = resolve_rev_spec(shared, None, base_spec)?;
        let root_tree = shared.store.commit_tree(&base_commit)?;
        (base_commit, root_tree, None)
    };

    if flag(req, "preload") {
        shared.store.load_all_trees(&root_tree, shared.threads)?;
    }

    let slot = {
        let mut tbl = shared.table.write().unwrap();
        if tbl.by_name.contains_key(name) || !tbl.pending.insert(name.to_string()) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("workspace `{name}` already exists"),
            ));
        }
        match tbl.alloc_slot() {
            Ok(s) => s,
            Err(e) => {
                tbl.pending.remove(name);
                return Err(e);
            }
        }
    };

    let dir = shared.state.join("ws").join(name);
    let token = generate_token(name, slot);
    let marker = shared.marker_json(name, readonly, &token);
    let persist = !shared.daemon_readonly;
    let made = Workspace::create(
        name.to_string(),
        slot,
        dir,
        base_commit,
        root_tree,
        readonly,
        persist,
        change_id,
        snapshot_id.clone(),
        target_ref,
        token.clone(),
        marker,
        shared.paths.clone(),
    );
    let mut tbl = shared.table.write().unwrap();
    tbl.pending.remove(name);
    let ws = Arc::new(made?);
    tbl.by_name.insert(name.to_string(), slot);
    tbl.by_token.insert(token, slot);
    tbl.by_slot.insert(slot, ws);
    drop(tbl);
    shared.changed_list();

    Ok(json!({
        "name": name,
        "path": shared.mount.join(name),
        "base": base_commit,
        "root": root_tree,
        "readonly": readonly,
        "snapshot_id": snapshot_id,
        "ms": ms(started),
    }))
}

fn op_ws_remove(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let abandon_changes = flag(req, "abandon_changes");
    let ws = {
        let mut tbl = shared.table.write().unwrap();
        if tbl.pending.contains(name) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("workspace `{name}` is currently being created or removed"),
            ));
        }
        let slot = tbl
            .by_name
            .remove(name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no workspace `{name}`")))?;
        tbl.pending.insert(name.to_string());
        let ws = tbl.by_slot.remove(&slot).unwrap();
        tbl.by_token.remove(&ws.token);
        ws
    };
    ws.gone.store(true, Ordering::Relaxed);
    {
        // Drain any in-flight FUSE op / snapshot / set_base before removing on-disk workspace directory.
        let _gate = ws.gate.write().unwrap();
        {
            let mut dirty = shared.dirty_mtime.lock().unwrap();
            dirty.retain(|id| (id >> crate::workspace::HASH_BITS) != ws.slot);
        }
        shared.files.close_slot(ws.slot);
        if ws.dir.exists() {
            let _ = fs::remove_dir_all(&ws.dir);
        }
    }
    shared.table.write().unwrap().pending.remove(name);
    if abandon_changes && !shared.daemon_readonly {
        let _ = shared.meta.close_workspace_changes(name, ChangeStatus::Abandoned);
    }
    shared.changed_list();
    if let Some(n) = shared.notifier.get() {
        let _ = n.inval_entry(fuser::INodeNo::ROOT, std::ffi::OsStr::new(name));
    }
    let roots: Vec<Oid> = shared
        .table
        .read()
        .unwrap()
        .by_slot
        .values()
        .map(|w| w.view.read().unwrap().root)
        .collect();
    shared.store.retain_trees(&roots);
    Ok(json!({ "removed": name }))
}

fn op_ws_list(shared: &Shared) -> io::Result<Value> {
    let tbl = shared.table.read().unwrap();
    let mut items = Vec::new();
    for (name, slot) in &tbl.by_name {
        if let Some(ws) = tbl.by_slot.get(slot) {
            let v = ws.view.read().unwrap();
            let (files, dirs, deleted) = v.counts();
            items.push(json!({
                "name": name,
                "path": shared.mount.join(name),
                "base": v.base,
                "root": v.root,
                "readonly": ws.readonly,
                "change_id": *ws.change_id.read().unwrap(),
                "snapshot_id": *ws.snapshot_id.read().unwrap(),
                "upper_files": files,
                "upper_dirs": dirs,
                "whiteouts": deleted,
            }));
        }
    }
    Ok(json!({ "workspaces": items }))
}

fn op_ws_sync(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let ws = find_ws(shared, name)?;
    if shared.daemon_readonly {
        let _ = shared.meta.refresh();
        let _ = shared.store.refresh();
    }
    let target_spec = opt_str(req, "target").or_else(|| opt_str(req, "base")).unwrap_or("main");
    let target_commit = resolve_rev_spec(shared, Some(name), target_spec)?;
    let new_root = shared.store.commit_tree(&target_commit)?;
    let mode = opt_str(req, "mode").and_then(SyncMode::parse).unwrap_or(SyncMode::Reset);
    let clean_untracked = flag(req, "clean_untracked");

    match setbase::set_base(shared, &ws, target_commit, new_root, mode, false)? {
        SyncOutcome::Done(rep) => {
            let cleaned = if clean_untracked && !ws.readonly {
                setbase::clean_untracked(shared, &ws)?
            } else {
                0
            };
            Ok(json!({
                "name": name,
                "base": target_commit,
                "root": new_root,
                "dropped": rep.dropped,
                "kept": rep.kept,
                "deleted": rep.deleted,
                "cleaned": cleaned,
                "invalidated": rep.told,
                "ms": rep.held.as_micros() as f64 / 1000.0,
            }))
        }
        SyncOutcome::Conflicts(paths) => Ok(json!({
            "conflicts": paths,
            "moved": false,
        })),
    }
}

fn op_ws_status(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let ws = find_ws(shared, name)?;
    let include_ignored = flag(req, "include_ignored");
    let entries = ws.status(&shared.store, include_ignored)?;
    let v = ws.view.read().unwrap();
    Ok(json!({
        "name": name,
        "base": v.base,
        "root": v.root,
        "readonly": ws.readonly,
        "change_id": *ws.change_id.read().unwrap(),
        "entries": entries,
    }))
}

fn op_ws_snap(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let ws = find_ws(shared, name)?;
    let label = opt_str(req, "label").map(str::to_string);
    let compute_tree = req.get("compute_tree").and_then(Value::as_bool).unwrap_or(true);
    let snap = ws.snapshot(&shared.store, &shared.meta, label, compute_tree)?;
    Ok(json!({
        "snapshot": snap,
        "ms": ms(started),
    }))
}

fn op_ws_commit(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let name = req_str(req, "name")?;
    let message = req_str(req, "message")?;
    let author = opt_str(req, "author").unwrap_or("giv-agent <agent@giv.local>");
    let new_change = flag(req, "new_change");
    let advance_ws = req.get("advance").and_then(Value::as_bool).unwrap_or(true);
    let ws = find_ws(shared, name)?;
    if ws.readonly {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("cannot commit from read-only workspace `{name}`"),
        ));
    }

    // Serialize commits per workspace and keep the GC write-transaction open from snapshot through
    // change publication so GC cannot reclaim freshly written commit/tree/blob objects.
    let _commit_guard = ws.commit_lock.lock().unwrap();
    let _tx = shared.store.begin_write_tx();

    // Validate explicit change_id ownership & status before creating a snapshot.
    let explicit_cid = if new_change {
        None
    } else if let Some(cid) = opt_str(req, "change_id") {
        if let Some(existing) = shared.meta.get_change(cid) {
            if existing.status != ChangeStatus::Open {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("change `{cid}` is {:?}, not open", existing.status),
                ));
            }
            if existing.workspace.as_deref() != Some(name) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("change `{cid}` belongs to another workspace"),
                ));
            }
        }
        Some(cid.to_string())
    } else {
        None
    };

    // Take an immutable snapshot with exact Git tree_oid (outer `_tx` already held).
    let snap = ws.snapshot_in_tx(&shared.store, &shared.meta, Some("commit".into()), true)?;
    let tree_oid = snap.tree_oid.unwrap();
    if snap.changes.is_empty() && !flag(req, "allow_empty") {
        return Err(bad("nothing changed in workspace to commit"));
    }

    let mk_change_id = || {
        let seq = CHANGE_ID_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        make_id(
            "chg",
            &[
                name.as_bytes(),
                tree_oid.as_bytes(),
                &nanos.to_le_bytes(),
                &seq.to_le_bytes(),
                message.as_bytes(),
            ],
        )
    };

    let change_id = if new_change {
        mk_change_id()
    } else if let Some(cid) = explicit_cid {
        cid
    } else if let Some(existing) = ws.change_id.read().unwrap().clone() {
        let open = shared
            .meta
            .get_change(&existing)
            .is_some_and(|c| c.status == ChangeStatus::Open && c.workspace.as_deref() == Some(name));
        if open {
            existing
        } else {
            mk_change_id()
        }
    } else {
        mk_change_id()
    };

    let ts = now_unix();
    let full_author = sanitize_author(author, ts);
    let mut full_msg = message.trim_end_matches('\n').to_string();
    let has_trailer = full_msg.lines().any(|l| l.starts_with("Giv-Change-Id:"));
    if !has_trailer {
        full_msg.push_str(&format!("\n\nGiv-Change-Id: {change_id}\n"));
    } else {
        full_msg.push('\n');
    }

    let commit_obj = CommitObj {
        tree: tree_oid,
        parents: vec![snap.base_commit],
        author: full_author.clone(),
        committer: full_author,
        message: full_msg,
        extra_headers: vec![],
    };
    let commit_oid = shared.store.write_commit(&commit_obj)?;
    shared.store.sync_slab()?;

    let changed_paths: Vec<String> = snap
        .changes
        .iter()
        .map(|d| match d {
            SnapshotDelta::Set { path, .. } | SnapshotDelta::Delete { path } => path.clone(),
        })
        .collect();

    let mut change = shared.meta.get_change(&change_id).unwrap_or(Change {
        id: change_id.clone(),
        status: ChangeStatus::Open,
        workspace: Some(name.to_string()),
        landed_oid: None,
        landed_rev: None,
        revisions: Vec::new(),
    });
    let next_rev = (change.revisions.len() as u32) + 1;
    change.revisions.push(ChangeRevision {
        rev: next_rev,
        base_commit: snap.base_commit,
        commit_oid,
        tree_oid,
        snapshot_id: Some(snap.id.clone()),
        changed_paths: changed_paths.clone(),
        message: message.to_string(),
        author: author.to_string(),
        created_at: ts,
    });
    shared.meta.upsert_change(change)?;
    *ws.change_id.write().unwrap() = Some(change_id.clone());

    if advance_ws {
        // Use Keep + redo=true so upper files matching `tree_oid` are dropped while any concurrent
        // edits made after `ws.snapshot()` are preserved instead of silently wiped.
        let _ = setbase::set_base(shared, &ws, commit_oid, tree_oid, SyncMode::Keep, true)?;
    } else {
        ws.save(&ws.view.read().unwrap())?;
    }

    shared.meta.record_op(
        "commit",
        name,
        None,
        Some(snap.base_commit),
        Some(commit_oid),
        json!({ "change_id": change_id, "rev": next_rev, "files": changed_paths.len() }),
    )?;

    Ok(json!({
        "change_id": change_id,
        "rev": next_rev,
        "commit_oid": commit_oid,
        "tree_oid": tree_oid,
        "snapshot_id": snap.id,
        "changed_paths": changed_paths,
        "ms": ms(started),
    }))
}

fn op_snap_mount(shared: &Arc<Shared>, req: &Value) -> io::Result<Value> {
    let sid = req_str(req, "snapshot")?;
    let scratch = flag(req, "scratch");
    let mount_name = opt_str(req, "name")
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}-{sid}", if scratch { "sc" } else { "ro" }));
    let create_req = json!({
        "name": mount_name,
        "snapshot": sid,
        "readonly": !scratch,
        "scratch": scratch,
    });
    op_ws_create(shared, &create_req)
}

fn op_snap_get(shared: &Shared, req: &Value) -> io::Result<Value> {
    let sid = req_str(req, "snapshot")?;
    let mut snap_opt = shared.meta.get_snapshot(sid);
    if snap_opt.is_none() && shared.daemon_readonly {
        let _ = shared.meta.refresh();
        let _ = shared.store.refresh();
        snap_opt = shared.meta.get_snapshot(sid);
    }
    let snap = snap_opt
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
    let obs = snap
        .tree_oid
        .map(|t| shared.meta.query_observations(&t, None))
        .unwrap_or_default();
    Ok(json!({ "snapshot": snap, "observations": obs }))
}

fn op_snap_list(shared: &Shared) -> io::Result<Value> {
    Ok(json!({ "snapshots": shared.meta.list_snapshots() }))
}

fn op_snap_materialize(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let dest = PathBuf::from(req_str(req, "dest")?);
    let root_tree = if let Some(sid) = opt_str(req, "snapshot") {
        let snap = shared
            .meta
            .get_snapshot(sid)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
        ensure_snapshot_tree(shared, &snap)?
    } else {
        let rev = req_str(req, "rev")?;
        let oid = resolve_rev_spec(shared, None, rev)?;
        shared.store.commit_tree(&oid)?
    };
    let files = materialize_tree(&shared.store, &root_tree, &dest, shared.threads)?;
    Ok(json!({
        "dest": dest,
        "tree_oid": root_tree,
        "files": files,
        "ms": ms(started),
    }))
}

fn op_change_list(shared: &Shared, req: &Value) -> io::Result<Value> {
    let status = match opt_str(req, "status") {
        Some("open") => Some(ChangeStatus::Open),
        Some("landed") => Some(ChangeStatus::Landed),
        Some("abandoned") => Some(ChangeStatus::Abandoned),
        _ => None,
    };
    Ok(json!({ "changes": shared.meta.list_changes(status) }))
}

fn op_change_show(shared: &Shared, req: &Value) -> io::Result<Value> {
    let cid = req_str(req, "change")?;
    let ch = shared
        .meta
        .get_change(cid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("change `{cid}` not found")))?;
    Ok(json!({ "change": ch }))
}

fn op_change_close(shared: &Shared, req: &Value) -> io::Result<Value> {
    let status = match opt_str(req, "status").unwrap_or("abandoned") {
        "landed" => ChangeStatus::Landed,
        "abandoned" => ChangeStatus::Abandoned,
        other => return Err(bad(format!("invalid close status `{other}` (expected landed or abandoned)"))),
    };
    if let Some(ws_name) = opt_str(req, "workspace") {
        let closed = shared.meta.close_workspace_changes(ws_name, status)?;
        return Ok(json!({ "closed": closed }));
    }
    let cid = req_str(req, "change")?;
    let mut ch = shared
        .meta
        .get_change(cid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("change `{cid}` not found")))?;
    ch.status = status;
    if let Some(oid_s) = opt_str(req, "landed_oid") {
        ch.landed_oid = Some(Oid::from_hex(oid_s)?);
    }
    shared.meta.upsert_change(ch.clone())?;
    Ok(json!({ "change": ch, "closed": 1 }))
}

fn op_merge_tree(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let _tx = shared.store.begin_write_tx();
    let resolve_tree = |key: &str| -> io::Result<Oid> {
        let spec = req_str(req, key)?;
        let oid = resolve_rev_spec(shared, None, spec)?;
        match shared.store.object_header(&oid)?.0 {
            crate::oid::ObjKind::Tree => Ok(oid),
            crate::oid::ObjKind::Commit => shared.store.commit_tree(&oid),
            k => Err(bad(format!("{key} resolved to {k:?}, expected commit or tree"))),
        }
    };
    let base = resolve_tree("base")?;
    let ours = resolve_tree("ours")?;
    let theirs = resolve_tree("theirs")?;
    let res = merge::merge_trees(&shared.store, Some(base), Some(ours), Some(theirs))?;
    shared.store.sync_slab()?;
    pin_ephemeral_root(shared, res.tree_oid, false);
    Ok(json!({
        "tree_oid": res.tree_oid,
        "clean": res.conflicts.is_empty(),
        "conflicts": res.conflicts,
        "ms": ms(started),
    }))
}

/// Replays linear commits `base..head` onto `onto` purely in memory + pack-only slab (0 loose objects,
/// 0 worktrees, 0 `git merge-tree`/`commit-tree` subprocesses). Used by `workflow-engine`'s landing train
/// and rebase path so unlanded/trial stacks never touch the source `.git` repository.
fn op_graft(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let _tx = shared.store.begin_write_tx();
    let onto = resolve_rev_spec(shared, None, req_str(req, "onto")?)?;
    let base = resolve_rev_spec(shared, None, req_str(req, "base")?)?;
    let head = resolve_rev_spec(shared, None, req_str(req, "head")?)?;

    if base == head {
        let tree = shared.store.commit_tree(&onto)?;
        return Ok(json!({
            "linear": true,
            "head": onto,
            "tree": tree,
            "commits": 0,
            "ms": ms(started),
        }));
    }

    // Walk `head` back to `base`, enforcing a strictly linear single-parent chain.
    let mut chain: Vec<(Oid, CommitObj)> = Vec::new();
    let mut cur = head;
    while cur != base {
        if chain.len() >= 10_000 {
            return Ok(json!({ "linear": false, "reason": "chain exceeds 10000 commits", "ms": ms(started) }));
        }
        let c = shared.store.read_commit(&cur)?;
        if c.parents.len() != 1 {
            return Ok(json!({ "linear": false, "reason": "non-linear or root commit in range", "ms": ms(started) }));
        }
        let next = c.parents[0];
        chain.push((cur, c));
        cur = next;
    }
    chain.reverse();

    // Fast path: nothing landed since base, so commits apply verbatim!
    if base == onto {
        let tree = shared.store.commit_tree(&head)?;
        return Ok(json!({
            "linear": true,
            "head": head,
            "tree": tree,
            "commits": chain.len(),
            "ms": ms(started),
        }));
    }

    let mut tip = onto;
    let mut tip_tree = shared.store.commit_tree(&onto)?;
    let mut parent_tree = shared.store.commit_tree(&base)?;
    let mut replayed = 0usize;

    for (_old_oid, c) in chain {
        let merged = merge::merge_trees(&shared.store, Some(parent_tree), Some(tip_tree), Some(c.tree))?;
        if !merged.conflicts.is_empty() {
            let detail = merged
                .conflicts
                .iter()
                .map(|cf| format!("CONFLICT ({}): {}", cf.reason, cf.path))
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(json!({
                "linear": true,
                "conflict": detail,
                "conflicts": merged.conflicts,
                "ms": ms(started),
            }));
        }
        // Skip commits whose diff is already present in `tip`, while preserving originally-empty commits.
        if merged.tree_oid != tip_tree || c.tree == parent_tree {
            let new_c = CommitObj {
                tree: merged.tree_oid,
                parents: vec![tip],
                author: c.author,
                committer: c.committer,
                message: c.message,
                extra_headers: strip_invalid_rewritten_headers(c.extra_headers),
            };
            tip = shared.store.write_commit(&new_c)?;
            tip_tree = merged.tree_oid;
            replayed += 1;
        }
        parent_tree = c.tree;
    }
    if replayed > 0 {
        shared.store.sync_slab()?;
        pin_ephemeral_root(shared, tip, true);
    }

    Ok(json!({
        "linear": true,
        "head": tip,
        "tree": tip_tree,
        "commits": replayed,
        "ms": ms(started),
    }))
}

fn op_ref_set(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let target = opt_str(req, "oid").or_else(|| opt_str(req, "rev")).ok_or_else(|| bad("oid or rev is required"))?;
    let oid = resolve_rev_spec(shared, None, target)?;
    let expected = match opt_str(req, "expected") {
        Some(e) => Some(resolve_rev_spec(shared, None, e)?),
        None => None,
    };
    let actor = opt_str(req, "actor").unwrap_or("admin");
    let (op_id, main_rev) = shared
        .meta
        .set_ref_cas(name, expected, oid, actor, "ref_set", json!({}))?;
    Ok(json!({ "name": name, "oid": oid, "op_id": op_id, "main_rev": main_rev }))
}

fn op_ref_del(shared: &Shared, req: &Value) -> io::Result<Value> {
    let name = req_str(req, "name")?;
    let actor = opt_str(req, "actor").unwrap_or("admin");
    let deleted = shared.meta.delete_ref(name, actor)?;
    Ok(json!({ "name": name, "deleted": deleted }))
}

/// Atomically stacks and lands one or more `ChangeId`s onto `target` ref purely in memory + pack slab.
/// Zero worktrees, zero git subprocesses, preserves stable `ChangeId`s even when rebased!
fn op_land(shared: &Shared, req: &Value) -> io::Result<Value> {
    let started = Instant::now();
    let _tx = shared.store.begin_write_tx();
    let target_ref = opt_str(req, "target")
        .map(str::to_string)
        .unwrap_or_else(|| shared.meta.default_ref());
    let dry_run = flag(req, "dry_run");
    let items: Vec<String> = req
        .get("changes")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("changes array is required"))?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    if items.is_empty() {
        return Err(bad("changes must not be empty"));
    }

    let orig_tip = shared
        .meta
        .get_ref(&target_ref)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("target ref `{target_ref}` not found")))?;
    let mut cur_tip = orig_tip;
    let mut cur_tree = shared.store.commit_tree(&cur_tip)?;

    let mut landed_entries = Vec::new();
    let mut skipped_conflicts = Vec::new();
    let mut updated_changes: Vec<Change> = Vec::new();

    for spec in &items {
        let mut ch_opt = shared.meta.get_change(spec);
        let (src_commit_oid, src_tree, src_base_tree) = if let Some(ch) = &ch_opt {
            let latest = ch
                .latest()
                .ok_or_else(|| bad(format!("change {} has no revisions", ch.id)))?;
            let base_t = shared.store.commit_tree(&latest.base_commit)?;
            (latest.commit_oid, latest.tree_oid, base_t)
        } else {
            let oid = resolve_rev_spec(shared, None, spec)?;
            let c = shared.store.read_commit(&oid)?;
            let bt = match c.parents.first() {
                Some(p) => shared.store.commit_tree(p)?,
                None => shared.store.empty_tree_oid()?,
            };
            (oid, c.tree, bt)
        };

        let merged = merge::merge_trees(&shared.store, Some(src_base_tree), Some(cur_tree), Some(src_tree))?;
        if !merged.conflicts.is_empty() {
            skipped_conflicts.push(json!({
                "id": spec,
                "commit_oid": src_commit_oid,
                "conflicts": merged.conflicts,
            }));
            continue;
        }
        if merged.tree_oid == cur_tree {
            // Already contained in tip (no-op). Mark open change as Landed so it doesn't stay Open forever.
            if let Some(ch) = ch_opt.as_mut() {
                if !dry_run {
                    ch.status = ChangeStatus::Landed;
                    ch.landed_oid = Some(cur_tip);
                    updated_changes.push(ch.clone());
                }
            }
            landed_entries.push(json!({
                "id": spec,
                "commit_oid": cur_tip,
                "tree_oid": cur_tree,
                "noop": true,
            }));
            continue;
        }
        let orig_c = shared.store.read_commit(&src_commit_oid)?;
        let prev_tip = cur_tip;
        let new_commit_oid = if orig_c.parents.as_slice() == [cur_tip] && orig_c.tree == merged.tree_oid {
            // Fast-forward! Reuse exact original commit OID.
            src_commit_oid
        } else {
            let grafted = CommitObj {
                tree: merged.tree_oid,
                parents: vec![cur_tip],
                author: orig_c.author,
                committer: orig_c.committer,
                message: orig_c.message,
                extra_headers: strip_invalid_rewritten_headers(orig_c.extra_headers),
            };
            shared.store.write_commit(&grafted)?
        };
        cur_tip = new_commit_oid;
        cur_tree = merged.tree_oid;

        if let Some(ch) = ch_opt.as_mut() {
            if !dry_run {
                ch.status = ChangeStatus::Landed;
                ch.landed_oid = Some(new_commit_oid);
                if new_commit_oid != src_commit_oid {
                    let next_rev = (ch.revisions.len() as u32) + 1;
                    let last = ch.latest().unwrap().clone();
                    ch.revisions.push(ChangeRevision {
                        rev: next_rev,
                        base_commit: prev_tip,
                        commit_oid: new_commit_oid,
                        tree_oid: merged.tree_oid,
                        snapshot_id: last.snapshot_id,
                        changed_paths: last.changed_paths,
                        message: last.message,
                        author: last.author,
                        created_at: now_unix(),
                    });
                }
                updated_changes.push(ch.clone());
            }
        }
        landed_entries.push(json!({
            "id": spec,
            "commit_oid": new_commit_oid,
            "tree_oid": merged.tree_oid,
            "rebased": new_commit_oid != src_commit_oid,
        }));
    }

    shared.store.sync_slab()?;

    let mut main_rev = shared.meta.main_rev();
    if dry_run && cur_tip != orig_tip {
        pin_ephemeral_root(shared, cur_tip, true);
    } else if !dry_run {
        if cur_tip != orig_tip {
            let (_, rev) = shared.meta.set_ref_cas(
                &target_ref,
                Some(orig_tip),
                cur_tip,
                "land",
                "land",
                json!({ "landed": landed_entries.len(), "conflicts": skipped_conflicts.len() }),
            )?;
            main_rev = rev;
        }
        for mut ch in updated_changes {
            ch.landed_rev = Some(main_rev);
            shared.meta.upsert_change(ch)?;
        }
    }

    Ok(json!({
        "target": target_ref,
        "dry_run": dry_run,
        "from_oid": orig_tip,
        "to_oid": cur_tip,
        "tree_oid": cur_tree,
        "main_rev": main_rev,
        "landed": landed_entries,
        "conflicts": skipped_conflicts,
        "ms": ms(started),
    }))
}

fn op_revert(shared: &Shared, req: &Value) -> io::Result<Value> {
    let _tx = shared.store.begin_write_tx();
    let target_ref = opt_str(req, "target")
        .map(str::to_string)
        .unwrap_or_else(|| shared.meta.default_ref());
    let spec = req_str(req, "rev")?;
    let bad_oid = resolve_rev_spec(shared, None, spec)?;
    let bad_c = shared.store.read_commit(&bad_oid)?;
    let parent_tree = match bad_c.parents.first() {
        Some(p) => shared.store.commit_tree(p)?,
        None => shared.store.empty_tree_oid()?,
    };
    let tip_oid = shared
        .meta
        .get_ref(&target_ref)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("target ref `{target_ref}` not found")))?;
    let tip_tree = shared.store.commit_tree(&tip_oid)?;

    // Reverse 3-way merge: base = bad_c.tree, ours = tip_tree, theirs = parent_tree.
    let res = merge::merge_trees(&shared.store, Some(bad_c.tree), Some(tip_tree), Some(parent_tree))?;
    if !res.conflicts.is_empty() {
        return Ok(json!({ "reverted": false, "conflicts": res.conflicts }));
    }
    let ts = now_unix();
    let revert_c = CommitObj {
        tree: res.tree_oid,
        parents: vec![tip_oid],
        author: format!("giv-revert <revert@giv.local> {ts} +0000"),
        committer: format!("giv-revert <revert@giv.local> {ts} +0000"),
        message: format!("Revert \"{}\"\n\nThis reverts commit {bad_oid}.\n", bad_c.subject()),
        extra_headers: vec![],
    };
    let new_oid = shared.store.write_commit(&revert_c)?;
    shared.store.sync_slab()?;
    let (_, rev) = shared.meta.set_ref_cas(
        &target_ref,
        Some(tip_oid),
        new_oid,
        "revert",
        "revert",
        json!({ "reverted": bad_oid }),
    )?;
    Ok(json!({
        "reverted": true,
        "reverted_oid": bad_oid,
        "commit_oid": new_oid,
        "main_rev": rev,
    }))
}

fn resolve_snapshot_tree_for_obs(shared: &Shared, sid: &str) -> io::Result<Oid> {
    let mut snap_opt = shared.meta.get_snapshot(sid);
    if snap_opt.is_none() && shared.daemon_readonly {
        let _ = shared.meta.refresh();
        let _ = shared.store.refresh();
        snap_opt = shared.meta.get_snapshot(sid);
    }
    let snap = snap_opt
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` not found")))?;
    if shared.daemon_readonly {
        snap.tree_oid.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("snapshot `{sid}` has no materialized tree_oid"),
            )
        })
    } else {
        ensure_snapshot_tree(shared, &snap)
    }
}

fn op_obs_record(shared: &Shared, req: &Value, is_worker: bool) -> io::Result<Value> {
    let target = req_str(req, "target")?.to_string();
    let status = req_str(req, "status")?.to_string();
    let duration_ms = req.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
    let snapshot_id = opt_str(req, "snapshot").map(str::to_string);
    let change_id = opt_str(req, "change").map(str::to_string);
    let meta_val = req.get("meta").cloned().unwrap_or(Value::Null);
    if is_worker {
        let serialized_len = serde_json::to_vec(&meta_val).map_or(usize::MAX, |v| v.len());
        if serialized_len > MAX_WORKER_OBS_META_BYTES {
            return Err(bad(format!(
                "observation meta exceeds worker limit ({MAX_WORKER_OBS_META_BYTES} bytes)"
            )));
        }
    }
    let tree_oid = if let Some(t) = opt_str(req, "tree") {
        Oid::from_hex(t)?
    } else if let Some(sid) = &snapshot_id {
        resolve_snapshot_tree_for_obs(shared, sid)?
    } else if let Some(rev) = opt_str(req, "rev") {
        let oid = resolve_rev_spec(shared, opt_str(req, "workspace"), rev)?;
        shared.store.commit_tree(&oid)?
    } else {
        return Err(bad("tree, snapshot, or rev is required"));
    };
    let ts = now_unix();
    let ts_ms = crate::meta::now_unix_ms();
    let obs = Observation {
        id: crate::meta::make_obs_id(&tree_oid, &target),
        tree_oid,
        snapshot_id,
        change_id,
        target,
        status,
        duration_ms,
        recorded_at: ts,
        recorded_at_ms: ts_ms,
        meta: meta_val,
    };
    let saved = shared.meta.record_observation(obs)?;
    Ok(json!({ "observation": saved }))
}

fn op_obs_query(shared: &Shared, req: &Value) -> io::Result<Value> {
    let tree_oid = if let Some(t) = opt_str(req, "tree") {
        Oid::from_hex(t)?
    } else if let Some(sid) = opt_str(req, "snapshot") {
        resolve_snapshot_tree_for_obs(shared, sid)?
    } else {
        let rev = req_str(req, "rev")?;
        let oid = resolve_rev_spec(shared, opt_str(req, "workspace"), rev)?;
        shared.store.commit_tree(&oid)?
    };
    let target = opt_str(req, "target");
    let list = shared.meta.query_observations(&tree_oid, target);
    Ok(json!({ "tree_oid": tree_oid, "observations": list }))
}

fn op_resolve_rev(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = req_str(req, "rev")?;
    let oid = resolve_rev_spec(shared, ws_name, rev)?;
    Ok(json!({ "oid": oid }))
}

fn op_ls_files(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = req_str(req, "workspace")?;
    let ws = find_ws(shared, ws_name)?;
    let others = flag(req, "others");
    let exclude_std = flag(req, "exclude_standard");
    let modified = flag(req, "modified");
    let deleted = flag(req, "deleted");
    let cached = flag(req, "cached") || (!others && !modified && !deleted);
    let prefixes: Vec<String> = req
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    let matches_prefix = |p: &str| {
        prefixes.is_empty()
            || prefixes
                .iter()
                .any(|pref| {
                    let stripped = if let Some(rest) = pref.strip_prefix(":(") {
                        rest.split_once(')').map(|(_, t)| t).unwrap_or(pref.as_str())
                    } else {
                        pref.strip_prefix(":/").unwrap_or(pref.as_str())
                    };
                    let clean = stripped.trim_end_matches('/');
                    clean.is_empty() || clean == "." || p == clean || p.starts_with(&format!("{clean}/"))
                })
    };

    let mut out_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if cached {
        let root = ws.view.read().unwrap().root;
        let mut raw_files = Vec::new();
        shared.store.list_files(&root, b"", &mut raw_files)?;
        for (p, _) in raw_files {
            let s = String::from_utf8_lossy(&p).into_owned();
            if matches_prefix(&s) {
                out_set.insert(s);
            }
        }
    }
    if others || modified || deleted {
        let entries = ws.status(&shared.store, !exclude_std)?;
        for e in entries {
            let want = (others && e.kind == StatusKind::Untracked)
                || (modified && (e.kind == StatusKind::Modified || e.kind == StatusKind::Deleted))
                || (deleted && e.kind == StatusKind::Deleted);
            if want && matches_prefix(&e.path) {
                out_set.insert(e.path);
            }
        }
    }
    let files: Vec<String> = out_set.into_iter().collect();
    Ok(json!({ "files": files }))
}

fn op_diff(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev_a = opt_str(req, "rev_a");
    let rev_b = opt_str(req, "rev_b");
    let mode = opt_str(req, "mode").unwrap_or("patch");
    let paths_filter: Vec<String> = req
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    let matches_path = |p: &str| {
        paths_filter.is_empty()
            || paths_filter.iter().any(|pref| {
                let c = pref.trim_end_matches('/');
                c.is_empty() || c == "." || p == c || p.starts_with(&format!("{c}/"))
            })
    };

    // Case 1: tree-to-tree diff (`rev_a` vs `rev_b`).
    if let (Some(a), Some(b)) = (rev_a, rev_b) {
        let oid_a = resolve_rev_spec(shared, ws_name, a)?;
        let oid_b = resolve_rev_spec(shared, ws_name, b)?;
        let tree_a = shared.store.commit_tree(&oid_a)?;
        let tree_b = shared.store.commit_tree(&oid_b)?;
        let entries: Vec<_> = merge::diff_trees(&shared.store, Some(&tree_a), Some(&tree_b))?
            .into_iter()
            .filter(|e| matches_path(&e.path))
            .collect();
        return format_diff_response(&shared.store, &entries, None, mode);
    }

    // Case 2: working tree vs `rev_a` (or workspace base when `rev_a` is None).
    let wn = ws_name.ok_or_else(|| bad("workspace is required for working-tree diff"))?;
    let ws = find_ws(shared, wn)?;
    let _gate = ws.gate.read().unwrap();
    let base_tree = match rev_a {
        Some(a) => {
            let oid = resolve_rev_spec(shared, Some(wn), a)?;
            shared.store.commit_tree(&oid)?
        }
        None => ws.view.read().unwrap().root,
    };

    // Build effective working-tree overlay bytes map (O(changed) from workspace status + tree diff vs base!).
    let ws_root = ws.view.read().unwrap().root;
    // Map: path -> (status, old_oid, old_mode, new_mode, new_bytes)
    let mut entries_map: BTreeMap<String, (String, Option<Oid>, Option<u32>, Option<u32>, Option<Vec<u8>>)> =
        BTreeMap::new();

    if base_tree != ws_root {
        for d in merge::diff_trees(&shared.store, Some(&base_tree), Some(&ws_root))? {
            let new_bytes = match d.new_oid {
                Some(oid) => Some(shared.store.blob(&oid)?.to_vec()),
                None => None,
            };
            entries_map.insert(d.path, (d.status, d.old_oid, d.old_mode, d.new_mode, new_bytes));
        }
    }

    for st in ws.status_locked(&shared.store, false)? {
        if st.kind == StatusKind::Untracked {
            continue;
        }
        let base_e = shared.store.lookup_path(&base_tree, st.path.as_bytes())?;
        match st.kind {
            StatusKind::Deleted => {
                if let Some(be) = base_e {
                    entries_map.insert(
                        st.path,
                        ("D".into(), Some(be.oid), Some(be.kind.git_mode()), None, None),
                    );
                } else {
                    entries_map.remove(&st.path);
                }
            }
            StatusKind::Modified | StatusKind::Added => {
                let Some((bytes, kind)) = read_upper_diff_bytes(&ws.real(st.path.as_bytes()))? else {
                    continue;
                };
                let status = if base_e.is_some() { "M" } else { "A" };
                entries_map.insert(
                    st.path,
                    (
                        status.into(),
                        base_e.as_ref().map(|e| e.oid),
                        base_e.as_ref().map(|e| e.kind.git_mode()),
                        Some(kind.git_mode()),
                        Some(bytes),
                    ),
                );
            }
            StatusKind::Untracked => {}
        }
    }

    let mut diff_entries = Vec::new();
    let mut override_new: HashMap<String, Option<Vec<u8>>> = HashMap::new();
    for (path, (status, old_oid, old_mode, new_mode, new_bytes)) in entries_map {
        if !matches_path(&path) {
            continue;
        }
        let mode_changed = old_mode.is_some() && new_mode.is_some() && old_mode != new_mode;
        if !mode_changed {
            if let (Some(oo), Some(nb)) = (old_oid, &new_bytes) {
                if shared.store.blob(&oo).ok().is_some_and(|ob| &*ob == nb) {
                    continue;
                }
            }
        }
        diff_entries.push(merge::TreeDiffEntry {
            path: path.clone(),
            status,
            old_oid,
            new_oid: None,
            old_mode,
            new_mode,
        });
        override_new.insert(path, new_bytes);
    }

    format_diff_response(&shared.store, &diff_entries, Some(&override_new), mode)
}

fn format_diff_response(
    store: &ObjectStore,
    entries: &[merge::TreeDiffEntry],
    override_new: Option<&HashMap<String, Option<Vec<u8>>>>,
    mode: &str,
) -> io::Result<Value> {
    let mut text = String::new();
    let mut items = Vec::with_capacity(entries.len());

    for e in entries {
        items.push(json!({ "status": e.status, "path": e.path }));
        match mode {
            "name_only" => {
                text.push_str(&e.path);
                text.push('\n');
            }
            "name_status" => {
                text.push_str(&format!("{}\t{}\n", e.status, e.path));
            }
            "stat" | "numstat" => {
                let old_b = match e.old_oid {
                    Some(o) => Some(store.blob(&o)?.to_vec()),
                    None => None,
                };
                let new_b = if let Some(ov) = override_new {
                    ov.get(&e.path).cloned().flatten()
                } else {
                    match e.new_oid {
                        Some(o) => Some(store.blob(&o)?.to_vec()),
                        None => None,
                    }
                };
                let (ins, del) = merge::line_stats(old_b.as_deref(), new_b.as_deref());
                if mode == "numstat" {
                    text.push_str(&format!("{ins}\t{del}\t{}\n", e.path));
                } else {
                    text.push_str(&format!(" {} | {} +{} -{}\n", e.path, ins + del, ins, del));
                }
            }
            _ => {
                let old_b = match e.old_oid {
                    Some(o) => Some(store.blob(&o)?.to_vec()),
                    None => None,
                };
                let new_b = if let Some(ov) = override_new {
                    ov.get(&e.path).cloned().flatten()
                } else {
                    match e.new_oid {
                        Some(o) => Some(store.blob(&o)?.to_vec()),
                        None => None,
                    }
                };
                text.push_str(&merge::unified_diff(&e.path, old_b.as_deref(), new_b.as_deref(), 3));
            }
        }
    }

    Ok(json!({
        "changed": !entries.is_empty(),
        "entries": items,
        "text": text,
    }))
}

fn op_log(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = opt_str(req, "rev").unwrap_or("HEAD");
    let stop = opt_str(req, "stop");
    let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
    let diff_filter = opt_str(req, "diff_filter");
    let include_files = flag(req, "include_files");
    let path_filters: Vec<String> = req
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    let tip = resolve_rev_spec(shared, ws_name, rev)?;
    let stop_oid = match stop {
        Some(s) => Some(resolve_rev_spec(shared, ws_name, s)?),
        None => None,
    };

    // Walk up to a generous cap when path/diff filtering is requested.
    let walk_cap = if path_filters.is_empty() && diff_filter.is_none() {
        limit
    } else {
        (limit * 20).max(5000)
    };
    let oids = merge::rev_walk(&shared.store, &tip, stop_oid.as_ref(), walk_cap)?;
    let mut commits = Vec::new();
    for oid in oids {
        let c = shared.store.read_commit(&oid)?;
        let need_diff = !path_filters.is_empty() || diff_filter.is_some() || include_files;
        let files = if need_diff {
            let parent_tree = match c.parents.first() {
                Some(p) => Some(shared.store.commit_tree(p)?),
                None => None,
            };
            let diff = merge::diff_trees(&shared.store, parent_tree.as_ref(), Some(&c.tree))?;
            let matched: Vec<_> = diff
                .into_iter()
                .filter(|d| {
                    let df_ok = diff_filter.is_none_or(|f| f.contains(&d.status));
                    let p_ok = path_filters.is_empty()
                        || path_filters.iter().any(|pf| {
                            let clean = pf.trim_end_matches('/');
                            d.path == clean || d.path.starts_with(&format!("{clean}/"))
                        });
                    df_ok && p_ok
                })
                .collect();
            if (!path_filters.is_empty() || diff_filter.is_some()) && matched.is_empty() {
                continue;
            }
            matched
        } else {
            Vec::new()
        };
        commits.push(json!({
            "oid": oid,
            "tree": c.tree,
            "parents": c.parents,
            "author": c.author,
            "committer": c.committer,
            "subject": c.subject(),
            "message": c.message,
            "files": files,
        }));
        if commits.len() >= limit {
            break;
        }
    }
    Ok(json!({ "commits": commits }))
}

fn op_show_path(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = req_str(req, "rev")?;
    let path = req_str(req, "path")?.trim_start_matches('/');
    let oid = resolve_rev_spec(shared, ws_name, rev)?;
    let tree_oid = match shared.store.object_header(&oid)?.0 {
        crate::oid::ObjKind::Tree => oid,
        crate::oid::ObjKind::Commit => shared.store.commit_tree(&oid)?,
        _ => return Err(bad("revision is not a commit or tree")),
    };
    let entry = shared
        .store
        .lookup_path(&tree_oid, path.as_bytes())?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("path `{path}` not found in `{rev}`")))?;
    let bytes = shared.store.blob(&entry.oid)?;
    Ok(json!({
        "oid": entry.oid,
        "size": bytes.len(),
        "data_hex": hex_encode(&bytes),
    }))
}

fn op_cat_file(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let spec = req_str(req, "spec")?;
    let include_data = flag(req, "data");
    let oid = if let Some((rev, path)) = spec.split_once(':') {
        let base = resolve_rev_spec(shared, ws_name, if rev.is_empty() { "HEAD" } else { rev })?;
        let tree = shared.store.commit_tree(&base)?;
        shared
            .store
            .lookup_path(&tree, path.trim_start_matches('/').as_bytes())?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("path not found: {spec}")))?
            .oid
    } else {
        resolve_rev_spec(shared, ws_name, spec)?
    };
    let (kind, size) = shared.store.object_header(&oid)?;
    let data_hex = if include_data {
        let (_, raw) = shared.store.read_raw(&oid)?;
        Some(hex_encode(&raw))
    } else {
        None
    };
    Ok(json!({
        "oid": oid,
        "kind": kind.git_name(),
        "size": size,
        "data_hex": data_hex,
    }))
}

fn op_ls_tree(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = req_str(req, "rev")?;
    let recursive = flag(req, "recursive");
    let subpath = opt_str(req, "path").unwrap_or("").trim_matches('/');
    let oid = resolve_rev_spec(shared, ws_name, rev)?;
    let root = match shared.store.object_header(&oid)?.0 {
        crate::oid::ObjKind::Tree => oid,
        crate::oid::ObjKind::Commit => shared.store.commit_tree(&oid)?,
        _ => return Err(bad("not a tree-ish")),
    };
    let target_tree = if subpath.is_empty() {
        root
    } else {
        let e = shared
            .store
            .lookup_path(&root, subpath.as_bytes())?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("path `{subpath}` not found")))?;
        if e.kind != EntryKind::Dir {
            return Ok(json!({
                "entries": [{
                    "mode": format!("{:06o}", e.kind.git_mode()),
                    "kind": "blob",
                    "oid": e.oid,
                    "path": subpath,
                }]
            }));
        }
        e.oid
    };

    let mut out = Vec::new();
    if recursive {
        let mut files = Vec::new();
        shared.store.list_files(&target_tree, subpath.as_bytes(), &mut files)?;
        for (p, e) in files {
            out.push(json!({
                "mode": format!("{:06o}", e.kind.git_mode()),
                "kind": if e.kind == EntryKind::Dir { "tree" } else { "blob" },
                "oid": e.oid,
                "path": String::from_utf8_lossy(&p),
            }));
        }
    } else {
        let t = shared.store.tree(&target_tree)?;
        for e in &t.entries {
            let p = if subpath.is_empty() {
                String::from_utf8_lossy(&e.name).into_owned()
            } else {
                format!("{subpath}/{}", String::from_utf8_lossy(&e.name))
            };
            out.push(json!({
                "mode": format!("{:06o}", e.kind.git_mode()),
                "kind": if e.kind == EntryKind::Dir { "tree" } else { "blob" },
                "oid": e.oid,
                "path": p,
            }));
        }
    }
    Ok(json!({ "entries": out }))
}

fn op_merge_base(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let a = resolve_rev_spec(shared, ws_name, req_str(req, "a")?)?;
    let b = resolve_rev_spec(shared, ws_name, req_str(req, "b")?)?;
    if flag(req, "is_ancestor") {
        let anc = merge::is_ancestor(&shared.store, &a, &b)?;
        return Ok(json!({ "is_ancestor": anc }));
    }
    let mb = merge::merge_base(&shared.store, &a, &b)?;
    Ok(json!({ "merge_base": mb }))
}

fn op_rev_list(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = opt_str(req, "workspace");
    let rev = req_str(req, "rev")?;
    let stop = opt_str(req, "stop");
    let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(100_000) as usize;
    let tip = resolve_rev_spec(shared, ws_name, rev)?;
    let stop_oid = match stop {
        Some(s) => Some(resolve_rev_spec(shared, ws_name, s)?),
        None => None,
    };
    let list = merge::rev_walk(&shared.store, &tip, stop_oid.as_ref(), limit)?;
    if flag(req, "count_only") {
        Ok(json!({ "count": list.len() }))
    } else {
        Ok(json!({ "count": list.len(), "commits": list }))
    }
}

fn op_check_ignore(shared: &Shared, req: &Value) -> io::Result<Value> {
    let ws_name = req_str(req, "workspace")?;
    let ws = find_ws(shared, ws_name)?;
    let _gate = ws.gate.read().unwrap();
    let view = ws.view.read().unwrap();
    let ig = IgnoreRules::load_view(&shared.store, &view, Some(&ws.upper_dir))?;
    let paths: Vec<String> = req
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("paths array is required"))?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let mut matched = Vec::new();
    for p in paths {
        let clean = p.trim_matches('/');
        // Query virtual workspace View instead of hitting host filesystem (prevents `../` traversal).
        let is_dir = p.ends_with('/')
            || (!clean.is_empty()
                && !clean.split('/').any(|seg| seg == "..")
                && view
                    .find(&shared.store, clean.as_bytes())
                    .ok()
                    .flatten()
                    .is_some_and(|f| f.is_dir()));
        if let Some(pat) = ig.matched_pattern(&p, is_dir) {
            matched.push(json!({ "path": p, "pattern": pat }));
        }
    }
    Ok(json!({ "matched": matched }))
}

fn op_import_git(shared: &Shared, req: &Value) -> io::Result<Value> {
    let _tx = shared.store.begin_write_tx();
    let git_path = PathBuf::from(req_str(req, "git_path")?);
    let src_ref = opt_str(req, "src_ref").unwrap_or("HEAD");
    let dst_ref = opt_str(req, "dst_ref")
        .map(str::to_string)
        .unwrap_or_else(|| shared.meta.default_ref());
    let copy = req.get("copy_objects").and_then(Value::as_bool).unwrap_or(true);
    let skip_adm = flag(req, "skip_admission");
    let rep = git_bridge::import_from_git(&shared.store, &shared.meta, &git_path, src_ref, &dst_ref, copy, skip_adm)?;
    Ok(json!({ "import": rep }))
}

fn op_export_git(shared: &Shared, req: &Value) -> io::Result<Value> {
    let git_path = PathBuf::from(req_str(req, "git_path")?);
    let objects_only = flag(req, "objects_only");
    let dst_ref = opt_str(req, "dst_ref").unwrap_or("refs/heads/main");
    let real_git = crate::git_shim::find_real_git();
    let rep = if let Some(commit_spec) = opt_str(req, "commit") {
        let oid = resolve_rev_spec(shared, opt_str(req, "workspace"), commit_spec)?;
        let opt_ref = if objects_only { None } else { Some(dst_ref) };
        git_bridge::export_commit_to_git(&shared.store, &git_path, oid, opt_ref, &real_git)?
    } else {
        let src_ref = opt_str(req, "src_ref")
            .map(str::to_string)
            .unwrap_or_else(|| shared.meta.default_ref());
        git_bridge::export_to_git(&shared.store, &shared.meta, &git_path, &src_ref, dst_ref, &real_git)?
    };
    Ok(json!({ "export": rep }))
}

fn op_sync_remote(shared: &Shared, req: &Value) -> io::Result<Value> {
    let remote_url = req_str(req, "remote_url")?;
    let src_ref = opt_str(req, "src_ref")
        .map(str::to_string)
        .unwrap_or_else(|| shared.meta.default_ref());
    let remote_ref = opt_str(req, "remote_ref").unwrap_or("refs/heads/main");
    let real_git = crate::git_shim::find_real_git();
    let rep = git_bridge::sync_remote(
        &shared.store,
        &shared.meta,
        &shared.repo_dir,
        remote_url,
        &src_ref,
        remote_ref,
        &real_git,
    )?;
    Ok(json!({ "sync": rep }))
}

fn proc_rss_kb() -> u64 {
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

const EPHEMERAL_ROOT_TTL_SECS: i64 = 3_600;
const EPHEMERAL_ROOT_MAX: usize = 4_096;

fn pin_ephemeral_root(shared: &Shared, oid: Oid, is_commit: bool) {
    let now = now_unix();
    let mut roots = shared.ephemeral_roots.lock().unwrap();
    while roots.len() >= EPHEMERAL_ROOT_MAX {
        roots.pop_front();
    }
    roots.push_back((now, oid, is_commit));
}

fn reachable_with_workspaces(shared: &Shared) -> io::Result<std::collections::HashSet<Oid>> {
    let mut ws_commits = Vec::new();
    let mut ws_trees = Vec::new();
    {
        let tbl = shared.table.read().unwrap();
        for ws in tbl.by_slot.values() {
            let v = ws.view.read().unwrap();
            ws_commits.push(v.base);
            ws_trees.push(v.root);
        }
    }
    {
        let cutoff = now_unix().saturating_sub(EPHEMERAL_ROOT_TTL_SECS);
        let mut eph = shared.ephemeral_roots.lock().unwrap();
        eph.retain(|&(ts, _, _)| ts >= cutoff);
        for &(_, oid, is_commit) in eph.iter() {
            if is_commit {
                ws_commits.push(oid);
            } else {
                ws_trees.push(oid);
            }
        }
    }
    shared
        .meta
        .reachable_slab_oids_with_extras(&shared.store, &ws_commits, &ws_trees)
}

fn run_maintenance_loop(shared: Arc<Shared>, stop: Arc<(Mutex<bool>, Condvar)>) {
    let maint = shared.maintenance;
    let interval = Duration::from_secs(if maint.gc_interval_secs > 0 {
        maint.gc_interval_secs
    } else {
        30
    });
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
        let mut did_work = false;
        let mut just_pruned_meta = false;

        // 1. Reap expired retired pack segments.
        if let Ok(unlinked) = shared.store.sweep_retired() {
            if unlinked > 0 {
                log::info!("maintenance: swept {unlinked} expired retired pack segment(s)");
                did_work = true;
            }
        }

        // 2. Checkpoint events.jsonl / prune expired snapshots only when there is real work
        //    (avoids periodic rewrite/fsync storms when snapshots are pinned or checkpoint size is steady).
        if maint.gc_interval_secs > 0 {
            let age = (maint.snapshot_ttl_secs > 0).then_some(maint.snapshot_ttl_secs);
            let keep = (maint.keep_snapshots > 0).then_some(maint.keep_snapshots);
            let ev_bytes = shared.meta.events_file_bytes();
            let pruneable = shared.meta.pruneable_snapshot_count(age, keep);
            let size_grown = maint.auto_compact_events_bytes > 0
                && ev_bytes >= maint.auto_compact_events_bytes
                && ev_bytes >= last_meta_bytes.saturating_add(maint.auto_compact_events_bytes / 2);
            if pruneable > 0 || size_grown {
                match shared.meta.compact_meta(age, keep) {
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

            // 3. Compact slab segments with grace window when segment count reaches threshold.
            //    Skip when already compacted down to 2 segments with an empty active segment and no new
            //    pruned snapshots (prevents infinite compaction spin when auto_compact_segments <= 2).
            let seg_count = shared.store.segment_count();
            let has_uncompacted_work =
                seg_count > 2 || shared.store.active_segment_bytes() > 0 || just_pruned_meta;
            if maint.auto_compact_segments > 0 && seg_count >= maint.auto_compact_segments && has_uncompacted_work {
                let gc_guard = shared.store.begin_gc_scan();
                match reachable_with_workspaces(&shared)
                    .and_then(|keep| shared.store.compact_guarded(keep, gc_guard, maint.compact_grace_secs))
                {
                    Ok(rep) => {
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

        // 4. Trim LRU caches when VmRSS exceeds configured watermark.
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

fn op_compact(shared: &Shared, req: &Value) -> io::Result<Value> {
    let gc = flag(req, "gc");
    let grace_secs = req.get("grace_secs").and_then(Value::as_u64).unwrap_or(0);
    let prune_age = req.get("prune_snapshots_older_than").and_then(Value::as_u64);
    let keep_snaps = req.get("keep_snapshots").and_then(Value::as_u64).map(|n| n as usize);
    let do_meta = flag(req, "compact_meta") || prune_age.is_some() || keep_snaps.is_some();

    let meta_rep = if do_meta {
        Some(shared.meta.compact_meta(prune_age, keep_snaps)?)
    } else {
        None
    };

    let rep = if gc {
        let gc_guard = shared.store.begin_gc_scan();
        let reachable = reachable_with_workspaces(shared)?;
        shared.store.compact_guarded(reachable, gc_guard, grace_secs)?
    } else {
        shared.store.compact(None, grace_secs)?
    };
    Ok(json!({ "compact": rep, "meta_compact": meta_rep }))
}

fn op_stat(shared: &Shared, is_worker: bool) -> io::Result<Value> {
    let store_stats = shared.store.stats();
    let (refs, changes, snapshots, ops) = shared.meta.counts();
    let ws_count = shared.table.read().unwrap().by_name.len();
    let rss_kb = proc_rss_kb();
    let mut out = json!({
        "repo": shared.repo_dir,
        "mount": shared.mount,
        "worker_control": shared.worker_control,
        "main_oid": shared.meta.main_oid(),
        "main_rev": shared.meta.main_rev(),
        "workspaces": ws_count,
        "open_files": shared.files.len(),
        "paths_held": shared.paths.len(),
        "late_times": shared.late_times,
        "readonly": shared.daemon_readonly,
        "rss_kb": rss_kb,
        "meta": { "refs": refs, "changes": changes, "snapshots": snapshots, "ops": ops },
        "store": store_stats,
        "maintenance": {
            "config": shared.maintenance,
            "gc_runs": shared.gc_runs.load(Ordering::Relaxed),
            "last_gc_at": shared.last_gc_at.load(Ordering::Relaxed),
            "rss_trims": shared.rss_trims.load(Ordering::Relaxed),
        },
        "fuse_requests": {
            "lookup": shared.requests[0].load(Ordering::Relaxed),
            "attr": shared.requests[1].load(Ordering::Relaxed),
            "list": shared.requests[2].load(Ordering::Relaxed),
            "read": shared.requests[3].load(Ordering::Relaxed),
            "write": shared.requests[4].load(Ordering::Relaxed),
            "change": shared.requests[5].load(Ordering::Relaxed),
        }
    });
    if !is_worker {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("control".into(), json!(shared.control));
        }
    }
    Ok(out)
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

pub fn hex_decode(hex: &str) -> io::Result<Vec<u8>> {
    let b = hex.as_bytes();
    if b.len() % 2 != 0 {
        return Err(bad("odd hex length"));
    }
    let val = |c: u8| -> io::Result<u8> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err(bad("invalid hex byte")),
        }
    };
    let mut out = Vec::with_capacity(b.len() / 2);
    for i in (0..b.len()).step_by(2) {
        out.push((val(b[i])? << 4) | val(b[i + 1])?);
    }
    Ok(out)
}
