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
use crate::workspace::{materialize_tree_with_ctx, ReadCtx, ReadTrace};
use serde_json::{json, Value};
use std::env;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static EXEC_CHILD_PID: AtomicI32 = AtomicI32::new(0);
static EXEC_GOT_SIGNAL: AtomicI32 = AtomicI32::new(0);
static EXEC_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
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
    #[cfg(unix)]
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
    crate::sys::exit_code_of(status)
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
    pub trace_reads: bool,
    pub extra_fingerprint: Option<String>,
    pub workdir_rel: Option<String>,
    pub env_vars: Vec<(String, String)>,
    /// Optional gitignored dependency symlinks `(repo_rel_path, canonical_host_path)` to mount into writable scratch workspaces.
    pub link_deps: Vec<(String, PathBuf)>,
    pub timeout_secs: Option<u64>,
    pub cache_target: Option<String>,
    pub input_paths: Vec<String>,
    pub skip_if_cached: bool,
    pub record_obs: bool,
    pub json_output: bool,
    pub capture_output: bool,
    pub threads: usize,
    pub sandbox: crate::sandbox::SandboxPolicy,
    pub command: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ExecResult {
    pub cached: bool,
    pub mode: String,
    pub repo_dir: PathBuf,
    pub snapshot_id: Option<String>,
    pub commit_oid: crate::oid::Oid,
    pub tree_oid: crate::oid::Oid,
    pub input_digest: Option<crate::oid::Oid>,
    pub input_paths: Vec<String>,
    pub trace: Option<ReadTrace>,
    pub status: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub observation: Option<Observation>,
    pub stdout_tail: Option<String>,
    pub stderr_tail: Option<String>,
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
        #[cfg(unix)]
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

pub(crate) fn fuse_available() -> bool {
    #[cfg(not(unix))]
    {
        false
    }
    #[cfg(unix)]
    {
        if fs::OpenOptions::new().read(true).write(true).open("/dev/fuse").is_err() {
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
}

fn hostname_str() -> String {
    if let Ok(h) = fs::read_to_string("/proc/sys/kernel/hostname") {
        let t = h.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    env::var("HOSTNAME")
        .or_else(|_| env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".into())
}

pub(crate) fn make_unique_token(prefix: &str) -> String {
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
    crate::sys::install_git_shim(&exe, &shim_dir)?;
    let giv_dst = shim_dir.join(if cfg!(windows) { "giv.exe" } else { "giv" });
    let _ = fs::remove_file(&giv_dst);
    #[cfg(unix)]
    crate::sys::create_symlink(&exe, &giv_dst, false)?;
    #[cfg(windows)]
    if fs::hard_link(&exe, &giv_dst).is_err() {
        fs::copy(&exe, &giv_dst)?;
    }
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
    let json_output = opts.json_output;
    let target = opts.cache_target.clone();
    let res = run_exec_result(opts)?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "cached": res.cached,
                "mode": res.mode,
                "repo": res.repo_dir,
                "snapshot_id": res.snapshot_id,
                "commit_oid": res.commit_oid,
                "tree_oid": res.tree_oid,
                "input_digest": res.input_digest,
                "input_paths": res.input_paths,
                "trace": res.trace,
                "target": target,
                "status": res.status,
                "exit_code": res.exit_code,
                "duration_ms": res.duration_ms,
                "observation": res.observation,
                "stdout_tail": res.stdout_tail,
                "stderr_tail": res.stderr_tail,
            }))
            .unwrap()
        );
    } else if res.cached {
        if let (Some(t), Some(hit)) = (target.as_deref(), res.observation.as_ref()) {
            eprintln!(
                "giv exec: cache HIT for target={t} key={} (obs={} recorded_at={})",
                res.input_digest.unwrap_or(res.tree_oid).short(12),
                hit.id,
                hit.recorded_at
            );
        }
    }
    Ok(res.exit_code)
}

