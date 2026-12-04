//! CitC + TAP-style snapshot execution runner (`giv exec`).
//!
//! Runs an arbitrary build/test command against an immutable `snap_id` (or commit `--rev`) on any node
//! sharing `<repo.giv>` (local disk, 3FS, Weka):
//! 1. Checks content-addressed observation cache (`meta/obs/<aa>/<tree_oid>/`) when `--skip-if-cached`.
//! 2. Selects the fastest available execution isolation:
//!    - `--daemon-socket <sock>`: reuses a persistent node-local `--readonly` `givd` (~15 ms mount, zero copy).
//!    - `--mode fuse` (or `auto` with `/dev/fuse` + `fusermount3`): spawns an ephemeral `--readonly` `givd`
//!      under `/tmp` with optional local scratch writable overlay (`--writable`).
//!    - `--mode materialize` (or `auto` fallback when `/dev/fuse` is absent, e.g. DSec containers):
//!      parallel-materializes the exact `tree_oid` into a scratch directory under `/tmp`.
//! 3. Injects `GIV_REPO`, `GIV_SNAPSHOT_ID`, `GIV_TREE_OID`, `GIV_COMMIT_OID`, `GIV_EXEC_MODE` and
//!    (in FUSE modes) the Tier-2 read-only `git` shim on `PATH`.
//! 4. Atomically records a lock-free observation (`pass`/`fail`, duration, exit code, host) back into
//!    `<repo.giv>/meta/obs/`.

use crate::daemon::rpc_call;
use crate::git_shim;
use crate::lfs::LfsStore;
use crate::meta::{now_unix, process_nonce, MetaStore, Observation};
use crate::store::ObjectStore;
use crate::submodule::SubmoduleRegistry;
use crate::workspace::{materialize_tree_with_ctx, ReadCtx};
use serde_json::{json, Value};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::symlink;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static EXEC_CHILD_PID: AtomicI32 = AtomicI32::new(0);
static EXEC_GOT_SIGNAL: AtomicI32 = AtomicI32::new(0);
static EXEC_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

