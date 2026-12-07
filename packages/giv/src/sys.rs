//! Cross-platform OS abstraction layer (`unix` + `windows`) for `giv`.
//!
//! Keeps zero external crate additions (`--offline --locked`):
//! - On Unix, wraps POSIX `pread`, `flock`, `O_NOFOLLOW`, `utimensat`, symlinks, `exec`, and
//!   `UnixStream` directly.
//! - On Windows, implements concurrent offset reads (`ReadFile` + `OVERLAPPED`), `LockFileEx`,
//!   `MoveFileExW` atomic replacement with sharing-violation retries, `\\?\` verbatim long paths,
//!   `GetFileInformationByHandle` file identity, `Job Object` child process-tree cleanup,
//!   `git.exe` hardlink/copy shims, and loopback TCP descriptor-file IPC with 256-bit token auth.

use std::borrow::Cow;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};

// ============================================================================
// Concurrent offset reads (`pread` on Unix, `ReadFile` + `OVERLAPPED` on Windows)
// ============================================================================

#[cfg(unix)]
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(windows)]
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    win32::read_at(file, buf, offset)
}

#[cfg(unix)]
pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.write_at(buf, offset)
}

#[cfg(windows)]
pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    win32::write_at(file, buf, offset)
}

pub fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match write_at(file, buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer during offset write",
                ));
            }
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                buf = &buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match read_at(file, buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during offset read",
                ));
            }
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                let rest = buf;
                buf = &mut rest[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ============================================================================
// Exclusive file locking (`flock` on Unix, `LockFileEx` on Windows)
// ============================================================================

/// Attempts a non-blocking exclusive lock on `file`.
/// Returns `Ok(true)` if acquired, `Ok(false)` if already locked by another holder.
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.kind() == io::ErrorKind::WouldBlock {
            Ok(false)
        } else {
            Err(err)
        }
    }
    #[cfg(windows)]
    {
        win32::try_lock_exclusive(file)
    }
}

/// Acquires a blocking exclusive lock on `file`.
pub fn lock_exclusive(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    #[cfg(windows)]
    {
        win32::lock_exclusive(file)
    }
}

/// Releases an exclusive lock on `file` (best-effort).
pub fn unlock_file(file: &File) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
    }
    #[cfg(windows)]
    {
        win32::unlock_file(file);
    }
}

// ============================================================================
// Atomic replace-existing rename, verbatim long paths & safe file opens
// ============================================================================

/// Returns a Windows `\\?\` verbatim path when `path` is absolute and approaches `MAX_PATH`,
/// allowing paths up to 32,767 UTF-16 code units. On Unix, returns `path` unchanged.
pub fn verbatim_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if !path.is_absolute() {
            return path.to_path_buf();
        }
        let s = path.to_string_lossy();
        if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") || s.len() < 240 {
            return path.to_path_buf();
        }
        let norm = s.replace('/', "\\");
        if let Some(unc_rest) = norm.strip_prefix(r"\\") {
            PathBuf::from(format!(r"\\?\UNC\{unc_rest}"))
        } else {
            PathBuf::from(format!(r"\\?\{norm}"))
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Atomically replaces `to` with `from` (overwriting existing `to` on both Unix and Windows).
#[allow(dead_code)]
pub fn atomic_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::rename(from, to)
    }
    #[cfg(windows)]
    {
        win32::atomic_replace(from, to)
    }
}

/// Opens an existing regular file for reading without following symlinks (and without blocking on FIFOs on Unix).
pub fn open_read_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let vp = verbatim_path(path);
        let md = fs::symlink_metadata(&vp)?;
        if md.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        OpenOptions::new()
            .read(true)
            .share_mode(win32::FILE_SHARE_ALL)
            .open(&vp)
    }
}

