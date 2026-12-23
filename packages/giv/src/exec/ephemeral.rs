//! A private readonly daemon. Both exec and TAP must own it before the first
//! probe, including while an auto-mode fallback is still possible.

use crate::daemon::rpc_call_until;
use serde_json::json;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const STARTUP: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_millis(25);

pub(crate) struct Ephemeral {
    pub(crate) sock: PathBuf,
    child: Child,
    mount: PathBuf,
    ready: bool,
}

impl Ephemeral {
    pub(crate) fn start<T>(
        root: &Path,
        repo: &Path,
        threads: usize,
        setup: impl FnOnce(&Path, Instant) -> io::Result<T>,
    ) -> io::Result<(Self, T)> {
        let state = root.join("state");
        let mount = root.join("mnt");
        let sock = root.join("ro.sock");
        let log_path = root.join("givd.log");
        fs::create_dir_all(&state)?;
        fs::create_dir_all(&mount)?;
        let log = File::create(&log_path)?;
        let child = Command::new(std::env::current_exe()?)
            .args(["daemon", "--readonly", "--repo"])
            .arg(repo)
            .arg("--state")
            .arg(&state)
            .arg("--control")
            .arg(&sock)
            .args(["--threads", &threads.to_string()])
            .arg(&mount)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        let mut daemon = Self {
            sock,
            child,
            mount,
            ready: false,
        };
        let deadline = Instant::now() + STARTUP;
        daemon.wait_ready(&log_path, deadline)?;
        let result = setup(&daemon.sock, deadline)?;
        daemon.ready = true;
        Ok((daemon, result))
    }

    fn wait_ready(&mut self, log: &Path, deadline: Instant) -> io::Result<()> {
        loop {
            if super::EXEC_GOT_SIGNAL.load(Ordering::Relaxed) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "interrupted during givd startup",
                ));
            }
            if let Some(st) = self.child.try_wait()? {
                let tail = fs::read_to_string(log).unwrap_or_default();
                return Err(io::Error::other(format!(
                    "ephemeral givd exited early ({st}): {}",
                    tail.trim()
                )));
            }
            let now = Instant::now();
            if now >= deadline {
                let tail = fs::read_to_string(log).unwrap_or_default();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "ephemeral givd did not start in {}s: {}",
                        STARTUP.as_secs(),
                        tail.trim()
                    ),
                ));
            }
            // Leave opportunities to observe a signal or an early child exit.
            let probe = deadline.min(now + Duration::from_millis(500));
            if self.sock.exists() && rpc_call_until(&self.sock, &json!({"op":"stat"}), probe).is_ok() {
                return Ok(());
            }
            std::thread::sleep(TICK.min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    fn stop(&mut self, deadline: Instant) {
        if self.ready && matches!(self.child.try_wait(), Ok(None)) {
            let _ = rpc_call_until(&self.sock, &json!({"op":"shutdown"}), deadline);
            while Instant::now() < deadline {
                match self.child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => std::thread::sleep(TICK.min(deadline.saturating_duration_since(Instant::now()))),
                    Err(_) => break,
                }
            }
        }
        // A failed startup may never have started its accept loop. Do not
        // issue shutdown or grant another grace period in that case.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Ephemeral {
    fn drop(&mut self) {
        self.stop(Instant::now() + Duration::from_secs(3));
        #[cfg(unix)]
        {
            // Allow a short lazy detach even if startup exhausted its budget.
            let deadline = Instant::now() + Duration::from_secs(1);
            for helper in ["fusermount3", "fusermount"] {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let mut cmd = Command::new(helper);
                cmd.args(["-u", "-z"])
                    .arg(&self.mount)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if super::command::run(&mut cmd, None, false, Some(left), false)
                    .is_ok_and(|(out, timed_out)| !timed_out && out.status.success())
                {
                    break;
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    fn fixture(label: &str) -> (Ephemeral, UnixListener, PathBuf) {
        let root = std::env::temp_dir().join(format!("giv-{label}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let sock = root.join("ctl");
        let listener = UnixListener::bind(&sock).unwrap();
        let daemon = Ephemeral {
            sock,
            child: Command::new("sleep").arg("10").spawn().unwrap(),
            mount: root.join("mnt"),
            ready: false,
        };
        (daemon, listener, root)
    }

    fn assert_reaped(pid: u32) {
        let status = unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(status, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
    }

    #[test]
    fn unserved_listener_bounds_startup_and_reaps_before_fallback() {
        let (mut daemon, listener, root) = fixture("unserved");
        let pid = daemon.child.id();
        let start = Instant::now();
        let err = daemon
            .wait_ready(&root.join("log"), start + Duration::from_millis(150))
            .unwrap_err();
        drop(daemon);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_reaped(pid);
        // The deadline can expire between connect and the first write.
        // Verify the wire protocol independently of this short timeout.
        drop(listener);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_probes_stat_and_failed_setup_skips_shutdown() {
        let (mut daemon, listener, root) = fixture("probe");
        let pid = daemon.child.id();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            assert_eq!(request.trim(), r#"{"op":"stat"}"#);
            stream.write_all(b"{\"ok\":true}\n").unwrap();
            listener
        });
        daemon
            .wait_ready(&root.join("log"), Instant::now() + Duration::from_secs(3))
            .unwrap();
        let listener = server.join().unwrap();
        drop(daemon);
        assert_reaped(pid);
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn full_control_backlog_does_not_block_connect() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (daemon, listener, root) = fixture("backlog");
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _queued = UnixStream::connect(&daemon.sock).unwrap();
        // Close the listener even if a regression blocks connect.
        let (tx, rx) = std::sync::mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            let _ = rx.recv_timeout(Duration::from_secs(2));
            drop(listener);
        });
        let start = Instant::now();
        let err = rpc_call_until(&daemon.sock, &json!({"op":"stat"}), start + Duration::from_millis(150)).unwrap_err();
        let _ = tx.send(());
        watchdog.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(daemon);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ready_daemon_that_stalls_during_shutdown_is_reaped() {
        let (mut daemon, listener, root) = fixture("shutdown");
        let pid = daemon.child.id();
        let server = std::thread::spawn(move || {
            for op in ["stat", "shutdown"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                assert_eq!(line.trim(), json!({"op": op}).to_string());
                if op == "stat" {
                    stream.write_all(b"{\"ok\":true}\n").unwrap();
                } else {
                    // Keep making partial progress. Per-read timeouts alone
                    // would let this response stretch past the shutdown budget.
                    for _ in 0..100 {
                        if stream.write_all(b" ").is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        });
        daemon
            .wait_ready(&root.join("log"), Instant::now() + Duration::from_secs(2))
            .unwrap();
        daemon.ready = true;
        let start = Instant::now();
        daemon.stop(start + Duration::from_millis(150));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_reaped(pid);
        server.join().unwrap();
        drop(daemon);
        fs::remove_dir_all(root).unwrap();
    }
}