pub fn run_exec_result(opts: ExecOptions) -> io::Result<ExecResult> {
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

    if !opts.capture_output {
        install_exec_signal_handlers();
    }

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

    // 1. Content-addressed observation cache lookup:
    //    - If `trace_reads` is enabled, first evaluate Constructive Trace templates (O(deps))!
    //    - Otherwise fall back to static `--inputs` (+ optional `extra_fingerprint`) or full `tree_oid` lookup.
    let (mut input_digest, norm_inputs) = if !opts.input_paths.is_empty() || opts.extra_fingerprint.is_some() {
        let (base_d, norm) = if !opts.input_paths.is_empty() {
            crate::meta::compute_inputs_digest(&store, &tree_oid, &opts.input_paths)?
        } else {
            (tree_oid, Vec::new())
        };
        let d = if let Some(ref fp) = opts.extra_fingerprint {
            let mut buf = Vec::with_capacity(64 + fp.len());
            buf.extend_from_slice(b"giv-obs-fp-v1\n");
            buf.extend_from_slice(base_d.as_bytes());
            buf.push(0);
            buf.extend_from_slice(fp.as_bytes());
            crate::oid::Oid::hash_git_object(crate::oid::ObjKind::Blob, &buf)
        } else {
            base_d
        };
        (Some(d), norm)
    } else {
        (None, Vec::new())
    };
    if opts.skip_if_cached {
        if let Some(target) = opts.cache_target.as_deref() {
            if opts.trace_reads {
                if let Some((hit, tmpl)) = meta.lookup_constructive_cache(
                    &store,
                    &tree_oid,
                    target,
                    opts.extra_fingerprint.as_deref(),
                    false,
                )? {
                    return Ok(ExecResult {
                        cached: true,
                        mode: "trace_cache".into(),
                        repo_dir,
                        snapshot_id,
                        commit_oid,
                        tree_oid,
                        input_digest: Some(tmpl.trace_digest),
                        input_paths: tmpl.static_inputs.clone(),
                        trace: Some(ReadTrace {
                            read_files: tmpl.read_files,
                            listed_dirs: tmpl.listed_dirs,
                            missing_paths: tmpl.missing_paths,
                            truncated: false,
                        }),
                        status: hit.status.clone(),
                        exit_code: 0,
                        duration_ms: 0,
                        observation: Some(hit),
                        stdout_tail: None,
                        stderr_tail: None,
                    });
                }
            }
            if !opts.trace_reads || opts.extra_fingerprint.is_none() {
                let obs_list = match &input_digest {
                    Some(d) => meta.query_observations_by_inputs(d, Some(target)),
                    None => meta.query_observations(&tree_oid, Some(target)),
                };
                if let Some(hit) = obs_list.last().filter(|o| o.status == "pass") {
                    return Ok(ExecResult {
                        cached: true,
                        mode: "cache".into(),
                        repo_dir,
                        snapshot_id,
                        commit_oid,
                        tree_oid,
                        input_digest,
                        input_paths: norm_inputs,
                        trace: None,
                        status: hit.status.clone(),
                        exit_code: 0,
                        duration_ms: 0,
                        observation: Some(hit.clone()),
                        stdout_tail: None,
                        stderr_tail: None,
                    });
                }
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
            "trace_reads": opts.trace_reads,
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
                    "trace_reads": opts.trace_reads,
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
                    #[cfg(unix)]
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

    // 2b. Attach optional gitignored dependency symlinks (e.g. `node_modules`, `.venv`) into the ephemeral workspace.
    let mut link_bin_dirs: Vec<PathBuf> = Vec::new();
    if opts.writable && !opts.link_deps.is_empty() {
        for (rel, target) in &opts.link_deps {
            let dst = workdir.join(rel);
            if dst.symlink_metadata().is_err() {
                if let Some(parent) = dst.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = crate::sys::create_symlink(target, &dst, target.is_dir());
            }
            let bin_dir = target.join(".bin");
            if bin_dir.is_dir() && !link_bin_dirs.contains(&bin_dir) {
                link_bin_dirs.push(bin_dir);
            }
        }
    }

    // 3. Execute command with injected environment & optional Tier-2 git shim.
    let workdir_str = workdir.to_string_lossy().into_owned();
    let expand_ws = |raw: &str| -> String {
        raw.replace("${GIV_WS_ROOT}", &workdir_str)
            .replace("$GIV_WS_ROOT", &workdir_str)
    };
    let run_cwd = match &opts.workdir_rel {
        Some(rel) if !rel.is_empty() && rel != "." => workdir.join(expand_ws(rel)),
        _ => workdir.clone(),
    };
    let expanded_cmd: Vec<String> = opts.command.iter().map(|a| expand_ws(a)).collect();
    let mut cmd = Command::new(&expanded_cmd[0]);
    cmd.args(&expanded_cmd[1..]).current_dir(&run_cwd);

    let mut explicit_env: Vec<(String, String)> = vec![
        ("GIV_REPO".into(), repo_dir.to_string_lossy().into_owned()),
        ("GIV_TREE_OID".into(), tree_oid.to_hex()),
        ("GIV_COMMIT_OID".into(), commit_oid.to_hex()),
        ("GIV_WS_ROOT".into(), workdir_str.clone()),
        ("GIV_EXEC_MODE".into(), actual_mode.into()),
    ];
    for (k, v) in &opts.env_vars {
        explicit_env.push((k.clone(), expand_ws(v)));
    }
    if let Some(sid) = &snapshot_id {
        explicit_env.push(("GIV_SNAPSHOT_ID".into(), sid.clone()));
    }
    let mut path_prefixes: Vec<String> = Vec::new();
    let mut shim_dir_opt: Option<PathBuf> = None;
    if use_shim {
        let shim_dir = setup_shim_dir(&tmp_root)?;
        let real_git = git_shim::find_real_git();
        explicit_env.push(("GIV_REAL_GIT".into(), real_git.to_string_lossy().into_owned()));
        path_prefixes.push(shim_dir.to_string_lossy().into_owned());
        shim_dir_opt = Some(shim_dir);
    }
    for bin_dir in &link_bin_dirs {
        path_prefixes.push(bin_dir.to_string_lossy().into_owned());
    }

    let link_dep_targets: Vec<PathBuf> = opts.link_deps.iter().map(|(_, p)| p.clone()).collect();
    let sb_ctx = crate::sandbox::SandboxContext {
        workdir: &workdir,
        writable: opts.writable,
        scratch_root: &tmp_root,
        command_prog: &expanded_cmd[0],
        path_prefixes: &path_prefixes,
        link_dep_targets: &link_dep_targets,
        shim_dir: shim_dir_opt.as_deref(),
        daemon_sock: guard.daemon_sock.as_deref(),
    };
    let sandbox_guard = crate::sandbox::apply(&opts.sandbox, &sb_ctx, &mut cmd, &explicit_env)?;

    let started = Instant::now();
    let capture = opts.json_output || opts.capture_output;
    let (exit_code, stdout_tail, stderr_tail) = if capture {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let _child_job = crate::sys::ChildJob::attach(&child);
        drop(sandbox_guard);
        if !opts.capture_output {
            EXEC_CHILD_PID.store(child.id() as i32, Ordering::Release);
        }
        let code_out = if let Some(limit_secs) = opts.timeout_secs.filter(|&s| s > 0) {
            let mut stdout_r = child.stdout.take();
            let mut stderr_r = child.stderr.take();
            let out_t = std::thread::spawn(move || {
                let mut b = Vec::new();
                if let Some(mut s) = stdout_r.take() {
                    let _ = std::io::Read::read_to_end(&mut s, &mut b);
                }
                b
            });
            let err_t = std::thread::spawn(move || {
                let mut b = Vec::new();
                if let Some(mut s) = stderr_r.take() {
                    let _ = std::io::Read::read_to_end(&mut s, &mut b);
                }
                b
            });
            let deadline = Instant::now() + Duration::from_secs(limit_secs);
            let mut timed_out = false;
            let status = loop {
                if let Some(st) = child.try_wait()? {
                    break st;
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait()?;
                }
                std::thread::sleep(Duration::from_millis(25));
            };
            let out_b = out_t.join().unwrap_or_default();
            let mut err_b = err_t.join().unwrap_or_default();
            if timed_out {
                err_b.extend_from_slice(format!("\ngiv exec: timed out after {limit_secs}s\n").as_bytes());
                (124, Some(tail_utf8(&out_b, 16_384)), Some(tail_utf8(&err_b, 16_384)))
            } else {
                (exit_code_of(status), Some(tail_utf8(&out_b, 16_384)), Some(tail_utf8(&err_b, 16_384)))
            }
        } else {
            let out = child.wait_with_output()?;
            (
                exit_code_of(out.status),
                Some(tail_utf8(&out.stdout, 16_384)),
                Some(tail_utf8(&out.stderr, 16_384)),
            )
        };
        if !opts.capture_output {
            EXEC_CHILD_PID.store(0, Ordering::Release);
        }
        code_out
    } else {
        let mut child = cmd.spawn()?;
        let _child_job = crate::sys::ChildJob::attach(&child);
        drop(sandbox_guard);
        EXEC_CHILD_PID.store(child.id() as i32, Ordering::Release);
        let status = child.wait()?;
        EXEC_CHILD_PID.store(0, Ordering::Release);
        (exit_code_of(status), None, None)
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    let status_str = if exit_code == 0 { "pass" } else { "fail" };

    // 3b. Collect FUSE read-set trace BEFORE dropping `guard` (which removes the workspace).
    let captured_trace: Option<ReadTrace> = if opts.trace_reads {
        if let (Some(sock), Some(ws_name)) = (&guard.daemon_sock, &guard.ws_name) {
            rpc_call(sock, &json!({ "op": "ws_trace", "name": ws_name, "reset": false }))
                .ok()
                .map(|v| ReadTrace {
                    read_files: v["read_files"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                        .unwrap_or_default(),
                    listed_dirs: v["listed_dirs"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                        .unwrap_or_default(),
                    missing_paths: v["missing_paths"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                        .unwrap_or_default(),
                    truncated: v["truncated"].as_bool().unwrap_or(false),
                })
        } else {
            None
        }
    } else {
        None
    };

    // 4. Atomically record Constructive Trace template + observation if requested or --cache-target was supplied.
    let mut recorded_obs: Option<Observation> = None;
    let should_record = opts.record_obs || opts.cache_target.is_some();
    if should_record {
        let target = opts
            .cache_target
            .clone()
            .unwrap_or_else(|| opts.command.join(" "));
        let ts = now_unix();
        let ts_ms = crate::meta::now_unix_ms();

        if let Some(ref tr) = captured_trace {
            if !tr.truncated {
                let td = crate::meta::compute_trace_digest(
                    &store,
                    &tree_oid,
                    &target,
                    opts.extra_fingerprint.as_deref(),
                    &norm_inputs,
                    &tr.read_files,
                    &tr.listed_dirs,
                    &tr.missing_paths,
                )?;
                let tmpl = crate::meta::TraceTemplate {
                    target: target.clone(),
                    extra_fingerprint: opts.extra_fingerprint.clone(),
                    static_inputs: norm_inputs.clone(),
                    read_files: tr.read_files.clone(),
                    listed_dirs: tr.listed_dirs.clone(),
                    missing_paths: tr.missing_paths.clone(),
                    trace_digest: td,
                    recorded_at: ts,
                };
                meta.record_trace_template(&tmpl)?;
                input_digest = Some(td);
            }
        }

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
                "trace_counts": captured_trace.as_ref().map(|t| json!({
                    "read_files": t.read_files.len(),
                    "listed_dirs": t.listed_dirs.len(),
                    "missing_paths": t.missing_paths.len(),
                    "truncated": t.truncated,
                })),
            }),
        };
        recorded_obs = Some(meta.record_observation(obs)?);
    }

    // Explicit drop before returning so mount/temp dir cleanup completes cleanly.
    drop(guard);

    Ok(ExecResult {
        cached: false,
        mode: actual_mode.into(),
        repo_dir,
        snapshot_id,
        commit_oid,
        tree_oid,
        input_digest,
        input_paths: norm_inputs,
        trace: captured_trace,
        status: status_str.into(),
        exit_code,
        duration_ms,
        observation: recorded_obs,
        stdout_tail,
        stderr_tail,
    })
}
