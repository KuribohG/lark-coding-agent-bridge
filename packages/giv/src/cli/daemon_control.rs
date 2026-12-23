//! Daemon liveness and graceful-stop checks used by the human CLI.

use crate::daemon::rpc_exchange;
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_STOP_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const DEFAULT_STOP_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub(crate) struct StopTimeouts {
    pub probe: Duration,
    pub request: Duration,
    pub exit: Duration,
    pub poll: Duration,
}

impl Default for StopTimeouts {
    fn default() -> Self {
        Self {
            probe: DEFAULT_PROBE_TIMEOUT,
            request: DEFAULT_STOP_REQUEST_TIMEOUT,
            exit: DEFAULT_STOP_EXIT_TIMEOUT,
            poll: Duration::from_millis(50),
        }
    }
}

pub(crate) enum DaemonProbe {
    Running(Value),
    Stopped,
    Unknown(io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    AlreadyStopped,
    Stopped,
}

fn missing_socket(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
}

// Linux waits for space in the listener backlog inside connect(2). Set
// SO_SNDTIMEO before connecting so this wait also has a deadline.
#[cfg(target_os = "linux")]
fn connect_control(control: &Path, timeout: Duration) -> io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixStream;

    let path = control.as_os_str().as_bytes();
    // A zeroed sockaddr_un provides the terminating NUL for the pathname.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.is_empty() || path.contains(&0) || path.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid control socket path",
        ));
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (dst, byte) in addr.sun_path.iter_mut().zip(path) {
        *dst = *byte as libc::c_char;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // Transfer ownership immediately so every error path closes the socket.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    stream.set_write_timeout(Some(timeout))?;
    let len = std::mem::size_of_val(&addr) as libc::socklen_t;
    if unsafe { libc::connect(fd, std::ptr::from_ref(&addr).cast(), len) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stream)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn connect_control(control: &Path, timeout: Duration) -> io::Result<std::os::unix::net::UnixStream> {
    let stream = std::os::unix::net::UnixStream::connect(control)?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

#[cfg(unix)]
type ControlStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type ControlStream = std::net::TcpStream;

#[cfg(windows)]
fn connect_control(control: &Path, timeout: Duration) -> io::Result<ControlStream> {
    let stream = crate::sys::connect_loopback_ipc(control)?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

fn query(control: &Path, timeout: Duration) -> io::Result<Option<(ControlStream, Value)>> {
    let mut stream = match connect_control(control, timeout) {
        Ok(stream) => stream,
        Err(error) if missing_socket(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    stream.set_read_timeout(Some(timeout))?;
    let status = rpc_exchange(&mut stream, &json!({ "op": "stat" }))?;
    Ok(Some((stream, status)))
}

pub(crate) fn probe(control: &Path, timeout: Duration) -> DaemonProbe {
    match query(control, timeout) {
        Ok(Some((_, status))) => DaemonProbe::Running(status),
        Ok(None) => DaemonProbe::Stopped,
        Err(error) => DaemonProbe::Unknown(error),
    }
}

fn control_is_listening(control: &Path) -> io::Result<bool> {
    match connect_control(control, Duration::from_millis(1)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(error) if missing_socket(&error) => Ok(false),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("cannot inspect daemon control socket {}: {error}", control.display()),
        )),
    }
}

fn lock_file_is_free(path: &Path) -> io::Result<bool> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("cannot inspect daemon lock {}: {error}", path.display()),
            ))
        }
    };
    let free = crate::sys::try_lock_exclusive(&file)?;
    if free {
        crate::sys::unlock_file(&file);
    }
    Ok(free)
}

fn locks_released(control: &Path, state: &Path) -> io::Result<bool> {
    Ok(lock_file_is_free(&control.with_extension("lock"))? && lock_file_is_free(&state.join(".giv-state.lock"))?)
}

pub(crate) fn probe_registered(control: &Path, state: &Path) -> DaemonProbe {
    match probe(control, DEFAULT_PROBE_TIMEOUT) {
        DaemonProbe::Stopped => match locks_released(control, state) {
            Ok(true) => DaemonProbe::Stopped,
            Ok(false) => DaemonProbe::Unknown(io::Error::new(
                io::ErrorKind::WouldBlock,
                "daemon control is unavailable, but its locks are still active",
            )),
            Err(error) => DaemonProbe::Unknown(error),
        },
        other => other,
    }
}