extern "C" fn exec_signal_handler(sig: libc::c_int) {
    EXEC_GOT_SIGNAL.store(sig, Ordering::Relaxed);
    let pid = EXEC_CHILD_PID.load(Ordering::Relaxed);
    if pid > 0 {
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn install_exec_signal_handlers() {
    EXEC_GOT_SIGNAL.store(0, Ordering::Relaxed);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = exec_signal_handler as *const () as usize;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecMode {
    Auto,
    Fuse,
    Materialize,
}

impl ExecMode {
    pub fn parse(s: &str) -> io::Result<Self> {
        match s {
            "auto" => Ok(ExecMode::Auto),
            "fuse" => Ok(ExecMode::Fuse),
            "materialize" => Ok(ExecMode::Materialize),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid --mode `{other}` (expected auto, fuse, or materialize)"),
            )),
        }
    }
}

pub struct ExecOptions {
    pub repo_dir: PathBuf,
    pub snapshot_id: Option<String>,
    pub rev: Option<String>,
    pub mode: ExecMode,
    pub daemon_socket: Option<PathBuf>,
    pub writable: bool,
    pub cache_target: Option<String>,
    pub input_paths: Vec<String>,
    pub skip_if_cached: bool,
    pub record_obs: bool,
    pub json_output: bool,
    pub threads: usize,
    pub command: Vec<String>,
}

struct ExecGuard {
    daemon_sock: Option<PathBuf>,
    ws_name: Option<String>,
    ephemeral_child: Option<Child>,
    ephemeral_mount: Option<PathBuf>,
    tmp_dir: Option<PathBuf>,
}

impl Drop for ExecGuard {
    fn drop(&mut self) {
        if let (Some(sock), Some(ws)) = (&self.daemon_sock, &self.ws_name) {
            let _ = rpc_call(sock, &json!({ "op": "ws_remove", "name": ws }));
        }
        if let Some(mut child) = self.ephemeral_child.take() {
            if let Some(sock) = &self.daemon_sock {
                let _ = rpc_call(sock, &json!({ "op": "shutdown" }));
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if let Some(mnt) = &self.ephemeral_mount {
            for helper in ["fusermount3", "fusermount"] {
                if Command::new(helper)
                    .args(["-u", "-z"])
                    .arg(mnt)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
                {
                    break;
                }
            }
        }
        if let Some(dir) = &self.tmp_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn fuse_available() -> bool {
    if OpenOptions::new().read(true).write(true).open("/dev/fuse").is_err() {
        return false;
    }
    let path_var = env::var_os("PATH").unwrap_or_default();
    for dir in env::split_paths(&path_var) {
        if dir.join("fusermount3").exists() || dir.join("fusermount").exists() {
            return true;
        }
    }
    false
}

fn hostname_str() -> String {
    if let Ok(h) = fs::read_to_string("/proc/sys/kernel/hostname") {
        let t = h.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    env::var("HOSTNAME").unwrap_or_else(|_| "unknown".into())
}

fn make_unique_token(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = EXEC_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{prefix}-{}-{:x}-{seq}-{:x}",
        std::process::id(),
        process_nonce() & 0xffff_ffff,
        nanos & 0xffff_ffff_ffff
    )
}

fn setup_shim_dir(base_tmp: &Path) -> io::Result<PathBuf> {
    let shim_dir = base_tmp.join("shim");
    fs::create_dir_all(&shim_dir)?;
    let exe = env::current_exe()?;
    let git_link = shim_dir.join("git");
    let giv_link = shim_dir.join("giv");
    let _ = fs::remove_file(&git_link);
    let _ = fs::remove_file(&giv_link);
    symlink(&exe, &git_link)?;
    symlink(&exe, &giv_link)?;
    Ok(shim_dir)
}

fn tail_utf8(bytes: &[u8], max_bytes: usize) -> String {
    let slice = if bytes.len() > max_bytes {
        &bytes[bytes.len() - max_bytes..]
    } else {
        bytes
    };
    String::from_utf8_lossy(slice).into_owned()
}

pub fn run_exec(opts: ExecOptions) -> io::Result<i32> {
    if opts.command.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "giv exec requires `-- <command> [args...]`",
        ));
    }
    if opts.skip_if_cached && opts.cache_target.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--skip-if-cached requires --cache-target <target>",
        ));
    }

    install_exec_signal_handlers();

    let repo_dir = fs::canonicalize(&opts.repo_dir).unwrap_or_else(|_| opts.repo_dir.clone());
    let meta = MetaStore::open_readonly(&repo_dir)?;
    let base_git = meta.config().base_git_dir.map(PathBuf::from);
    let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())?;
    let submodules = SubmoduleRegistry::open(Some(&repo_dir), base_git.as_deref());
    let lfs = LfsStore::open(Some(&repo_dir), base_git.as_deref());
    let read_ctx = ReadCtx {
        store: &store,
        submodules: &submodules,
        lfs: &lfs,
    };

    let (commit_oid, tree_oid, snapshot_id) = if let Some(sid) = &opts.snapshot_id {
        let snap = meta.get_snapshot(sid).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("snapshot `{sid}` not found in {}", repo_dir.display()),
            )
        })?;
        let tree = snap.tree_oid.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("snapshot `{sid}` has no materialized tree_oid (re-create without --no-tree)"),
            )
        })?;
        (snap.base_commit, tree, Some(snap.id))
    } else {
        let rev_spec = opts.rev.as_deref().unwrap_or("main");
        let cid = meta
            .resolve_named(rev_spec)
            .or_else(|| store.resolve_oid_prefix(rev_spec).ok().flatten())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("revision `{rev_spec}` not found in {}", repo_dir.display()),
                )
            })?;
        let tree = store.commit_tree(&cid)?;
        (cid, tree, None)
    };

    // 1. Content-addressed observation cache lookup (input-subset digest when `--inputs` supplied, else full `tree_oid`).
    let (input_digest, norm_inputs) = if !opts.input_paths.is_empty() {
        let (d, norm) = crate::meta::compute_inputs_digest(&store, &tree_oid, &opts.input_paths)?;
        (Some(d), norm)
    } else {
        (None, Vec::new())
    };
    if opts.skip_if_cached {
        if let Some(target) = opts.cache_target.as_deref() {
            let obs_list = match &input_digest {
                Some(d) => meta.query_observations_by_inputs(d, Some(target)),
                None => meta.query_observations(&tree_oid, Some(target)),
            };
            if let Some(hit) = obs_list.last().filter(|o| o.status == "pass") {
                if opts.json_output {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "cached": true,
                            "mode": "cache",
                            "repo": repo_dir,
                            "snapshot_id": snapshot_id,
                            "commit_oid": commit_oid,
                            "tree_oid": tree_oid,
                            "input_digest": input_digest,
                            "input_paths": norm_inputs,
                            "target": target,
                            "status": "pass",
                            "exit_code": 0,
                            "duration_ms": 0,
                            "observation": hit,
                        }))
                        .unwrap()
                    );
                } else {
                    eprintln!(
                        "giv exec: cache HIT for target={target} key={} (obs={} recorded_at={})",
                        input_digest.unwrap_or(tree_oid).short(12),
                        hit.id,
                        hit.recorded_at
                    );
                }
                return Ok(0);
            }
        }
    }

    // 2. Choose execution mode and prepare workspace directory.
    let tmp_root = env::temp_dir().join(make_unique_token("giv-exec"));
    fs::create_dir_all(&tmp_root)?;
    let mut guard = ExecGuard {
        daemon_sock: None,
        ws_name: None,
        ephemeral_child: None,
        ephemeral_mount: None,
        tmp_dir: Some(tmp_root.clone()),
    };

    let mut use_shim = false;
    let (workdir, actual_mode) = if let Some(sock) = &opts.daemon_socket {
        let ws_name = make_unique_token("exec");
        let mut req = json!({
            "op": "ws_create",
            "name": ws_name,
            "readonly": !opts.writable,
            "scratch": opts.writable,
        });
        if let Some(sid) = &snapshot_id {
            req["snapshot"] = Value::String(sid.clone());
        } else {
            req["base"] = Value::String(commit_oid.to_hex());
        }
        let resp = rpc_call(sock, &req)?;
        let ws_path = resp["path"]
            .as_str()
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::other("ws_create returned no path"))?;
        guard.daemon_sock = Some(sock.clone());
        guard.ws_name = Some(ws_name);
        use_shim = true;
        (ws_path, "daemon")
    } else {
        let want_fuse = match opts.mode {
            ExecMode::Fuse => true,
            ExecMode::Materialize => false,
            ExecMode::Auto => fuse_available(),
        };
        if want_fuse {
            if !fuse_available() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "--mode fuse requested, but /dev/fuse or fusermount3 is unavailable",
                ));
            }
            let mut start_ephemeral = || -> io::Result<PathBuf> {
                let state_dir = tmp_root.join("state");
                let mnt_dir = tmp_root.join("mnt");
                let sock = tmp_root.join("ro.sock");
                let log_path = tmp_root.join("givd.log");
                fs::create_dir_all(&state_dir)?;
                fs::create_dir_all(&mnt_dir)?;
                let log_out = File::create(&log_path)?;
                let log_err = log_out.try_clone()?;

                let exe = env::current_exe()?;
                let child = Command::new(&exe)
                    .args(["daemon", "--readonly", "--repo"])
                    .arg(&repo_dir)
                    .arg("--state")
                    .arg(&state_dir)
                    .arg("--control")
                    .arg(&sock)
                    .args(["--threads", &opts.threads.clamp(2, 32).to_string()])
                    .arg(&mnt_dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(log_out))
                    .stderr(Stdio::from(log_err))
                    .spawn()?;

                // Register child & mount on guard immediately so startup timeout/error/SIGINT never leaks them!
                guard.ephemeral_child = Some(child);
                guard.ephemeral_mount = Some(mnt_dir.clone());
                guard.daemon_sock = Some(sock.clone());

                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    if EXEC_GOT_SIGNAL.load(Ordering::Relaxed) != 0 {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted during givd startup"));
                    }
                    if sock.exists() && rpc_call(&sock, &json!({ "op": "stat" })).is_ok() {
                        break;
                    }
                    if let Some(st) = guard.ephemeral_child.as_mut().unwrap().try_wait()? {
                        let tail = fs::read_to_string(&log_path).unwrap_or_default();
                        return Err(io::Error::other(format!(
                            "ephemeral givd exited early ({st}): {}",
                            tail.trim()
                        )));
                    }
                    if Instant::now() >= deadline {
                        let tail = fs::read_to_string(&log_path).unwrap_or_default();
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("ephemeral givd did not start in 30s: {}", tail.trim()),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }

                let ws_name = make_unique_token("exec");
                let mut req = json!({
                    "op": "ws_create",
                    "name": ws_name,
                    "readonly": !opts.writable,
                    "scratch": opts.writable,
                });
                if let Some(sid) = &snapshot_id {
                    req["snapshot"] = Value::String(sid.clone());
                } else {
                    req["base"] = Value::String(commit_oid.to_hex());
                }
                let resp = rpc_call(&sock, &req)?;
                let ws_path = resp["path"]
                    .as_str()
                    .map(PathBuf::from)
                    .ok_or_else(|| io::Error::other("ws_create returned no path"))?;
                guard.ws_name = Some(ws_name);
                Ok(ws_path)
            };

            match start_ephemeral() {
                Ok(ws_path) => {
                    use_shim = true;
                    (ws_path, "fuse")
                }
                Err(e) if opts.mode == ExecMode::Auto && EXEC_GOT_SIGNAL.load(Ordering::Relaxed) == 0 => {
                    log::warn!("giv exec: ephemeral FUSE unavailable ({e}); falling back to materialize");
                    // Tear down any partial ephemeral child/mount before materializing.
                    if let Some(mut c) = guard.ephemeral_child.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    if let Some(m) = guard.ephemeral_mount.take() {
                        for helper in ["fusermount3", "fusermount"] {
                            let _ = Command::new(helper)
                                .args(["-u", "-z"])
                                .arg(&m)
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status();
                        }
                    }
                    guard.daemon_sock = None;
                    guard.ws_name = None;
                    let src_dir = tmp_root.join("src");
                    materialize_tree_with_ctx(&read_ctx, &tree_oid, &src_dir, opts.threads)?;
                    (src_dir, "materialize")
                }
                Err(e) => return Err(e),
            }
        } else {
            let src_dir = tmp_root.join("src");
            materialize_tree_with_ctx(&read_ctx, &tree_oid, &src_dir, opts.threads)?;
            (src_dir, "materialize")
        }
    };

    // 3. Execute command with injected environment & optional Tier-2 git shim.
    let mut cmd = Command::new(&opts.command[0]);
    cmd.args(&opts.command[1..])
        .current_dir(&workdir)
        .env("GIV_REPO", &repo_dir)
        .env("GIV_TREE_OID", tree_oid.to_hex())
        .env("GIV_COMMIT_OID", commit_oid.to_hex())
        .env("GIV_EXEC_MODE", actual_mode);
    if let Some(sid) = &snapshot_id {
        cmd.env("GIV_SNAPSHOT_ID", sid);
    }
    if use_shim {
        let shim_dir = setup_shim_dir(&tmp_root)?;
        let real_git = git_shim::find_real_git();
        cmd.env("GIV_REAL_GIT", &real_git);
        let cur_path = env::var("PATH").unwrap_or_default();
        let new_path = if cur_path.is_empty() {
            shim_dir.to_string_lossy().into_owned()
        } else {
            format!("{}:{cur_path}", shim_dir.display())
        };
        cmd.env("PATH", new_path);
    }

    let started = Instant::now();
    let (exit_code, stdout_tail, stderr_tail) = if opts.json_output {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = cmd.spawn()?;
        EXEC_CHILD_PID.store(child.id() as i32, Ordering::Release);
        let out = child.wait_with_output()?;
        EXEC_CHILD_PID.store(0, Ordering::Release);
        let code = exit_code_of(out.status);
        (code, Some(tail_utf8(&out.stdout, 16_384)), Some(tail_utf8(&out.stderr, 16_384)))
    } else {
        let mut child = cmd.spawn()?;
        EXEC_CHILD_PID.store(child.id() as i32, Ordering::Release);
        let status = child.wait()?;
        EXEC_CHILD_PID.store(0, Ordering::Release);
        (exit_code_of(status), None, None)
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    let status_str = if exit_code == 0 { "pass" } else { "fail" };

    // 4. Atomically record observation if requested or --cache-target was supplied.
    let mut recorded_obs: Option<Observation> = None;
    let should_record = opts.record_obs || opts.cache_target.is_some();
    if should_record {
        let target = opts
            .cache_target
            .clone()
            .unwrap_or_else(|| opts.command.join(" "));
        let ts = now_unix();
        let ts_ms = crate::meta::now_unix_ms();
        let obs = Observation {
            id: crate::meta::make_obs_id(&tree_oid, &target),
            tree_oid,
            input_digest,
            input_paths: norm_inputs.clone(),
            snapshot_id: snapshot_id.clone(),
            change_id: None,
            target,
            status: status_str.into(),
            duration_ms,
            recorded_at: ts,
            recorded_at_ms: ts_ms,
            meta: json!({
                "exit_code": exit_code,
                "mode": actual_mode,
                "host": hostname_str(),
                "command": opts.command,
            }),
        };
        recorded_obs = Some(meta.record_observation(obs)?);
    }

    // Explicit drop before printing final output so mount/temp dir cleanup completes before exit.
    drop(guard);

    if opts.json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "cached": false,
                "mode": actual_mode,
                "repo": repo_dir,
                "snapshot_id": snapshot_id,
                "commit_oid": commit_oid,
                "tree_oid": tree_oid,
                "input_digest": input_digest,
                "input_paths": norm_inputs,
                "target": opts.cache_target,
                "status": status_str,
                "exit_code": exit_code,
                "duration_ms": duration_ms,
                "observation": recorded_obs,
                "stdout_tail": stdout_tail,
                "stderr_tail": stderr_tail,
            }))
            .unwrap()
        );
    }

    Ok(exit_code)
}