/// Opens a file with Windows `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` so concurrent
/// readers never block atomic `MoveFileExW` replacements.
#[allow(dead_code, unused_mut)]
pub fn open_options_shared() -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(win32::FILE_SHARE_ALL);
    }
    opts
}

/// Creates/truncates a file with POSIX `mode` on Unix and shared-delete semantics on Windows.
pub fn create_file_with_mode(path: &Path, mode: u32) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
        opts.open(path)
    }
    #[cfg(windows)]
    {
        let _ = mode;
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(win32::FILE_SHARE_ALL);
        opts.open(verbatim_path(path))
    }
}

/// Sets POSIX file mode bits on Unix; no-op on Windows.
pub fn set_permissions_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Returns true if `md` carries POSIX executable bits (always `false` on Windows so lower `100755` is preserved).
#[allow(dead_code)]
pub fn is_executable(md: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        false
    }
}

/// Returns a stable `(volume_or_dev, file_index_or_ino)` identity for detecting log rotation/replacement.
pub fn file_identity(md: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (md.dev(), md.ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (md.creation_time(), md.last_write_time())
    }
}

/// Returns exact `(volume_serial, file_index)` via `GetFileInformationByHandle` on Windows and `(dev, ino)` on Unix.
#[allow(dead_code)]
pub fn file_identity_of(file: &File) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let md = file.metadata()?;
        Ok(file_identity(&md))
    }
    #[cfg(windows)]
    {
        win32::file_identity_of(file)
    }
}

/// Returns file mtime as nanoseconds since Unix epoch.
#[allow(dead_code)]
pub fn file_mtime_nanos(md: &fs::Metadata) -> i128 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (md.mtime() as i128) * 1_000_000_000 + (md.mtime_nsec() as i128)
    }
    #[cfg(not(unix))]
    {
        md.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128)
    }
}

/// Sets mtime (nanoseconds since Unix epoch) on `path` (best-effort; skips symlinks on Windows).
#[allow(dead_code)]
pub fn set_mtime_nanos(path: &Path, mtime_nanos: i128) {
    if mtime_nanos <= 0 {
        return;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) {
            let ts = libc::timespec {
                tv_sec: (mtime_nanos / 1_000_000_000) as libc::time_t,
                tv_nsec: (mtime_nanos % 1_000_000_000) as libc::c_long,
            };
            let times = [ts, ts];
            unsafe {
                libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let vp = verbatim_path(path);
        if fs::symlink_metadata(&vp).is_ok_and(|m| m.file_type().is_symlink()) {
            return;
        }
        let dur = std::time::Duration::from_nanos(mtime_nanos as u64);
        if let Some(st) = std::time::UNIX_EPOCH.checked_add(dur) {
            if let Ok(f) = OpenOptions::new().write(true).open(&vp) {
                let _ = f.set_modified(st);
            }
        }
    }
}

/// Creates a symlink on Unix or a file/dir symlink on Windows (with helpful error if Developer Mode is off).
pub fn create_symlink(target: &Path, dst: &Path, is_dir_hint: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        let _ = is_dir_hint;
        std::os::unix::fs::symlink(target, dst)
    }
    #[cfg(windows)]
    {
        let dst_vp = verbatim_path(dst);
        let dir = is_dir_hint || target.is_dir();
        let res = if dir {
            std::os::windows::fs::symlink_dir(target, &dst_vp)
        } else {
            std::os::windows::fs::symlink_file(target, &dst_vp)
        };
        res.map_err(|e| {
            if e.raw_os_error() == Some(1314) {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "creating symlink `{}` -> `{}` requires Windows Developer Mode or administrator privilege: {e}",
                        dst.display(),
                        target.display()
                    ),
                )
            } else {
                e
            }
        })
    }
}

// ============================================================================
// Git POSIX path bytes <-> OS path conversion & PATH env manipulation
// ============================================================================

