//! Zero-sudo hermetic sandbox for `giv exec` and `giv tap`.
//!
//! Designed for unprivileged Linux containers where `userns`/`bwrap` may be blocked by
//! `kernel.apparmor_restrict_unprivileged_userns = 1` and `CapEff = 0`.
//!
//! Modes:
//! - `off`:    No sandboxing (default, 100% backwards-compatible).
//! - `env`:    Clears inherited environment (`env_clear`), isolates `HOME` / `TMPDIR` / `XDG_*`
//!             into per-run scratch directories, and passes through only baseline runtime variables,
//!             declared `watch_env` keys, and explicit target `env` entries.
//! - `strict`: Everything in `env` PLUS kernel-enforced restrictions applied strictly to the child
//!             process in `Command::pre_exec` (100% async-signal-safe, zero sudo, zero userns):
//!             1. **Linux Landlock LSM (ABI v1..v4+)**: filesystem allowlist restricted to the
//!                ephemeral workspace, isolated scratch `TMPDIR`/`HOME`, baseline system runtime
//!                paths, auto-detected toolchain prefixes (never ascending into `$HOME`), declared
//!                `link_deps` / `extra_fingerprints`, and explicit `sandbox_ro` / `sandbox_rw` paths.
//!             2. **Network isolation (`SandboxNet::Deny`, default in `strict`)**:
//!                Landlock ABI v4 TCP `bind`/`connect` denial + Seccomp-BPF filter blocking
//!                `socket(AF_INET, ...)` and `socket(AF_INET6, ...)` with `EACCES` (covering TCP,
//!                UDP, and raw IP while keeping `AF_UNIX` IPC intact).

use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    #[default]
    Off,
    Env,
    Strict,
}

impl SandboxMode {
    pub fn parse(s: &str) -> io::Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" => Ok(SandboxMode::Off),
            "env" => Ok(SandboxMode::Env),
            "strict" => Ok(SandboxMode::Strict),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid sandbox mode `{other}` (expected off, env, or strict)"),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SandboxMode::Off => "off",
            SandboxMode::Env => "env",
            SandboxMode::Strict => "strict",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxNet {
    #[default]
    Deny,
    Allow,
}

impl SandboxNet {
    pub fn parse(s: &str) -> io::Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "deny" | "off" | "none" => Ok(SandboxNet::Deny),
            "allow" | "on" | "host" => Ok(SandboxNet::Allow),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid sandbox_net `{other}` (expected deny or allow)"),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SandboxNet::Deny => "deny",
            SandboxNet::Allow => "allow",
        }
    }
}

#[derive(Clone, Debug, Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    pub net: SandboxNet,
    /// Host env vars explicitly allowed through in `env` / `strict` mode (e.g. `watch_env`).
    pub pass_env: Vec<String>,
    /// Extra host paths granted read-only (+execute) access in `strict` mode.
    pub extra_ro: Vec<PathBuf>,
    /// Extra host paths granted read-write (+execute) access in `strict` mode.
    pub extra_rw: Vec<PathBuf>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct SandboxContext<'a> {
    pub workdir: &'a Path,
    pub writable: bool,
    /// Per-run ephemeral scratch root where isolated `sandbox-tmp` & `sandbox-home` are created.
    pub scratch_root: &'a Path,
    pub command_prog: &'a str,
    pub path_prefixes: &'a [String],
    pub link_dep_targets: &'a [PathBuf],
    pub shim_dir: Option<&'a Path>,
    pub daemon_sock: Option<&'a Path>,
}

/// Holds kernel resources (such as the pre-built Landlock ruleset fd) alive across `Command::spawn()`.
pub struct PreparedSandbox {
    #[cfg(target_os = "linux")]
    _ruleset_fd: Option<OwnedFd>,
}

const BASELINE_PASS_ENV: &[&str] = &[
    "LD_LIBRARY_PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TERM",
    "USER",
    "LOGNAME",
    "PYTHONIOENCODING",
    "PYTHONUTF8",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NO_COLOR",
    "FORCE_COLOR",
];