#[cfg(target_os = "linux")]
fn original_peer(stream: &ControlStream) -> io::Result<impl Fn() -> io::Result<bool>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;

    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::other("missing daemon peer credentials"));
    }
    let pid = unsafe { cred.assume_init() }.pid;
    // An already-open proc file stays bound to this task even after PID reuse.
    let stat = std::fs::File::open(format!("/proc/{pid}/stat"))?;
    Ok(move || {
        let mut buf = [0; 4096];
        let n = match stat.read_at(&mut buf, 0) {
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(true),
            result => result?,
        };
        // comm is parenthesized and can itself contain ')' or spaces.
        let state = buf[..n]
            .rsplit(|&c| c == b')')
            .next()
            .and_then(|tail| tail.get(1))
            .ok_or_else(|| io::Error::other("invalid daemon process status"))?;
        Ok(matches!(state, b'Z' | b'X'))
    })
}

fn runtime_released(control: &Path, state: &Path, mount: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    if crate::daemon::is_mounted(mount)? {
        return Ok(false);
    }
    #[cfg(windows)]
    let _ = mount;
    Ok(locks_released(control, state)? && !control_is_listening(control)?)
}

fn wait_until_released(
    control: &Path,
    state: &Path,
    mount: &Path,
    timeouts: StopTimeouts,
    exited: impl Fn() -> io::Result<bool>,
) -> io::Result<()> {
    let deadline = Instant::now() + timeouts.exit;
    loop {
        if exited()? && runtime_released(control, state, mount)? {
            return Ok(());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "shutdown was accepted, but daemon process, control, locks, or mount did not exit within {:?}",
                    timeouts.exit
                ),
            ));
        };
        std::thread::sleep(remaining.min(timeouts.poll));
    }
}

pub(crate) fn stop(control: &Path, state: &Path, mount: &Path, timeouts: StopTimeouts) -> io::Result<StopOutcome> {
    let Some((mut stream, _)) = query(control, timeouts.probe)
        .map_err(|error| io::Error::new(error.kind(), format!("cannot determine daemon state: {error}")))?
    else {
        return if runtime_released(control, state, mount)? {
            Ok(StopOutcome::AlreadyStopped)
        } else {
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "daemon control is unavailable, but its locks or mount are still active; state is unknown",
            ))
        };
    };
    // Keep stat and shutdown on one connection. Never reconnect to a
    // possible replacement daemon if the original peer goes away.
    #[cfg(target_os = "linux")]
    let exited = original_peer(&stream)?;
    #[cfg(not(target_os = "linux"))]
    let exited = || Ok(true);
    stream.set_read_timeout(Some(timeouts.request))?;
    stream.set_write_timeout(Some(timeouts.request))?;
    rpc_exchange(&mut stream, &json!({ "op": "shutdown" }))
        .map_err(|error| io::Error::new(error.kind(), format!("daemon shutdown request failed: {error}")))?;
    drop(stream);
    wait_until_released(control, state, mount, timeouts, exited)?;
    Ok(StopOutcome::Stopped)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::mpsc;

    #[test]
    fn accepted_shutdown_times_out_while_peer_is_alive() {
        let path = Path::new("unused");
        let timeouts = StopTimeouts {
            exit: Duration::from_millis(25),
            ..Default::default()
        };
        let error = wait_until_released(path, path, path, timeouts, || Ok(false)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("shutdown was accepted"));
    }

    #[test]
    fn full_control_backlog_cannot_hang_stat() {
        let dir = std::env::temp_dir().join(format!("giv-backlog-{}", crate::meta::unique_suffix()));
        std::fs::create_dir(&dir).unwrap();
        let dir_fd = File::open(&dir).unwrap();
        let control = PathBuf::from(format!("/proc/self/fd/{}/test.sock", dir_fd.as_raw_fd()));
        let listener = UnixListener::bind(&control).unwrap();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _queued = ControlStream::connect(&control).unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(matches!(
                probe(&control, Duration::from_millis(100)),
                DaemonProbe::Unknown(_)
            ));
        });
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(listener);
        handle.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(result, Ok(true));
    }
}