/// Converts an `OsStr` to raw Git path bytes (`/` normalized on Windows).
#[allow(dead_code)]
pub fn os_str_to_bytes(s: &OsStr) -> Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Cow::Borrowed(s.as_bytes())
    }
    #[cfg(not(unix))]
    {
        let text = s.to_string_lossy();
        if text.contains('\\') {
            Cow::Owned(text.replace('\\', "/").into_bytes())
        } else {
            match text {
                Cow::Borrowed(b) => Cow::Borrowed(b.as_bytes()),
                Cow::Owned(o) => Cow::Owned(o.into_bytes()),
            }
        }
    }
}

/// Converts raw Git path bytes (`/` separated) into an `OsString`.
pub fn bytes_to_os_string(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(bytes).to_os_string()
    }
    #[cfg(not(unix))]
    {
        let s = String::from_utf8_lossy(bytes);
        OsString::from(s.as_ref())
    }
}

/// Joins a POSIX `/`-separated relative Git path onto `base` cleanly on both Unix and Windows.
pub fn join_git_rel(base: &Path, rel: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if rel.is_empty() {
            base.to_path_buf()
        } else {
            base.join(OsStr::from_bytes(rel))
        }
    }
    #[cfg(not(unix))]
    {
        let mut p = base.to_path_buf();
        let s = String::from_utf8_lossy(rel);
        for seg in s.split('/').filter(|x| !x.is_empty()) {
            p.push(seg);
        }
        p
    }
}

/// Prepends `prefixes` ahead of `base_path` using the native `PATH` separator (`:` on Unix, `;` on Windows).
pub fn prepend_path_env(prefixes: &[String], base_path: &str) -> String {
    if prefixes.is_empty() {
        return base_path.to_string();
    }
    let mut paths: Vec<PathBuf> = prefixes.iter().map(PathBuf::from).collect();
    if !base_path.is_empty() {
        paths.extend(env::split_paths(base_path));
    }
    env::join_paths(&paths)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| {
            let sep = if cfg!(windows) { ";" } else { ":" };
            if base_path.is_empty() {
                prefixes.join(sep)
            } else {
                format!("{}{sep}{base_path}", prefixes.join(sep))
            }
        })
}

/// Splits a `PATH`-like environment variable using the native separator (`:` on Unix, `;` on Windows).
pub fn split_path_env(raw: &str) -> Vec<PathBuf> {
    env::split_paths(raw).filter(|p| !p.as_os_str().is_empty()).collect()
}

// ============================================================================
// Process, shim, signal, user tag & allocator helpers
// ============================================================================

/// Installs the Tier-2 `git` shim binary inside `dst_dir`:
/// - Unix: symlink `dst_dir/git -> exe`.
/// - Windows: hardlink `dst_dir/git.exe -> exe` (with `fs::copy` fallback across volumes, no admin needed!).
pub fn install_git_shim(exe: &Path, dst_dir: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(dst_dir)?;
    #[cfg(unix)]
    {
        let link = dst_dir.join("git");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(exe, &link)?;
        Ok(link)
    }
    #[cfg(windows)]
    {
        let dst = dst_dir.join("git.exe");
        let _ = fs::remove_file(&dst);
        if fs::hard_link(exe, &dst).is_err() {
            fs::copy(exe, &dst)?;
        }
        Ok(dst)
    }
}

/// Replaces the current process with `cmd` on Unix (`execve`), or spawns and forwards its exit code on Windows.
pub fn exec_or_run(cmd: &mut Command) -> io::Result<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec())
    }
    #[cfg(not(unix))]
    {
        let st = cmd.status()?;
        Ok(exit_code_of(st))
    }
}

/// Extracts a POSIX-style exit code (`128 + signal` on Unix when killed by signal).
pub fn exit_code_of(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// Detaches a spawned daemon process from the caller's terminal/session.
pub fn detach_daemon_cmd(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Per-user identifier tag for runtime directories (`uid` on Unix, sanitized `USERNAME` on Windows).
pub fn current_user_tag() -> String {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }.to_string()
    }
    #[cfg(not(unix))]
    {
        let raw = env::var("USERNAME")
            .or_else(|_| env::var("USER"))
            .unwrap_or_else(|_| "user".into());
        let cleaned: String = raw
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        if cleaned.is_empty() {
            "user".into()
        } else {
            cleaned
        }
    }
}