#[cfg(target_os = "linux")]
const SYSTEM_RO_PATHS: &[&str] = &[
    "/usr",
    "/lib",
    "/lib64",
    "/lib32",
    "/bin",
    "/sbin",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/alternatives",
    "/etc/localtime",
    "/etc/timezone",
    "/etc/nsswitch.conf",
    "/etc/passwd",
    "/etc/group",
    "/etc/hosts",
    "/etc/resolv.conf",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/proc",
    "/sys/devices/system/cpu",
    "/sys/fs/cgroup",
    "/dev/urandom",
    "/dev/random",
    "/dev/fd",
    "/dev/stdin",
    "/dev/stdout",
    "/dev/stderr",
];

#[cfg(target_os = "linux")]
const SYSTEM_RW_PATHS: &[&str] = &["/dev/null", "/dev/zero", "/dev/tty", "/dev/shm"];

/// Configures `cmd` environment and (for `strict` mode on Linux) prepares Landlock + Seccomp-BPF
/// kernel sandboxing to be enforced in the child process via `pre_exec`.
///
/// The returned `PreparedSandbox` MUST stay alive until `cmd.spawn()` has returned.
pub fn apply(
    policy: &SandboxPolicy,
    ctx: &SandboxContext<'_>,
    cmd: &mut Command,
    explicit_env: &[(String, String)],
) -> io::Result<Option<PreparedSandbox>> {
    let cur_path = env::var("PATH").unwrap_or_default();
    let effective_path = crate::sys::prepend_path_env(ctx.path_prefixes, &cur_path);

    if policy.mode == SandboxMode::Off {
        for (k, v) in explicit_env {
            cmd.env(k, v);
        }
        if !ctx.path_prefixes.is_empty() {
            cmd.env("PATH", &effective_path);
        }
        return Ok(None);
    }

    // Create isolated per-run HOME & TMPDIR inside scratch_root so tests cannot silently depend
    // on `~/.gitconfig`, `~/.npmrc`, `~/.cache`, or shared `/tmp` state.
    let sandbox_tmp = ctx.scratch_root.join("sandbox-tmp");
    let sandbox_home = ctx.scratch_root.join("sandbox-home");
    let xdg_cache = sandbox_home.join(".cache");
    let xdg_config = sandbox_home.join(".config");
    let xdg_data = sandbox_home.join(".local/share");
    fs::create_dir_all(&sandbox_tmp)?;
    fs::create_dir_all(&xdg_cache)?;
    fs::create_dir_all(&xdg_config)?;
    fs::create_dir_all(&xdg_data)?;

    cmd.env_clear();
    if !effective_path.is_empty() {
        cmd.env("PATH", &effective_path);
    }
    for key in BASELINE_PASS_ENV {
        if let Ok(val) = env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("HOME", &sandbox_home);
    cmd.env("TMPDIR", &sandbox_tmp);
    cmd.env("TMP", &sandbox_tmp);
    cmd.env("TEMP", &sandbox_tmp);
    cmd.env("XDG_CACHE_HOME", &xdg_cache);
    cmd.env("XDG_CONFIG_HOME", &xdg_config);
    cmd.env("XDG_DATA_HOME", &xdg_data);

    // Pass through explicitly declared `watch_env` keys from host env.
    for key in &policy.pass_env {
        if let Ok(val) = env::var(key) {
            cmd.env(key, val);
        }
    }
    // Explicit target / giv env entries take highest precedence.
    for (k, v) in explicit_env {
        cmd.env(k, v);
    }
    if !ctx.path_prefixes.is_empty() {
        // Re-ensure PATH includes giv shim / link_deps/.bin even if PATH was in pass_env.
        let base_p = explicit_env
            .iter()
            .rev()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.as_str())
            .unwrap_or(&cur_path);
        cmd.env("PATH", crate::sys::prepend_path_env(ctx.path_prefixes, base_p));
    }

    if policy.mode == SandboxMode::Env {
        return Ok(None);
    }

    // Strict mode: kernel-enforced Landlock filesystem allowlist + network isolation.
    #[cfg(target_os = "linux")]
    {
        let (ro_paths, rw_paths) = collect_strict_paths(
            policy,
            ctx,
            &effective_path,
            &sandbox_tmp,
            &sandbox_home,
            explicit_env,
        );
        let deny_net = policy.net == SandboxNet::Deny;
        let ruleset_fd = linux::build_landlock_ruleset(&ro_paths, &rw_paths, deny_net)?;
        let raw_fd = std::os::fd::AsRawFd::as_raw_fd(&ruleset_fd);
        // SAFETY: closure executes strictly async-signal-safe raw syscalls (prctl + landlock_restrict_self
        // + seccomp) using Copy primitives only (no allocations, no locks). `ruleset_fd` stays open in
        // the parent via `PreparedSandbox` until `cmd.spawn()` completes and is marked `O_CLOEXEC`.
        unsafe {
            cmd.pre_exec(move || linux::apply_in_child(raw_fd, deny_net));
        }
        Ok(Some(PreparedSandbox {
            _ruleset_fd: Some(ruleset_fd),
        }))
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (&sandbox_tmp, &sandbox_home);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "sandbox = \"strict\" requires Linux Landlock/Seccomp support (use sandbox = \"env\" on non-Linux hosts)",
        ))
    }
}

