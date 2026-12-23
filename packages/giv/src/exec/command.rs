//! Supervise the direct child and its output together. Pipe EOF is not a reliable
//! indication that the child exited: a grandchild may still own either writer.

use crate::sandbox::PreparedSandbox;
use std::io::{self, Read};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(10);

#[cfg(unix)]
struct Foreground(libc::pid_t);

#[cfg(unix)]
impl Foreground {
    // tcsetpgrp from the background would stop the caller with SIGTTOU.
    // Only async-signal-safe operations are allowed in the pre-exec hook.
    fn transfer(group: libc::pid_t) -> io::Result<()> {
        unsafe {
            let mut block = std::mem::zeroed();
            let mut old = std::mem::zeroed();
            libc::sigemptyset(&mut block);
            libc::sigaddset(&mut block, libc::SIGTTOU);
            let err = libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut old);
            if err != 0 {
                return Err(io::Error::from_raw_os_error(err));
            }
            let result = libc::tcsetpgrp(libc::STDIN_FILENO, group);
            let error = (result != 0).then(io::Error::last_os_error);
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            error.map_or(Ok(()), Err)
        }
    }

    fn hand_off(cmd: &mut Command) -> Option<Self> {
        use std::os::unix::process::CommandExt;
        unsafe {
            let group = libc::getpgrp();
            if libc::tcgetpgrp(libc::STDIN_FILENO) != group {
                return None;
            }
            // Transfer before the first read, not after spawn races the child.
            cmd.pre_exec(|| Self::transfer(libc::getpgrp()));
            Some(Self(group))
        }
    }
}

#[cfg(unix)]
impl Drop for Foreground {
    fn drop(&mut self) {
        let _ = Self::transfer(self.0);
    }
}

pub(crate) fn run(
    cmd: &mut Command,
    sandbox: Option<PreparedSandbox>,
    capture: bool,
    limit: Option<Duration>,
    forward_signals: bool,
) -> io::Result<(Output, bool)> {
    if capture {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    // Keep untimed interactive commands in the terminal's foreground group.
    let grouped = capture || limit.is_some();
    #[cfg(unix)]
    if grouped {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(target_os = "linux")]
    if grouped {
        // If even the supervisor is force-killed, do not leave the direct
        // command running. Check for death between fork and prctl as well.
        use std::os::unix::process::CommandExt;
        let parent = std::process::id() as i32;
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::EINTR));
                }
                Ok(())
            });
        }
    }
    #[cfg(unix)]
    let _foreground = if grouped && forward_signals {
        Foreground::hand_off(cmd)
    } else {
        None
    };
    super::check_cancelled()?;
    let mut child = cmd.spawn()?;
    drop(sandbox);
    let _job = crate::sys::ChildJob::attach(&child);
    let started = Instant::now();
    let pid = child.id() as i32;
    if forward_signals {
        super::EXEC_CHILD_PID.store(if grouped { -pid } else { pid }, Ordering::Release);
    }

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let result = (|| {
        if !grouped {
            return child.wait().map(Some);
        }
        loop {
            super::check_cancelled()?;
            if let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            let remaining = limit.map_or(TICK, |d| d.saturating_sub(started.elapsed()));
            if remaining.is_zero() {
                return Ok(None);
            }
            pump(&mut child, &mut stdout, &mut stderr, remaining.min(TICK))?;
        }
    })();
    if forward_signals {
        super::EXEC_CHILD_PID.store(0, Ordering::Release);
    }

    // Release descendants even on a normal exit or read error, before draining.
    #[cfg(unix)]
    if grouped {
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    #[cfg(windows)]
    drop(_job);
    let (status, timed_out) = match result {
        Ok(Some(status)) => (status, false),
        other => {
            let _ = child.kill();
            let status = child.wait()?;
            other?;
            (status, true)
        }
    };
    // A writer may even have left the process group. Only take available bytes,
    // and cap this loop in case it writes continuously.
    let drain = Instant::now();
    while capture
        && drain.elapsed() < Duration::from_millis(100)
        && pump(&mut child, &mut stdout, &mut stderr, Duration::ZERO)?
    {}
    Ok((Output { status, stdout, stderr }, timed_out))
}

fn read_chunk<R: Read>(pipe: &mut Option<R>, output: &mut Vec<u8>) -> io::Result<bool> {
    let mut bytes = [0; 32 * 1024];
    match pipe.as_mut().unwrap().read(&mut bytes) {
        Ok(0) => *pipe = None,
        Ok(n) => output.extend_from_slice(&bytes[..n]),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
        Err(e) => return Err(e),
    }
    Ok(true)
}

#[cfg(unix)]
fn pump(child: &mut Child, stdout: &mut Vec<u8>, stderr: &mut Vec<u8>, wait: Duration) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let descriptor = |fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut fds = [
        descriptor(child.stdout.as_ref().map_or(-1, AsRawFd::as_raw_fd)),
        descriptor(child.stderr.as_ref().map_or(-1, AsRawFd::as_raw_fd)),
    ];
    // We are the only reader on each pipe. POLLHUP also needs a read for any
    // buffered bytes before EOF, after which the descriptor is removed.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, wait.as_millis() as i32) };
    if n < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
        return Ok(true);
    }
    if fds[0].revents != 0 {
        read_chunk(&mut child.stdout, stdout)?;
    }
    if fds[1].revents != 0 {
        read_chunk(&mut child.stderr, stderr)?;
    }
    Ok(n > 0)
}

#[cfg(windows)]
fn pump(child: &mut Child, stdout: &mut Vec<u8>, stderr: &mut Vec<u8>, wait: Duration) -> io::Result<bool> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    fn ready<R: Read + AsRawHandle>(pipe: &mut Option<R>, output: &mut Vec<u8>) -> io::Result<bool> {
        #[link(name = "kernel32")]
        extern "system" {
            fn PeekNamedPipe(
                pipe: RawHandle,
                buf: *mut u8,
                size: u32,
                read: *mut u32,
                available: *mut u32,
                left: *mut u32,
            ) -> i32;
        }
        let Some(reader) = pipe.as_ref() else { return Ok(false) };
        let mut available = 0;
        let null = std::ptr::null_mut();
        if unsafe {
            PeekNamedPipe(
                reader.as_raw_handle(),
                null,
                0,
                null.cast(),
                &mut available,
                null.cast(),
            )
        } == 0
        {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::BrokenPipe {
                return Err(err);
            }
            *pipe = None;
        }
        if available > 0 {
            return read_chunk(pipe, output);
        }
        Ok(false)
    }
    let progress = ready(&mut child.stdout, stdout)? | ready(&mut child.stderr, stderr)?;
    if !progress && !wait.is_zero() {
        std::thread::sleep(wait);
    }
    Ok(progress)
}