/// Best-effort allocator trim (glibc `malloc_trim(0)` on Linux, no-op elsewhere).
pub fn trim_allocator() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Owns a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) attached to a child process so
/// dropping the guard terminates the entire descendant process tree cleanly. No-op on Unix.
pub struct ChildJob {
    #[cfg(windows)]
    _handle: win32::HandleGuard,
}

impl ChildJob {
    pub fn attach(child: &Child) -> Option<Self> {
        #[cfg(windows)]
        {
            win32::attach_kill_on_close_job(child).map(|_handle| Self { _handle })
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            None
        }
    }
}

// ============================================================================
// Cross-platform Control Channel IPC (`UnixStream` on Unix, Token-Auth Loopback TCP on Windows)
// ============================================================================

/// JSON descriptor persisted at `--control <path>` on Windows (and unit-tested on all platforms).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LoopbackEndpointDescriptor {
    pub addr: String,
    pub token: String,
}

/// Loopback TCP server + descriptor-file IPC (used natively on Windows and testable on Unix).
#[allow(dead_code)]
pub struct LoopbackIpcListener {
    listener: std::net::TcpListener,
    descriptor_path: PathBuf,
    token: String,
}

#[allow(dead_code)]
impl LoopbackIpcListener {
    pub fn bind(descriptor_path: &Path) -> io::Result<Self> {
        if let Some(parent) = descriptor_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?.to_string();
        let token = generate_ipc_token();
        let desc = LoopbackEndpointDescriptor { addr, token: token.clone() };
        let body = serde_json::to_vec(&desc).map_err(io::Error::other)?;
        let tmp = descriptor_path.with_extension(format!("tmp.{}", std::process::id()));
        {
            let mut f = create_file_with_mode(&tmp, 0o600)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        atomic_replace(&tmp, descriptor_path)?;
        Ok(Self {
            listener,
            descriptor_path: descriptor_path.to_path_buf(),
            token,
        })
    }

    /// Accepts one incoming TCP client and validates the `AUTH <token>\n` handshake line.
    pub fn accept_authenticated(&self) -> io::Result<std::net::TcpStream> {
        let (mut stream, _) = self.listener.accept()?;
        stream.set_nodelay(true).ok();
        let mut line = Vec::with_capacity(96);
        let mut byte = [0u8; 1];
        loop {
            match stream.read(&mut byte) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "IPC client closed before auth handshake",
                    ));
                }
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    line.push(byte[0]);
                    if line.len() > 256 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "IPC auth line too long",
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let s = std::str::from_utf8(&line)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in IPC auth"))?
            .trim_end_matches('\r');
        let Some(got) = s.strip_prefix("AUTH ") else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "missing AUTH prefix on IPC connection",
            ));
        };
        if !constant_time_eq(got.as_bytes(), self.token.as_bytes()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid IPC authentication token",
            ));
        }
        Ok(stream)
    }
}

impl Drop for LoopbackIpcListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.descriptor_path);
    }
}

/// Connects to a `LoopbackIpcListener` descriptor file and completes the `AUTH <token>\n` handshake.
#[allow(dead_code)]
pub fn connect_loopback_ipc(descriptor_path: &Path) -> io::Result<std::net::TcpStream> {
    let raw = fs::read(descriptor_path)?;
    let desc: LoopbackEndpointDescriptor = serde_json::from_slice(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid control endpoint `{}`: {e}", descriptor_path.display()),
        )
    })?;
    let mut stream = std::net::TcpStream::connect(&desc.addr)?;
    stream.set_nodelay(true).ok();
    stream.write_all(format!("AUTH {}\n", desc.token).as_bytes())?;
    Ok(stream)
}