/// Checks whether `candidate` looks like a dedicated toolchain root (e.g. `.../py312-202505_0` or
/// `.../node-v22.18.0-linux-x64`) rather than a broad shared directory like `/`, `/home`, `$HOME`,
/// `/tmp`, `/var`, or a user's private root.
fn is_safe_toolchain_prefix(candidate: &Path, blocked_roots: &[PathBuf]) -> bool {
    if !candidate.is_dir() {
        return false;
    }
    let canon = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    if canon == Path::new("/") {
        return false;
    }
    for root in blocked_roots {
        if &canon == root {
            return false;
        }
    }
    let components = canon.components().count();
    if components <= 2 {
        // Avoid top-level broad dirs like `/opt`, `/home`, `/tmp`, `/var`, `/weka-hg`.
        return false;
    }
    if canon == Path::new("/usr/local") {
        return false;
    }
    let has_bin = canon.join("bin").is_dir() || canon.join("sbin").is_dir();
    let has_runtime_tree = canon.join("lib").is_dir()
        || canon.join("lib64").is_dir()
        || canon.join("include").is_dir()
        || canon.join("share").is_dir()
        || canon.join("toolchains").is_dir();
    has_bin && has_runtime_tree
}

fn blocked_prefix_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in ["/", "/home", "/root", "/tmp", "/var", "/opt", "/usr", "/usr/local"] {
        out.push(PathBuf::from(p));
    }
    if let Ok(home) = env::var("HOME") {
        let hp = PathBuf::from(&home);
        if let Ok(c) = fs::canonicalize(&hp) {
            out.push(c);
        }
        out.push(hp);
    }
    out
}

#[cfg(target_os = "linux")]
fn push_with_canonical(out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: &Path) {
    if !path.exists() {
        return;
    }
    if seen.insert(path.to_path_buf()) {
        out.push(path.to_path_buf());
    }
    if let Ok(canon) = fs::canonicalize(path) {
        if seen.insert(canon.clone()) {
            out.push(canon);
        }
    }
}

#[cfg(target_os = "linux")]
fn allow_bin_or_lib_dir(
    dir: &Path,
    blocked: &[PathBuf],
    ro: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
) {
    if !dir.exists() {
        return;
    }
    push_with_canonical(ro, seen, dir);
    let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if let Some(parent) = canon.parent() {
        let leaf = canon.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(leaf, "bin" | "sbin" | "lib" | "lib64" | "lib32" | "libexec")
            && is_safe_toolchain_prefix(parent, blocked)
        {
            push_with_canonical(ro, seen, parent);
        }
    }
}

#[cfg(target_os = "linux")]
fn resolve_prog_in_path(prog: &str, effective_path: &str) -> Option<PathBuf> {
    let p = Path::new(prog);
    if prog.contains('/') || prog.contains('\\') {
        return p.exists().then(|| p.to_path_buf());
    }
    for dir in crate::sys::split_path_env(effective_path) {
        let cand = dir.join(prog);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn collect_strict_paths(
    policy: &SandboxPolicy,
    ctx: &SandboxContext<'_>,
    effective_path: &str,
    sandbox_tmp: &Path,
    sandbox_home: &Path,
    explicit_env: &[(String, String)],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut ro = Vec::new();
    let mut rw = Vec::new();
    let mut ro_seen = HashSet::new();
    let mut rw_seen = HashSet::new();
    let blocked = blocked_prefix_roots();

    for p in SYSTEM_RO_PATHS {
        push_with_canonical(&mut ro, &mut ro_seen, Path::new(p));
    }
    for p in SYSTEM_RW_PATHS {
        push_with_canonical(&mut rw, &mut rw_seen, Path::new(p));
    }

    // Auto-allow resolved executable, `giv` itself (for git shim), PATH bin dirs, and LD_LIBRARY_PATH dirs.
    if let Some(prog_path) = resolve_prog_in_path(ctx.command_prog, effective_path) {
        push_with_canonical(&mut ro, &mut ro_seen, &prog_path);
        if let Some(parent) = prog_path.parent() {
            allow_bin_or_lib_dir(parent, &blocked, &mut ro, &mut ro_seen);
        }
        if let Ok(canon) = fs::canonicalize(&prog_path) {
            if let Some(parent) = canon.parent() {
                allow_bin_or_lib_dir(parent, &blocked, &mut ro, &mut ro_seen);
            }
        }
    }
    if let Ok(self_exe) = env::current_exe() {
        push_with_canonical(&mut ro, &mut ro_seen, &self_exe);
    }
    for dir in effective_path.split(':').filter(|s| !s.is_empty()) {
        allow_bin_or_lib_dir(Path::new(dir), &blocked, &mut ro, &mut ro_seen);
    }
    if let Ok(ld_paths) = env::var("LD_LIBRARY_PATH") {
        for dir in ld_paths.split(':').filter(|s| !s.is_empty()) {
            allow_bin_or_lib_dir(Path::new(dir), &blocked, &mut ro, &mut ro_seen);
        }
    }
    for (k, v) in explicit_env {
        if k == "LD_LIBRARY_PATH" || k == "PATH" {
            for dir in v.split(':').filter(|s| !s.is_empty()) {
                allow_bin_or_lib_dir(Path::new(dir), &blocked, &mut ro, &mut ro_seen);
            }
        } else if k == "GIV_REAL_GIT" {
            push_with_canonical(&mut ro, &mut ro_seen, Path::new(v));
        }
    }

    // Declared link_deps targets, shim dir, and daemon socket.
    for target in ctx.link_dep_targets {
        push_with_canonical(&mut ro, &mut ro_seen, target);
    }
    if let Some(sd) = ctx.shim_dir {
        push_with_canonical(&mut ro, &mut ro_seen, sd);
    }
    if let Some(sock) = ctx.daemon_sock {
        push_with_canonical(&mut rw, &mut rw_seen, sock);
    }

    // Explicit user policy paths (skip empty entries produced by unset optional env expansions).
    for p in &policy.extra_ro {
        if !p.as_os_str().is_empty() {
            push_with_canonical(&mut ro, &mut ro_seen, p);
        }
    }
    for p in &policy.extra_rw {
        if !p.as_os_str().is_empty() {
            push_with_canonical(&mut rw, &mut rw_seen, p);
        }
    }

    // Ephemeral workspace & isolated scratch directories.
    if ctx.writable {
        push_with_canonical(&mut rw, &mut rw_seen, ctx.workdir);
    } else {
        push_with_canonical(&mut ro, &mut ro_seen, ctx.workdir);
    }
    push_with_canonical(&mut rw, &mut rw_seen, sandbox_tmp);
    push_with_canonical(&mut rw, &mut rw_seen, sandbox_home);

    (ro, rw)
}

/// Probes whether Linux Landlock kernel sandboxing is available in this runtime (0 = unavailable).
#[allow(dead_code)]
pub fn landlock_abi_version() -> i32 {
    #[cfg(target_os = "linux")]
    {
        linux::landlock_abi_version()
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    // Linux syscall numbers (identical on x86_64 and aarch64).
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    // Landlock FS access flags (ABI v1..v3).
    const FS_EXECUTE: u64 = 1 << 0;
    const FS_WRITE_FILE: u64 = 1 << 1;
    const FS_READ_FILE: u64 = 1 << 2;
    const FS_READ_DIR: u64 = 1 << 3;
    const FS_TRUNCATE: u64 = 1 << 14;

    const FS_ABI_V1_ALL: u64 = (1 << 13) - 1; // 0x1fff
    const FS_ABI_V2_ALL: u64 = (1 << 14) - 1; // 0x3fff (+ REFER)
    const FS_ABI_V3_ALL: u64 = (1 << 15) - 1; // 0x7fff (+ TRUNCATE)

    // Landlock Net access flags (ABI v4).
    const NET_BIND_TCP: u64 = 1 << 0;
    const NET_CONNECT_TCP: u64 = 1 << 1;

    #[repr(C)]
    struct LandlockRulesetAttrV1 {
        handled_access_fs: u64,
    }

    #[repr(C)]
    struct LandlockRulesetAttrV4 {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    pub fn landlock_abi_version() -> i32 {
        let abi = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if abi < 0 {
            0
        } else {
            abi as i32
        }
    }

    pub fn build_landlock_ruleset(
        ro_paths: &[PathBuf],
        rw_paths: &[PathBuf],
        deny_net: bool,
    ) -> io::Result<OwnedFd> {
        let abi = landlock_abi_version();
        if abi < 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux Landlock LSM is not available on this kernel (ABI < 1); use sandbox = \"env\" or \"off\"",
            ));
        }

        let handled_fs = match abi {
            1 => FS_ABI_V1_ALL,
            2 => FS_ABI_V2_ALL,
            _ => FS_ABI_V3_ALL,
        };

        let raw_fd = if abi >= 4 && deny_net {
            let attr = LandlockRulesetAttrV4 {
                handled_access_fs: handled_fs,
                handled_access_net: NET_BIND_TCP | NET_CONNECT_TCP,
            };
            unsafe {
                libc::syscall(
                    SYS_LANDLOCK_CREATE_RULESET,
                    &attr as *const LandlockRulesetAttrV4,
                    std::mem::size_of::<LandlockRulesetAttrV4>(),
                    0u32,
                )
            }
        } else {
            let attr = LandlockRulesetAttrV1 {
                handled_access_fs: handled_fs,
            };
            unsafe {
                libc::syscall(
                    SYS_LANDLOCK_CREATE_RULESET,
                    &attr as *const LandlockRulesetAttrV1,
                    std::mem::size_of::<LandlockRulesetAttrV1>(),
                    0u32,
                )
            }
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let ruleset_fd = unsafe { OwnedFd::from_raw_fd(raw_fd as RawFd) };
        unsafe {
            let _ = libc::fcntl(raw_fd as RawFd, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        let dir_ro = (FS_EXECUTE | FS_READ_FILE | FS_READ_DIR) & handled_fs;
        let file_ro = (FS_EXECUTE | FS_READ_FILE) & handled_fs;
        let dir_rw = handled_fs;
        let file_rw = (FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE) & handled_fs;

        for p in ro_paths {
            add_path_rule(raw_fd as RawFd, p, dir_ro, file_ro);
        }
        for p in rw_paths {
            add_path_rule(raw_fd as RawFd, p, dir_rw, file_rw);
        }

        Ok(ruleset_fd)
    }

    fn add_path_rule(ruleset_fd: RawFd, path: &Path, dir_access: u64, file_access: u64) {
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return;
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let is_dir = unsafe { libc::fstat(fd, &mut st) == 0 } && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
        let access = if is_dir { dir_access } else { file_access };
        if access != 0 {
            let attr = LandlockPathBeneathAttr {
                allowed_access: access,
                parent_fd: fd,
            };
            unsafe {
                let _ = libc::syscall(
                    SYS_LANDLOCK_ADD_RULE,
                    ruleset_fd,
                    LANDLOCK_RULE_PATH_BENEATH,
                    &attr as *const LandlockPathBeneathAttr,
                    0u32,
                );
            }
        }
        unsafe {
            libc::close(fd);
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JMP_JEQ_K: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;
    const SECCOMP_MODE_FILTER: libc::c_ulong = 2;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO_EACCES: u32 = 0x0005_0000 | (libc::EACCES as u32);

    #[cfg(target_arch = "x86_64")]
    const NATIVE_AUDIT_ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const NATIVE_AUDIT_ARCH: u32 = 0xc000_00b7;

    /// Installs `PR_SET_NO_NEW_PRIVS`, `landlock_restrict_self`, and (when `deny_net`) a minimal
    /// Seccomp-BPF filter blocking `socket(AF_INET|AF_INET6, ...)` with `EACCES`.
    ///
    /// Strictly async-signal-safe (zero heap allocations, zero mutexes).
    pub fn apply_in_child(ruleset_fd: RawFd, deny_net: bool) -> io::Result<()> {
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) } != 0 {
            return Err(io::Error::last_os_error());
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if deny_net {
            let sys_socket = libc::SYS_socket as u32;
            let filter: [SockFilter; 10] = [
                // 0: load seccomp_data.arch (offset 4)
                SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 4 },
                // 1: require native 64-bit syscall ABI to prevent compat-syscall bypass
                SockFilter { code: BPF_JMP_JEQ_K, jt: 1, jf: 0, k: NATIVE_AUDIT_ARCH },
                // 2: non-native arch -> EACCES
                SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ERRNO_EACCES },
                // 3: load seccomp_data.nr (offset 0)
                SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 0 },
                // 4: if nr == SYS_socket -> 5 else 9 (ALLOW)
                SockFilter { code: BPF_JMP_JEQ_K, jt: 0, jf: 4, k: sys_socket },
                // 5: load seccomp_data.args[0] low 32 bits (domain, offset 16)
                SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 16 },
                // 6: if AF_INET -> 8 (EACCES)
                SockFilter { code: BPF_JMP_JEQ_K, jt: 1, jf: 0, k: libc::AF_INET as u32 },
                // 7: if AF_INET6 -> 8 (EACCES) else 9 (ALLOW)
                SockFilter { code: BPF_JMP_JEQ_K, jt: 0, jf: 1, k: libc::AF_INET6 as u32 },
                // 8: deny IPv4/IPv6 socket creation with EACCES
                SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ERRNO_EACCES },
                // 9: allow everything else (including AF_UNIX IPC)
                SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
            ];
            let prog = SockFprog {
                len: filter.len() as u16,
                filter: filter.as_ptr(),
            };
            if unsafe {
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    SECCOMP_MODE_FILTER,
                    &prog as *const SockFprog,
                    0,
                    0,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn mk_tmp(label: &str) -> PathBuf {
        let p = env::temp_dir().join(format!(
            "giv-sandbox-test-{}-{}-{}",
            label,
            std::process::id(),
            crate::meta::now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn parse_modes_and_prefix_safety() {
        assert_eq!(SandboxMode::parse("off").unwrap(), SandboxMode::Off);
        assert_eq!(SandboxMode::parse("env").unwrap(), SandboxMode::Env);
        assert_eq!(SandboxMode::parse("strict").unwrap(), SandboxMode::Strict);
        assert!(SandboxMode::parse("bogus").is_err());

        assert_eq!(SandboxNet::parse("deny").unwrap(), SandboxNet::Deny);
        assert_eq!(SandboxNet::parse("allow").unwrap(), SandboxNet::Allow);
        assert!(SandboxNet::parse("bogus").is_err());

        let blocked = blocked_prefix_roots();
        assert!(!is_safe_toolchain_prefix(Path::new("/"), &blocked));
        assert!(!is_safe_toolchain_prefix(Path::new("/home"), &blocked));
        assert!(!is_safe_toolchain_prefix(Path::new("/tmp"), &blocked));
        if let Ok(home) = env::var("HOME") {
            assert!(!is_safe_toolchain_prefix(Path::new(&home), &blocked));
        }
    }

    #[test]
    fn env_sandbox_strips_secret_vars_isolates_home_and_passes_watch_env() {
        let root = mk_tmp("env");
        let work = root.join("work");
        let scratch = root.join("scratch");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&scratch).unwrap();

        // SAFETY: unique env var names scoped to this test.
        unsafe {
            env::set_var("GIV_SB_SECRET_LEAK", "do_not_expose");
            env::set_var("GIV_SB_WATCHED_VAR", "visible_ok");
        }

        let policy = SandboxPolicy {
            mode: SandboxMode::Env,
            net: SandboxNet::Deny,
            pass_env: vec!["GIV_SB_WATCHED_VAR".into()],
            extra_ro: Vec::new(),
            extra_rw: Vec::new(),
        };
        let ctx = SandboxContext {
            workdir: &work,
            writable: true,
            scratch_root: &scratch,
            command_prog: "/bin/sh",
            path_prefixes: &[],
            link_dep_targets: &[],
            shim_dir: None,
            daemon_sock: None,
        };

        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf 'SECRET=%s|WATCH=%s|HOME=%s|TMP=%s' \"$GIV_SB_SECRET_LEAK\" \"$GIV_SB_WATCHED_VAR\" \"$HOME\" \"$TMPDIR\"",
        ])
        .current_dir(&work)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let _guard = apply(&policy, &ctx, &mut cmd, &[]).unwrap();
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(s.contains("SECRET=|"), "secret env leaked: {s}");
        assert!(s.contains("WATCH=visible_ok|"), "watched env missing: {s}");
        assert!(
            s.contains(&format!("HOME={}", scratch.join("sandbox-home").display())),
            "HOME not isolated: {s}"
        );
        assert!(
            s.contains(&format!("TMP={}", scratch.join("sandbox-tmp").display())),
            "TMPDIR not isolated: {s}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn strict_sandbox_enforces_landlock_fs_allowlist_and_seccomp_net_deny() {
        if landlock_abi_version() < 1 {
            eprintln!("skipping strict sandbox kernel test: Landlock ABI < 1");
            return;
        }
        let root = mk_tmp("strict");
        let work = root.join("work");
        let scratch = root.join("scratch");
        let outside_secret = root.join("outside_secret.txt");
        let outside_ro = root.join("outside_ro.txt");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(work.join("inside.txt"), "hello_inside").unwrap();
        fs::write(&outside_secret, "top_secret").unwrap();
        fs::write(&outside_ro, "allowed_ro").unwrap();

        let py = resolve_prog_in_path("python3", &env::var("PATH").unwrap_or_default())
            .unwrap_or_else(|| PathBuf::from("/usr/bin/python3"));
        let py_str = py.to_string_lossy().into_owned();

        // 1) Deny network + block outside_secret + allow inside + allow outside_ro + allow AF_UNIX
        let script = r#"
import os, pathlib, socket, sys
inside = pathlib.Path(sys.argv[1]).read_text()
assert inside == "hello_inside", inside
ro = pathlib.Path(sys.argv[2]).read_text()
assert ro == "allowed_ro", ro
# Must fail to read undeclared outside file
try:
    pathlib.Path(sys.argv[3]).read_text()
    sys.exit(11)
except PermissionError:
    pass
# Must fail to write outside_ro
try:
    pathlib.Path(sys.argv[2]).write_text("mutate")
    sys.exit(12)
except PermissionError:
    pass
# Must succeed writing inside workdir and TMPDIR
pathlib.Path(sys.argv[4]).write_text("written_ok")
# The dynamic loader can strip TMPDIR for a Python executable with
# file capabilities. tempfile must still resolve to the private scratch.
import tempfile
pathlib.Path(tempfile.gettempdir(), "t.txt").write_text("tmp_ok")
# Must fail creating IPv4 TCP/UDP sockets when net=deny
for stype in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
    try:
        s = socket.socket(socket.AF_INET, stype)
        s.close()
        sys.exit(13)
    except PermissionError:
        pass
# AF_UNIX must remain functional for local IPC
u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
u.close()
print("STRICT_OK")
"#;
        let policy = SandboxPolicy {
            mode: SandboxMode::Strict,
            net: SandboxNet::Deny,
            pass_env: Vec::new(),
            extra_ro: vec![outside_ro.clone()],
            extra_rw: Vec::new(),
        };
        let ctx = SandboxContext {
            workdir: &work,
            writable: true,
            scratch_root: &scratch,
            command_prog: &py_str,
            path_prefixes: &[],
            link_dep_targets: &[],
            shim_dir: None,
            daemon_sock: None,
        };

        let mut cmd = Command::new(&py_str);
        cmd.args([
            "-S",
            "-c",
            script,
            &work.join("inside.txt").to_string_lossy(),
            &outside_ro.to_string_lossy(),
            &outside_secret.to_string_lossy(),
            &work.join("created.txt").to_string_lossy(),
        ])
        .current_dir(&work)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let guard = apply(&policy, &ctx, &mut cmd, &[]).unwrap();
        let out = cmd.output().unwrap();
        drop(guard);
        assert!(
            out.status.success(),
            "strict sandbox failed (code {:?}): stdout={} stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("STRICT_OK"));
        assert_eq!(fs::read_to_string(scratch.join("sandbox-tmp/t.txt")).unwrap(), "tmp_ok");

        // 2) SandboxNet::Allow permits loopback TCP while still blocking outside_secret
        let net_script = r#"
import pathlib, socket, sys
try:
    pathlib.Path(sys.argv[1]).read_text()
    sys.exit(21)
except PermissionError:
    pass
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.bind(("127.0.0.1", 0))
s.listen(1)
s.close()
print("NET_ALLOW_OK")
"#;
        let allow_policy = SandboxPolicy {
            mode: SandboxMode::Strict,
            net: SandboxNet::Allow,
            pass_env: Vec::new(),
            extra_ro: Vec::new(),
            extra_rw: Vec::new(),
        };
        let mut cmd2 = Command::new(&py_str);
        cmd2.args(["-S", "-c", net_script, &outside_secret.to_string_lossy()])
            .current_dir(&work)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let guard2 = apply(&allow_policy, &ctx, &mut cmd2, &[]).unwrap();
        let out2 = cmd2.output().unwrap();
        drop(guard2);
        assert!(
            out2.status.success(),
            "strict+net_allow failed (code {:?}): stderr={}",
            out2.status.code(),
            String::from_utf8_lossy(&out2.stderr)
        );
        assert!(String::from_utf8_lossy(&out2.stdout).contains("NET_ALLOW_OK"));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn strict_sandbox_allows_declared_subdirs_without_exposing_parent_or_host_home() {
        if landlock_abi_version() < 1 {
            return;
        }
        let root = mk_tmp("declared-subdirs");
        let work = root.join("work");
        let scratch = root.join("scratch");
        let fake_home = root.join("fake-home");
        let sdk_ro = fake_home.join(".sdk-ro");
        let cache_rw = fake_home.join(".cache-rw");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir_all(&sdk_ro).unwrap();
        fs::create_dir_all(&cache_rw).unwrap();
        fs::write(fake_home.join("secret.txt"), "private").unwrap();
        fs::write(sdk_ro.join("tool.dat"), "sdk-v1").unwrap();

        let policy = SandboxPolicy {
            mode: SandboxMode::Strict,
            net: SandboxNet::Deny,
            pass_env: Vec::new(),
            extra_ro: vec![sdk_ro.clone(), PathBuf::new()],
            extra_rw: vec![cache_rw.clone(), PathBuf::new()],
        };
        let explicit = vec![
            ("SDK_ROOT".to_string(), sdk_ro.to_string_lossy().into_owned()),
            ("CACHE_DIR".to_string(), cache_rw.to_string_lossy().into_owned()),
        ];
        let ctx = SandboxContext {
            workdir: &work,
            writable: true,
            scratch_root: &scratch,
            command_prog: "/bin/sh",
            path_prefixes: &[],
            link_dep_targets: &[],
            shim_dir: None,
            daemon_sock: None,
        };
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "test \"$(cat \"$SDK_ROOT/tool.dat\")\" = sdk-v1 && \
             ! touch \"$SDK_ROOT/mutate\" 2>/dev/null && \
             echo ok > \"$CACHE_DIR/out.txt\" && \
             ! cat \"$1\" >/dev/null 2>&1 && \
             if [ -n \"$2\" ] && ls \"$2\" >/dev/null 2>&1; then exit 22; fi",
            "_",
            &fake_home.join("secret.txt").to_string_lossy(),
            &env::var("HOME").unwrap_or_default(),
        ])
        .current_dir(&work)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let guard = apply(&policy, &ctx, &mut cmd, &explicit).unwrap();
        let out = cmd.output().unwrap();
        drop(guard);
        assert!(
            out.status.success(),
            "declared subdir policy failed (code={:?}, stderr={})",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read_to_string(cache_rw.join("out.txt")).unwrap().trim(), "ok");

        let _ = fs::remove_dir_all(&root);
    }
}