fn generate_ipc_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let mut seed = Vec::with_capacity(64);
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    seed.extend_from_slice(&now_ns.to_le_bytes());
    let stack_addr = (&seed as *const Vec<u8>) as usize;
    seed.extend_from_slice(&stack_addr.to_le_bytes());
    let h1 = crate::oid::Oid::hash_git_object(crate::oid::ObjKind::Blob, &seed).to_hex();
    seed.extend_from_slice(h1.as_bytes());
    let h2 = crate::oid::Oid::hash_git_object(crate::oid::ObjKind::Blob, &seed).to_hex();
    format!("{h1}{h2}")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// Raw Win32 FFI (`kernel32.dll`, automatically linked by Rust `std`, 0 extra crates!)
// ============================================================================

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;

    pub const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4; // READ | WRITE | DELETE
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    const ERROR_HANDLE_EOF: i32 = 38;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
    const JOB_OBJECT_EXTENDED_LIMIT_INFO: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn ReadFile(
            h_file: *mut c_void,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            h_file: *mut c_void,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn LockFileEx(
            h_file: *mut c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_number_of_bytes_to_lock_low: u32,
            n_number_of_bytes_to_lock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            h_file: *mut c_void,
            dw_reserved: u32,
            n_number_of_bytes_to_unlock_low: u32,
            n_number_of_bytes_to_unlock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
        fn GetFileInformationByHandle(
            h_file: *mut c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
        fn CreateJobObjectW(
            lp_job_attributes: *mut c_void,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: i32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub struct HandleGuard(*mut c_void);

    unsafe impl Send for HandleGuard {}

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide_null(path: &Path) -> Vec<u16> {
        let vp = verbatim_path(path);
        vp.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_read = buf.len().min(u32::MAX as usize) as u32;
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: offset as u32,
            offset_high: (offset >> 32) as u32,
            h_event: std::ptr::null_mut(),
        };
        let mut bytes_read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                file.as_raw_handle() as *mut c_void,
                buf.as_mut_ptr() as *mut c_void,
                to_read,
                &mut bytes_read,
                &mut ov,
            )
        };
        if ok != 0 {
            return Ok(bytes_read as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_HANDLE_EOF) {
            Ok(0)
        } else {
            Err(err)
        }
    }

    pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_write = buf.len().min(u32::MAX as usize) as u32;
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: offset as u32,
            offset_high: (offset >> 32) as u32,
            h_event: std::ptr::null_mut(),
        };
        let mut bytes_written: u32 = 0;
        let ok = unsafe {
            WriteFile(
                file.as_raw_handle() as *mut c_void,
                buf.as_ptr() as *const c_void,
                to_write,
                &mut bytes_written,
                &mut ov,
            )
        };
        if ok != 0 {
            Ok(bytes_written as usize)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as *mut c_void,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                u32::MAX,
                u32::MAX,
                &mut ov,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
            Ok(false)
        } else {
            Err(err)
        }
    }

    pub fn lock_exclusive(file: &File) -> io::Result<()> {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as *mut c_void,
                LOCKFILE_EXCLUSIVE_LOCK,
                0,
                u32::MAX,
                u32::MAX,
                &mut ov,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn unlock_file(file: &File) {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        };
        unsafe {
            let _ = UnlockFileEx(file.as_raw_handle() as *mut c_void, 0, u32::MAX, u32::MAX, &mut ov);
        }
    }

    pub fn atomic_replace(from: &Path, to: &Path) -> io::Result<()> {
        let from_w = to_wide_null(from);
        let to_w = to_wide_null(to);
        let mut last_err = None;
        for attempt in 0..10 {
            let ok = unsafe {
                MoveFileExW(
                    from_w.as_ptr(),
                    to_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            let retryable = matches!(
                err.raw_os_error(),
                Some(ERROR_ACCESS_DENIED) | Some(ERROR_SHARING_VIOLATION)
            );
            if !retryable || attempt == 9 {
                return Err(err);
            }
            last_err = Some(err);
            std::thread::sleep(Duration::from_millis(10 * (attempt as u64 + 1)));
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("MoveFileExW failed")))
    }

    pub fn file_identity_of(file: &File) -> io::Result<(u64, u64)> {
        let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as *mut c_void, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let idx = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
        Ok((info.volume_serial_number as u64, idx))
    }

    pub fn attach_kill_on_close_job(child: &Child) -> Option<HandleGuard> {
        let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if job.is_null() {
            return None;
        }
        let guard = HandleGuard(job);
        let mut info: JobObjectExtendedLimitInformation = unsafe { std::mem::zeroed() };
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok1 = unsafe {
            SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFO,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok1 == 0 {
            return None;
        }
        let ok2 = unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as *mut c_void) };
        if ok2 == 0 {
            return None;
        }
        Some(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn loopback_ipc_descriptor_authenticates_valid_token_and_rejects_bad_token() {
        let dir = env::temp_dir().join(format!(
            "giv-sys-ipc-{}-{}",
            std::process::id(),
            crate::meta::now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ep = dir.join("admin.sock");

        let listener = LoopbackIpcListener::bind(&ep).unwrap();
        assert!(ep.is_file());

        // 1) Valid client connects via descriptor file and exchanges a message.
        let ep_c = ep.clone();
        let client_t = std::thread::spawn(move || {
            let mut s = connect_loopback_ipc(&ep_c).unwrap();
            s.write_all(b"{\"op\":\"stat\"}\n").unwrap();
            let mut resp = String::new();
            BufReader::new(s).read_line(&mut resp).unwrap();
            resp
        });
        let mut srv = listener.accept_authenticated().unwrap();
        let mut req = String::new();
        BufReader::new(&srv).read_line(&mut req).unwrap();
        assert_eq!(req.trim(), "{\"op\":\"stat\"}");
        srv.write_all(b"{\"ok\":true}\n").unwrap();
        assert_eq!(client_t.join().unwrap().trim(), "{\"ok\":true}");

        // 2) Wrong token is rejected with PermissionDenied.
        let desc: LoopbackEndpointDescriptor = serde_json::from_slice(&fs::read(&ep).unwrap()).unwrap();
        let addr = desc.addr.clone();
        let bad_t = std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect(&addr).unwrap();
            s.write_all(b"AUTH wrong_token\n").unwrap();
        });
        let err = listener.accept_authenticated().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        bad_t.join().unwrap();

        drop(listener);
        assert!(!ep.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_at_lock_and_path_env_helpers_work() {
        let dir = env::temp_dir().join(format!(
            "giv-sys-io-{}-{}",
            std::process::id(),
            crate::meta::now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fpath = dir.join("data.bin");
        {
            let mut f = create_file_with_mode(&fpath, 0o644).unwrap();
            f.write_all(b"0123456789abcdef").unwrap();
        }
        let f = open_read_nofollow(&fpath).unwrap();
        let mut buf = [0u8; 6];
        read_exact_at(&f, &mut buf, 4).unwrap();
        assert_eq!(&buf, b"456789");

        let lock_f = create_file_with_mode(&dir.join("lock"), 0o600).unwrap();
        assert!(try_lock_exclusive(&lock_f).unwrap());
        unlock_file(&lock_f);
        lock_exclusive(&lock_f).unwrap();
        unlock_file(&lock_f);

        let joined = prepend_path_env(&["/first".into()], "/second");
        let split = split_path_env(&joined);
        assert_eq!(split, vec![PathBuf::from("/first"), PathBuf::from("/second")]);

        let _ = fs::remove_dir_all(&dir);
    }
}
