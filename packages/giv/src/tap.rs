//! Universal, language-agnostic TAP (Test Automation Platform) built on `giv`.
//!
//! Works with ANY test runner (`ctest`, `pytest`, `vitest`, `cargo test`, shell scripts, custom
//! harnesses) with **zero changes to test code**:
//! 1. **Discovery**: reads `.giv/tap.toml` or `.giv/tap.json` from the target tree/snapshot (or
//!    `--config`), supporting static `[[target]]` entries, `[[build]]` prerequisites, and dynamic
//!    `[[discover]]` commands (JSON array protocol + built-in presets: `ctest`, `pytest`, `vitest`, `cargo`).
//! 2. **Constructive Trace caching**: runs each target inside an isolated zero-copy FUSE scratch
//!    workspace with `trace_reads = true`, automatically recording `{ read_files, listed_dirs, missing_paths }`
//!    plus external `extra_fingerprints` (e.g. compiled CTest binary hashes, env vars). Future runs
//!    evaluate those templates in O(deps) memory lookups and skip unchanged targets in <1 ms!
//! 3. **Phase 2 Culprit Finding & Postsubmit Batching**:
//!    - `giv tap bisect --good <rev> --bad <rev> --target <name>`: binary-searches the first-parent
//!      commit chain running ONLY the failing target, pinpointing culprit commit + `Giv-Change-Id`.
//!    - `giv tap watch`: batches all landed commits on a ref into one run, advances per-target green
//!      watermarks, and automatically bisects (and optionally reverts) newly broken targets.

use crate::daemon::rpc_call;
use crate::exec::{self, ExecMode, ExecOptions};
use crate::meta::{self, DiscoverCacheEntry, MetaStore};
use crate::oid::{ObjKind, Oid};
use crate::store::ObjectStore;
use crate::workspace::ReadTrace;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ============================================================================
// Configuration schema (`.giv/tap.toml` or `.giv/tap.json`)
// ============================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TapConfig {
    #[serde(default)]
    pub defaults: TapDefaults,
    #[serde(default)]
    pub build: Vec<TapBuildSpec>,
    #[serde(default)]
    pub target: Vec<TapTargetSpec>,
    #[serde(default)]
    pub discover: Vec<TapDiscoverSpec>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapDefaults {
    #[serde(default = "default_jobs")]
    pub jobs: usize,
    #[serde(default)]
    pub retries: usize,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_true")]
    pub hermetic: bool,
    #[serde(default = "default_true")]
    pub trace_reads: bool,
    #[serde(default = "default_true")]
    pub writable: bool,
    #[serde(default)]
    pub watch_env: Vec<String>,
    #[serde(default)]
    pub fingerprint_cmd: Vec<String>,
    /// Repo-relative gitignored dependency dirs (e.g. `["node_modules"]`) to symlink from host/base checkout into ephemeral workspaces.
    #[serde(default)]
    pub link_deps: Vec<String>,
}

fn default_jobs() -> usize {
    4
}
fn default_timeout_secs() -> u64 {
    600
}
fn default_true() -> bool {
    true
}

impl Default for TapDefaults {
    fn default() -> Self {
        Self {
            jobs: default_jobs(),
            retries: 0,
            timeout_secs: default_timeout_secs(),
            hermetic: true,
            trace_reads: true,
            writable: true,
            watch_env: Vec::new(),
            fingerprint_cmd: Vec::new(),
            link_deps: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TapBuildSpec {
    pub name: String,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub link_deps: Vec<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TapTargetSpec {
    pub name: String,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub extra_fingerprints: Vec<String>,
    #[serde(default)]
    pub watch_env: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub link_deps: Vec<String>,
    #[serde(default)]
    pub build: Option<String>,
    #[serde(default)]
    pub hermetic: Option<bool>,
    #[serde(default)]
    pub serial: Option<bool>,
    #[serde(default)]
    pub retries: Option<usize>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub writable: Option<bool>,
    #[serde(default)]
    pub trace_reads: Option<bool>,
    #[serde(default)]
    pub stage: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TapDiscoverSpec {
    pub name: String,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub run_args: Vec<String>,
    /// Granularity for presets like `pytest`/`vitest`: `"file"` (default) or `"case"`.
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub build: Option<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub extra_fingerprints: Vec<String>,
    #[serde(default)]
    pub watch_env: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub link_deps: Vec<String>,
    #[serde(default)]
    pub hermetic: Option<bool>,
    #[serde(default)]
    pub serial: Option<bool>,
    #[serde(default)]
    pub retries: Option<usize>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub writable: Option<bool>,
    #[serde(default)]
    pub trace_reads: Option<bool>,
    #[serde(default)]
    pub stage: Option<String>,
}

/// Fully resolved target ready for cache lookup and execution.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedTarget {
    pub name: String,
    pub cmd: Vec<String>,
    pub cwd: Option<String>,
    pub inputs: Vec<String>,
    pub extra_fingerprints: Vec<String>,
    pub watch_env: Vec<String>,
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub link_deps: Vec<String>,
    pub build: Option<String>,
    pub hermetic: bool,
    pub serial: bool,
    pub retries: usize,
    pub timeout_secs: u64,
    pub writable: bool,
    pub trace_reads: bool,
    pub stage: String,
}

// ============================================================================
// Zero-dependency TOML subset parser for `.giv/tap.toml`
// ============================================================================

fn strip_toml_comment(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    for (i, ch) in line.char_indices() {
        if in_dq {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
        } else if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
        } else {
            match ch {
                '"' => in_dq = true,
                '\'' => in_sq = true,
                '#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

fn bracket_balance(s: &str) -> i32 {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    let mut bal = 0i32;
    for ch in s.chars() {
        if in_dq {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
        } else if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
        } else {
            match ch {
                '"' => in_dq = true,
                '\'' => in_sq = true,
                '[' | '{' => bal += 1,
                ']' | '}' => bal -= 1,
                _ => {}
            }
        }
    }
    bal
}

fn parse_toml_string(raw: &str) -> io::Result<String> {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')) {
        return Ok(inner.to_string());
    }
    if let Some(inner) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return Ok(out);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("expected TOML string, got `{s}`"),
    ))
}

fn split_toml_top_level(inner: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    let mut depth = 0i32;
    for ch in inner.chars() {
        if in_dq {
            cur.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
        } else if in_sq {
            cur.push(ch);
            if ch == '\'' {
                in_sq = false;
            }
        } else {
            match ch {
                '"' => {
                    in_dq = true;
                    cur.push(ch);
                }
                '\'' => {
                    in_sq = true;
                    cur.push(ch);
                }
                '[' | '{' => {
                    depth += 1;
                    cur.push(ch);
                }
                ']' | '}' => {
                    depth -= 1;
                    cur.push(ch);
                }
                c if c == sep && depth == 0 => {
                    let t = cur.trim().to_string();
                    if !t.is_empty() {
                        out.push(t);
                    }
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        out.push(t);
    }
    out
}

fn parse_toml_value(raw: &str) -> io::Result<Value> {
    let s = raw.trim();
    if s == "true" {
        return Ok(Value::Bool(true));
    }
    if s == "false" {
        return Ok(Value::Bool(false));
    }
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        return Ok(Value::String(parse_toml_string(s)?));
    }
    if let Some(inner) = s.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        let mut arr = Vec::new();
        for item in split_toml_top_level(inner, ',') {
            arr.push(parse_toml_value(&item)?);
        }
        return Ok(Value::Array(arr));
    }
    if let Some(inner) = s.strip_prefix('{').and_then(|x| x.strip_suffix('}')) {
        let mut map = serde_json::Map::new();
        for item in split_toml_top_level(inner, ',') {
            let Some((k, v)) = item.split_once('=') else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid inline table entry `{item}`"),
                ));
            };
            let key = k.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(key, parse_toml_value(v)?);
        }
        return Ok(Value::Object(map));
    }
    let clean_num = s.replace('_', "");
    if let Ok(n) = clean_num.parse::<i64>() {
        return Ok(Value::Number(n.into()));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unsupported TOML value `{s}`"),
    ))
}

/// Parses `.giv/tap.toml` (or `.giv/tap.json` when starting with `{`) into `TapConfig`.
pub fn parse_tap_config(raw: &str) -> io::Result<TapConfig> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str::<TapConfig>(trimmed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid tap.json: {e}")));
    }

    let mut root = serde_json::Map::new();
    root.insert("defaults".into(), Value::Object(serde_json::Map::new()));
    root.insert("build".into(), Value::Array(Vec::new()));
    root.insert("target".into(), Value::Array(Vec::new()));
    root.insert("discover".into(), Value::Array(Vec::new()));

    enum Section {
        Root,
        Defaults,
        ArrayItem(&'static str, usize),
    }
    let mut sec = Section::Root;

    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let line = strip_toml_comment(lines[i]).trim();
        i += 1;
        if line.is_empty() {
            continue;
        }
        if let Some(arr_name) = line.strip_prefix("[[").and_then(|x| x.strip_suffix("]]")) {
            let key: &'static str = match arr_name.trim() {
                "build" => "build",
                "target" => "target",
                "discover" => "discover",
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown tap.toml array section `[[{other}]]`"),
                    ));
                }
            };
            let arr = root.get_mut(key).and_then(Value::as_array_mut).unwrap();
            let idx = arr.len();
            arr.push(Value::Object(serde_json::Map::new()));
            sec = Section::ArrayItem(key, idx);
            continue;
        }
        if let Some(tbl_name) = line.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
            match tbl_name.trim() {
                "defaults" => sec = Section::Defaults,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown tap.toml table section `[{other}]`"),
                    ));
                }
            }
            continue;
        }

        let Some((k_raw, v_start)) = line.split_once('=') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid tap.toml line `{line}`"),
            ));
        };
        let key = k_raw.trim().trim_matches('"').trim_matches('\'').to_string();
        let mut val_buf = v_start.trim().to_string();
        let mut bal = bracket_balance(&val_buf);
        while bal > 0 && i < lines.len() {
            let next_line = strip_toml_comment(lines[i]).trim();
            i += 1;
            if !next_line.is_empty() {
                val_buf.push(' ');
                val_buf.push_str(next_line);
                bal = bracket_balance(&val_buf);
            }
        }
        let val = parse_toml_value(&val_buf)?;

        let target_map = match sec {
            Section::Root | Section::Defaults => root.get_mut("defaults").and_then(Value::as_object_mut).unwrap(),
            Section::ArrayItem(arr_key, idx) => root
                .get_mut(arr_key)
                .and_then(Value::as_array_mut)
                .and_then(|a| a.get_mut(idx))
                .and_then(Value::as_object_mut)
                .unwrap(),
        };
        target_map.insert(key, val);
    }

    serde_json::from_value(Value::Object(root))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid tap.toml schema: {e}")))
}

pub fn load_tap_config(
    store: &ObjectStore,
    tree_oid: &Oid,
    explicit_path: Option<&Path>,
) -> io::Result<(TapConfig, String)> {
    if let Some(p) = explicit_path {
        let raw = fs::read_to_string(p)
            .map_err(|e| io::Error::new(e.kind(), format!("failed to read TAP config {}: {e}", p.display())))?;
        return Ok((parse_tap_config(&raw)?, p.to_string_lossy().into_owned()));
    }
    for cand in [
        ".giv-tap.toml",
        ".giv-tap.json",
        "giv-tap.toml",
        "tap.toml",
        ".giv/tap.toml",
        ".giv/tap.json",
    ] {
        if let Some(entry) = store.lookup_path(tree_oid, cand.as_bytes())? {
            if !entry.kind.is_dir() {
                let bytes = store.blob(&entry.oid)?;
                let raw = String::from_utf8_lossy(&bytes);
                return Ok((parse_tap_config(&raw)?, cand.to_string()));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no TAP config found (expected `.giv-tap.toml`, `.giv-tap.json`, `tap.toml`, or `--config <path>`)",
    ))
}

// ============================================================================
// Shared Daemon Pool (reuses 1 ephemeral --readonly givd across all TAP targets!)
// ============================================================================

struct TapDaemon {
    sock: Option<PathBuf>,
    child: Option<Child>,
    mount: Option<PathBuf>,
    tmp_dir: Option<PathBuf>,
}

impl TapDaemon {
    fn connect_or_spawn(
        repo_dir: &Path,
        external_sock: Option<&Path>,
        mode: ExecMode,
        threads: usize,
    ) -> io::Result<Self> {
        if let Some(s) = external_sock {
            return Ok(TapDaemon {
                sock: Some(s.to_path_buf()),
                child: None,
                mount: None,
                tmp_dir: None,
            });
        }
        let want_fuse = match mode {
            ExecMode::Materialize => false,
            ExecMode::Fuse => true,
            ExecMode::Auto => exec::fuse_available(),
        };
        if !want_fuse {
            return Ok(TapDaemon {
                sock: None,
                child: None,
                mount: None,
                tmp_dir: None,
            });
        }
        if !exec::fuse_available() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "--mode fuse requested, but /dev/fuse or fusermount3 is unavailable",
            ));
        }

        let tmp_dir = env::temp_dir().join(exec::make_unique_token("giv-tapd"));
        let state_dir = tmp_dir.join("state");
        let mount = tmp_dir.join("mnt");
        let sock = tmp_dir.join("ro.sock");
        let log_path = tmp_dir.join("givd.log");
        fs::create_dir_all(&state_dir)?;
        fs::create_dir_all(&mount)?;
        let log_out = File::create(&log_path)?;
        let log_err = log_out.try_clone()?;

        let exe = env::current_exe()?;
        let child = Command::new(&exe)
            .args(["daemon", "--readonly", "--repo"])
            .arg(repo_dir)
            .arg("--state")
            .arg(&state_dir)
            .arg("--control")
            .arg(&sock)
            .args(["--threads", &threads.clamp(4, 32).to_string()])
            .arg(&mount)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err))
            .spawn()?;

        let mut td = TapDaemon {
            sock: Some(sock.clone()),
            child: Some(child),
            mount: Some(mount),
            tmp_dir: Some(tmp_dir),
        };

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if sock.exists() && rpc_call(&sock, &json!({ "op": "stat" })).is_ok() {
                break;
            }
            if let Some(st) = td.child.as_mut().unwrap().try_wait()? {
                let tail = fs::read_to_string(&log_path).unwrap_or_default();
                return Err(io::Error::other(format!(
                    "tap ephemeral givd exited early ({st}): {}",
                    tail.trim()
                )));
            }
            if Instant::now() >= deadline {
                let tail = fs::read_to_string(&log_path).unwrap_or_default();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("tap ephemeral givd did not become ready within 30s: {}", tail.trim()),
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(td)
    }

    fn socket(&self) -> Option<&Path> {
        self.sock.as_deref()
    }
}

impl Drop for TapDaemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Some(sock) = &self.sock {
                let _ = rpc_call(sock, &json!({ "op": "shutdown" }));
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if let Some(mnt) = &self.mount {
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

// ============================================================================
// Variable expansion & deterministic extra fingerprinting
// ============================================================================

fn expand_vars(raw: &str, vars: &[(&str, &str)]) -> String {
    let mut s = raw.to_string();
    for (k, v) in vars {
        s = s.replace(&format!("${{{k}}}"), v);
        s = s.replace(&format!("${k}"), v);
    }
    s
}

fn hash_fs_path(path: &Path, out: &mut Vec<u8>) -> io::Result<()> {
    let md = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            out.extend_from_slice(b"M\0");
            out.extend_from_slice(path.to_string_lossy().as_bytes());
            out.push(b'\n');
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if md.file_type().is_symlink() {
        let target = fs::read_link(path)?;
        out.extend_from_slice(b"L\0");
        out.extend_from_slice(path.to_string_lossy().as_bytes());
        out.push(0);
        out.extend_from_slice(target.to_string_lossy().as_bytes());
        out.push(b'\n');
        return Ok(());
    }
    if md.is_file() {
        use sha1::{Digest, Sha1};
        let mut f = File::open(path)?;
        let mut hasher = Sha1::new();
        let mut chunk = [0u8; 65536];
        loop {
            let n = f.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            hasher.update(&chunk[..n]);
        }
        let digest = hasher.finalize();
        out.extend_from_slice(b"F\0");
        out.extend_from_slice(path.to_string_lossy().as_bytes());
        out.push(0);
        out.extend_from_slice(&digest);
        out.push(b'\n');
        return Ok(());
    }
    if md.is_dir() {
        let mut entries: Vec<PathBuf> = Vec::new();
        fn walk(dir: &Path, acc: &mut Vec<PathBuf>) -> io::Result<()> {
            for ent in fs::read_dir(dir)? {
                let ent = ent?;
                let name = ent.file_name();
                if name == ".git" || name == "__pycache__" {
                    continue;
                }
                let p = ent.path();
                if ent.file_type()?.is_dir() {
                    walk(&p, acc)?;
                } else {
                    acc.push(p);
                }
            }
            Ok(())
        }
        walk(path, &mut entries)?;
        entries.sort();
        for p in entries {
            hash_fs_path(&p, out)?;
        }
    }
    Ok(())
}

fn hash_single_external_file(path: &Path) -> io::Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut buf = Vec::with_capacity(256);
    hash_fs_path(path, &mut buf)?;
    Ok(Some(Oid::hash_git_object(ObjKind::Blob, &buf).to_hex()))
}

fn merge_string_lists(a: &[String], b: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    for item in a.iter().chain(b.iter()) {
        if !item.is_empty() && !out.contains(item) {
            out.push(item.clone());
        }
    }
    out
}

/// Resolves repo-relative gitignored dependency paths (e.g. `node_modules`, `.venv`) to existing host paths.
/// Resolution order per entry `rel`:
/// 1. `GIV_TAP_LINK_<SANITIZED_UPPER>` (e.g. `GIV_TAP_LINK_NODE_MODULES`)
/// 2. `GIV_TAP_LINK_DIR/<rel>`
/// 3. Ancestor workspace/checkout of current working directory (up to `.giv-ws` or `.git`)
/// 4. `base_git_dir` (and its parent working tree when `base_git_dir` ends with `.git`)
fn resolve_link_deps(base_git_dir: Option<&Path>, names: &[String]) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let cwd = env::current_dir().ok();
    for raw in names {
        let rel = raw.trim().trim_start_matches("./").trim_end_matches('/');
        if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|s| s == "..") {
            continue;
        }
        let mut found: Option<PathBuf> = None;

        let env_key: String = format!(
            "GIV_TAP_LINK_{}",
            rel.chars()
                .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
                .collect::<String>()
        );
        if let Ok(val) = env::var(&env_key) {
            let p = PathBuf::from(val.trim());
            if !val.trim().is_empty() && p.exists() {
                found = Some(p);
            }
        }

        if found.is_none() {
            if let Ok(dir) = env::var("GIV_TAP_LINK_DIR") {
                let cand = PathBuf::from(dir.trim()).join(rel);
                if !dir.trim().is_empty() && cand.exists() {
                    found = Some(cand);
                }
            }
        }

        if found.is_none() {
            if let Some(ref start) = cwd {
                let mut cur = Some(start.as_path());
                for _ in 0..16 {
                    let Some(dir) = cur else { break };
                    let cand = dir.join(rel);
                    if cand.exists() {
                        found = Some(cand);
                        break;
                    }
                    if dir.join(".giv-ws").exists() || dir.join(".git").exists() {
                        break;
                    }
                    cur = dir.parent();
                }
            }
        }

        if found.is_none() {
            if let Some(bg) = base_git_dir {
                let mut candidates = Vec::new();
                if bg.file_name().and_then(|n| n.to_str()) == Some(".git") {
                    if let Some(parent) = bg.parent() {
                        candidates.push(parent.join(rel));
                    }
                }
                candidates.push(bg.join(rel));
                for cand in candidates {
                    if cand.exists() {
                        found = Some(cand);
                        break;
                    }
                }
            }
        }

        if let Some(p) = found {
            let canon = fs::canonicalize(&p).unwrap_or(p);
            out.push((rel.to_string(), canon));
        }
    }
    out
}

fn apply_link_deps(ws_root: &Path, links: &[(String, PathBuf)]) -> Vec<PathBuf> {
    let mut bin_dirs = Vec::new();
    for (rel, target) in links {
        let dst = ws_root.join(rel);
        let need_link = match dst.symlink_metadata() {
            Ok(md) if md.file_type().is_symlink() => match fs::read_link(&dst) {
                Ok(existing) if existing == *target => false,
                _ => {
                    let _ = fs::remove_file(&dst);
                    true
                }
            },
            Ok(_) => false,
            Err(_) => true,
        };
        if need_link {
            if let Some(parent) = dst.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = std::os::unix::fs::symlink(target, &dst);
        }
        let bdir = target.join(".bin");
        if bdir.is_dir() && !bin_dirs.contains(&bdir) {
            bin_dirs.push(bdir);
        }
    }
    bin_dirs
}

/// Computes a deterministic extra fingerprint covering command argv, cwd, watched env vars,
/// target env overrides, resolved `link_deps`, global `fingerprint_cmd` output, and any external
/// artifact paths (e.g. compiled CTest/Cargo executables under `$GIV_TAP_BUILD_DIR`).
fn compute_extra_fingerprint(
    target: &ResolvedTarget,
    resolved_links: &[(String, PathBuf)],
    global_fp: &str,
    build_dir: &Path,
    repo_dir: &Path,
) -> io::Result<String> {
    let vars = [
        ("GIV_TAP_BUILD_DIR", build_dir.to_string_lossy()),
        ("GIV_REPO", repo_dir.to_string_lossy()),
    ];
    let var_refs: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_ref())).collect();

    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(b"giv-tap-extra-fp-v1\n");
    if !global_fp.is_empty() {
        buf.extend_from_slice(b"G\0");
        buf.extend_from_slice(global_fp.as_bytes());
        buf.push(b'\n');
    }
    buf.extend_from_slice(b"CMD\0");
    for arg in &target.cmd {
        buf.extend_from_slice(arg.as_bytes());
        buf.push(0);
    }
    buf.push(b'\n');
    if let Some(ref cwd) = target.cwd {
        buf.extend_from_slice(b"CWD\0");
        buf.extend_from_slice(cwd.as_bytes());
        buf.push(b'\n');
    }
    for (k, v) in &target.env {
        buf.extend_from_slice(b"E\0");
        buf.extend_from_slice(k.as_bytes());
        buf.push(b'=');
        buf.extend_from_slice(v.as_bytes());
        buf.push(b'\n');
    }
    let mut watch_sorted = target.watch_env.clone();
    watch_sorted.sort();
    watch_sorted.dedup();
    for k in &watch_sorted {
        buf.extend_from_slice(b"W\0");
        buf.extend_from_slice(k.as_bytes());
        buf.push(b'=');
        if let Ok(v) = env::var(k) {
            buf.extend_from_slice(v.as_bytes());
        }
        buf.push(b'\n');
    }
    for (rel, target_path) in resolved_links {
        buf.extend_from_slice(b"L\0");
        buf.extend_from_slice(rel.as_bytes());
        buf.push(b'=');
        buf.extend_from_slice(target_path.to_string_lossy().as_bytes());
        buf.push(b'\n');
    }
    let mut fps = target.extra_fingerprints.clone();
    fps.sort();
    fps.dedup();
    for raw_p in &fps {
        let exp = expand_vars(raw_p, &var_refs);
        hash_fs_path(Path::new(&exp), &mut buf)?;
    }

    Ok(Oid::hash_git_object(ObjKind::Blob, &buf).to_hex())
}

// ============================================================================
// Target resolution & built-in runner discovery presets
// ============================================================================

fn resolve_static_target(spec: &TapTargetSpec, defaults: &TapDefaults) -> ResolvedTarget {
    let mut watch_env = defaults.watch_env.clone();
    watch_env.extend(spec.watch_env.iter().cloned());
    watch_env.sort();
    watch_env.dedup();
    ResolvedTarget {
        name: spec.name.clone(),
        cmd: spec.cmd.clone(),
        cwd: spec.cwd.clone(),
        inputs: spec.inputs.clone(),
        extra_fingerprints: spec.extra_fingerprints.clone(),
        watch_env,
        env: spec.env.clone(),
        link_deps: merge_string_lists(&defaults.link_deps, &spec.link_deps),
        build: spec.build.clone().filter(|s| !s.is_empty()),
        hermetic: spec.hermetic.unwrap_or(defaults.hermetic),
        serial: spec.serial.unwrap_or(false),
        retries: spec.retries.unwrap_or(defaults.retries),
        timeout_secs: spec.timeout_secs.unwrap_or(defaults.timeout_secs),
        writable: spec.writable.unwrap_or(defaults.writable),
        trace_reads: spec.trace_reads.unwrap_or(defaults.trace_reads),
        stage: spec.stage.clone().unwrap_or_else(|| "all".into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_in_temp_workspace(
    repo_dir: &Path,
    snapshot_id: Option<&str>,
    commit_oid: &Oid,
    daemon_sock: Option<&Path>,
    stable_ws_name: Option<&str>,
    mode: ExecMode,
    build_dir: &Path,
    cmd: &[String],
    cwd: Option<&str>,
    env_map: &BTreeMap<String, String>,
    link_deps: &[(String, PathBuf)],
    capture_trace: bool,
    timeout_secs: u64,
    threads: usize,
) -> io::Result<(i32, String, String, PathBuf, Option<ReadTrace>)> {
    // Use an ephemeral workspace (or persistent incremental build workspace via `ws_sync` so
    // Ninja/CMake/Cargo see exact changed-file mtime bumps!) on the shared TapDaemon.
    let ws_tmp = env::temp_dir().join(exec::make_unique_token("giv-tap-aux"));
    fs::create_dir_all(&ws_tmp)?;
    let trace_ws_name: Option<String>;
    let (ws_root, cleanup_ws) = if let Some(sock) = daemon_sock {
        if let Some(stable) = stable_ws_name {
            trace_ws_name = None;
            let mut sync_req = json!({
                "op": "ws_sync",
                "name": stable,
                "mode": "reset",
                "no_safety_snap": true,
            });
            if let Some(sid) = snapshot_id {
                sync_req["snapshot"] = Value::String(sid.to_string());
            } else {
                sync_req["target"] = Value::String(commit_oid.to_hex());
            }
            if rpc_call(sock, &sync_req).is_ok() {
                let st = rpc_call(sock, &json!({ "op": "stat" }))?;
                let mnt = st["mount"]
                    .as_str()
                    .map(PathBuf::from)
                    .ok_or_else(|| io::Error::other("stat returned no mount"))?;
                (mnt.join(stable), None)
            } else {
                let mut req = json!({
                    "op": "ws_create",
                    "name": stable,
                    "readonly": false,
                    "scratch": true,
                });
                if let Some(sid) = snapshot_id {
                    req["snapshot"] = Value::String(sid.to_string());
                } else {
                    req["base"] = Value::String(commit_oid.to_hex());
                }
                let resp = rpc_call(sock, &req)?;
                let ws_path = resp["path"]
                    .as_str()
                    .map(PathBuf::from)
                    .ok_or_else(|| io::Error::other("ws_create returned no path"))?;
                (ws_path, None)
            }
        } else {
            let ws_name = exec::make_unique_token("tapaux");
            trace_ws_name = if capture_trace { Some(ws_name.clone()) } else { None };
            let mut req = json!({
                "op": "ws_create",
                "name": ws_name,
                "readonly": false,
                "scratch": true,
                "trace_reads": capture_trace,
            });
            if let Some(sid) = snapshot_id {
                req["snapshot"] = Value::String(sid.to_string());
            } else {
                req["base"] = Value::String(commit_oid.to_hex());
            }
            let resp = rpc_call(sock, &req)?;
            let ws_path = resp["path"]
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("ws_create returned no path"))?;
            (ws_path, Some((sock.to_path_buf(), ws_name)))
        }
    } else {
        trace_ws_name = None;
        let meta = MetaStore::open_readonly(repo_dir)?;
        let base_git = meta.config().base_git_dir.map(PathBuf::from);
        let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())?;
        let submodules = crate::submodule::SubmoduleRegistry::open(Some(repo_dir), base_git.as_deref());
        let lfs = crate::lfs::LfsStore::open(Some(repo_dir), base_git.as_deref());
        let read_ctx = crate::workspace::ReadCtx {
            store: &store,
            submodules: &submodules,
            lfs: &lfs,
        };
        let tree_oid = if let Some(sid) = snapshot_id {
            meta.get_snapshot(sid)
                .and_then(|s| s.tree_oid)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("snapshot `{sid}` tree missing")))?
        } else {
            store.commit_tree(commit_oid)?
        };
        let src_dir = ws_tmp.join("src");
        crate::workspace::materialize_tree_with_ctx(&read_ctx, &tree_oid, &src_dir, threads)?;
        let _ = mode;
        (src_dir, None)
    };

    let link_bin_dirs = apply_link_deps(&ws_root, link_deps);
    if let (Some(sock), Some(ref tws)) = (daemon_sock, &trace_ws_name) {
        let _ = rpc_call(sock, &json!({ "op": "ws_trace", "name": tws, "reset": true, "enable": true }));
    }

    let ws_root_str = ws_root.to_string_lossy().into_owned();
    let build_str = build_dir.to_string_lossy().into_owned();
    let repo_str = repo_dir.to_string_lossy().into_owned();
    let vars = [
        ("GIV_WS_ROOT", ws_root_str.as_str()),
        ("GIV_TAP_BUILD_DIR", build_str.as_str()),
        ("GIV_REPO", repo_str.as_str()),
    ];

    let expanded_cmd: Vec<String> = cmd.iter().map(|a| expand_vars(a, &vars)).collect();
    let run_cwd = match cwd {
        Some(c) if !c.is_empty() && c != "." => ws_root.join(expand_vars(c, &vars)),
        _ => ws_root.clone(),
    };

    let mut command = Command::new(&expanded_cmd[0]);
    command
        .args(&expanded_cmd[1..])
        .current_dir(&run_cwd)
        .env("GIV_WS_ROOT", &ws_root)
        .env("GIV_TAP_BUILD_DIR", build_dir)
        .env("GIV_REPO", repo_dir)
        .env("GIV_COMMIT_OID", commit_oid.to_hex())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !link_bin_dirs.is_empty() {
        let prefixes: Vec<String> = link_bin_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let cur_path = env::var("PATH").unwrap_or_default();
        let new_path = if cur_path.is_empty() {
            prefixes.join(":")
        } else {
            format!("{}:{cur_path}", prefixes.join(":"))
        };
        command.env("PATH", new_path);
    }
    if let Some(sid) = snapshot_id {
        command.env("GIV_SNAPSHOT_ID", sid);
    }
    for (k, v) in env_map {
        command.env(k, expand_vars(v, &vars));
    }

    let mut child = command.spawn()?;
    let mut out_r = child.stdout.take();
    let mut err_r = child.stderr.take();
    let out_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(mut s) = out_r.take() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });
    let err_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(mut s) = err_r.take() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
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

    let stdout = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).into_owned();
    let mut stderr = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
    let exit_code = if timed_out {
        stderr.push_str(&format!("\ngiv tap: auxiliary command timed out after {timeout_secs}s\n"));
        124
    } else {
        status.code().unwrap_or(1)
    };

    let captured_trace = if let (Some(sock), Some(ref tws)) = (daemon_sock, &trace_ws_name) {
        rpc_call(sock, &json!({ "op": "ws_trace", "name": tws, "reset": false }))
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
    };

    if let Some((sock, ws_name)) = cleanup_ws {
        let _ = rpc_call(&sock, &json!({ "op": "ws_remove", "name": ws_name }));
    }
    let _ = fs::remove_dir_all(&ws_tmp);
    Ok((exit_code, stdout, stderr, ws_root, captured_trace))
}

#[allow(clippy::too_many_arguments)]
fn discover_targets_for_spec(
    disc: &TapDiscoverSpec,
    defaults: &TapDefaults,
    meta: &MetaStore,
    store: &ObjectStore,
    base_git_dir: Option<&Path>,
    repo_dir: &Path,
    snapshot_id: Option<&str>,
    commit_oid: &Oid,
    tree_oid: &Oid,
    daemon_sock: Option<&Path>,
    stable_build_ws: &str,
    build_ws_roots: &[String],
    global_fp: &str,
    no_cache: bool,
    no_trace: bool,
    mode: ExecMode,
    build_dir: &Path,
    threads: usize,
) -> io::Result<Vec<ResolvedTarget>> {
    let merged_links = merge_string_lists(&defaults.link_deps, &disc.link_deps);
    let resolved_links = resolve_link_deps(base_git_dir, &merged_links);
    let direct_vitest = resolved_links.iter().any(|(_, t)| t.join(".bin/vitest").is_file());

    let preset = disc.preset.as_deref().filter(|s| !s.is_empty());
    let use_stable_ws = daemon_sock.is_some() && (disc.build.is_some() || preset == Some("cargo"));
    let can_cache_discover = !no_cache
        && !no_trace
        && disc.build.is_none()
        && disc.hermetic.unwrap_or(defaults.hermetic)
        && (!use_stable_ws || !disc.inputs.is_empty());

    let disc_fp = {
        let mut buf = Vec::with_capacity(512);
        buf.extend_from_slice(b"giv-tap-discover-fp-v1\n");
        if let Ok(j) = serde_json::to_vec(disc) {
            buf.extend_from_slice(&j);
        }
        buf.push(b'\n');
        buf.extend_from_slice(global_fp.as_bytes());
        buf.push(b'\n');
        buf.extend_from_slice(build_dir.to_string_lossy().as_bytes());
        buf.push(b'\n');
        buf.extend_from_slice(if direct_vitest { b"vitest=direct\n" } else { b"vitest=npx\n" });
        for (rel, t) in &resolved_links {
            buf.extend_from_slice(rel.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(t.to_string_lossy().as_bytes());
            buf.push(b'\n');
        }
        Oid::hash_git_object(ObjKind::Blob, &buf).to_hex()
    };

    if can_cache_discover {
        if let Ok(Some(hit)) = meta.lookup_discover_cache(
            store,
            tree_oid,
            &disc.name,
            Some(&disc_fp),
            hash_single_external_file,
        ) {
            if let Ok(cached_targets) = serde_json::from_value::<Vec<ResolvedTarget>>(hit.targets_json) {
                return Ok(cached_targets);
            }
        }
    }

    let base_from_disc = |name: String,
                          cmd: Vec<String>,
                          cwd: Option<String>,
                          extra_fp: Vec<String>|
     -> ResolvedTarget {
        let mut all_fp = disc.extra_fingerprints.clone();
        all_fp.extend(extra_fp);
        let mut watch_env = defaults.watch_env.clone();
        watch_env.extend(disc.watch_env.iter().cloned());
        watch_env.sort();
        watch_env.dedup();
        ResolvedTarget {
            name,
            cmd,
            cwd: cwd.or_else(|| disc.cwd.clone()),
            inputs: disc.inputs.clone(),
            extra_fingerprints: all_fp,
            watch_env,
            env: disc.env.clone(),
            link_deps: merged_links.clone(),
            build: disc.build.clone().filter(|s| !s.is_empty()),
            hermetic: disc.hermetic.unwrap_or(defaults.hermetic),
            serial: disc.serial.unwrap_or(false),
            retries: disc.retries.unwrap_or(defaults.retries),
            timeout_secs: disc.timeout_secs.unwrap_or(defaults.timeout_secs),
            writable: disc.writable.unwrap_or(defaults.writable),
            trace_reads: disc.trace_reads.unwrap_or(defaults.trace_reads),
            stage: disc.stage.clone().unwrap_or_else(|| "all".into()),
        }
    };

    let mut disc_env = disc.env.clone();
    if preset == Some("cargo") && !disc_env.contains_key("CARGO_TARGET_DIR") {
        disc_env.insert("CARGO_TARGET_DIR".into(), "$GIV_TAP_BUILD_DIR/cargo".into());
    }

    let discover_cmd: Vec<String> = match preset {
        Some("ctest") => {
            let mut c = vec!["ctest".into(), "--show-only=json-v1".into()];
            c.extend(disc.args.iter().cloned());
            c
        }
        Some("pytest") => {
            let mut c = vec![
                "python3".into(),
                "-m".into(),
                "pytest".into(),
                "--collect-only".into(),
                "-q".into(),
            ];
            c.extend(disc.args.iter().cloned());
            c
        }
        Some("vitest") => {
            let mut c = if direct_vitest {
                vec!["vitest".into(), "list".into()]
            } else {
                vec!["npx".into(), "--no-install".into(), "vitest".into(), "list".into()]
            };
            c.extend(disc.args.iter().cloned());
            c
        }
        Some("cargo") => {
            let mut c = vec![
                "cargo".into(),
                "test".into(),
                "--no-run".into(),
                "--message-format=json".into(),
            ];
            c.extend(disc.args.iter().cloned());
            c
        }
        Some(other) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown discover preset `{other}` (expected ctest, pytest, vitest, cargo)"),
            ));
        }
        None => {
            if disc.cmd.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("discover `{}` requires either `preset` or `cmd`", disc.name),
                ));
            }
            disc.cmd.clone()
        }
    };

    let (code, stdout, stderr, ws_root, captured_trace) = run_in_temp_workspace(
        repo_dir,
        snapshot_id,
        commit_oid,
        daemon_sock,
        if use_stable_ws { Some(stable_build_ws) } else { None },
        mode,
        build_dir,
        &discover_cmd,
        disc.cwd.as_deref(),
        &disc_env,
        &resolved_links,
        can_cache_discover && !use_stable_ws,
        disc.timeout_secs.unwrap_or(defaults.timeout_secs),
        threads,
    )?;
    if code != 0 {
        return Err(io::Error::other(format!(
            "discover `{}` failed (exit {code}): {}",
            disc.name,
            stderr.trim()
        )));
    }
    let mut known_roots: Vec<String> = Vec::with_capacity(1 + build_ws_roots.len());
    known_roots.push(ws_root.to_string_lossy().into_owned());
    for br in build_ws_roots {
        if !known_roots.contains(br) {
            known_roots.push(br.clone());
        }
    }
    let normalize_ws = |raw: &str| -> String {
        for pref in &known_roots {
            if raw == pref.as_str() {
                return "$GIV_WS_ROOT".to_string();
            }
            if let Some(rest) = raw.strip_prefix(&format!("{pref}/")) {
                return format!("$GIV_WS_ROOT/{rest}");
            }
        }
        raw.to_string()
    };
    let normalize_cwd = |raw: &str| -> Option<String> {
        for pref in &known_roots {
            if raw == pref.as_str() {
                return Some(".".to_string());
            }
            if let Some(rest) = raw.strip_prefix(&format!("{pref}/")) {
                return Some(rest.to_string());
            }
        }
        Some(raw.to_string())
    };

    let mut out = Vec::new();
    match preset {
        Some("ctest") => {
            let v: Value = serde_json::from_str(&stdout).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("ctest --show-only=json-v1 returned invalid JSON: {e}"),
                )
            })?;
            let tests = v["tests"].as_array().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "ctest JSON missing `tests` array")
            })?;
            for t in tests {
                let Some(tname) = t["name"].as_str() else {
                    continue;
                };
                let cmd_raw: Vec<String> = t["command"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(normalize_ws)).collect())
                    .unwrap_or_default();
                if cmd_raw.is_empty() {
                    continue;
                }
                let mut cwd_opt: Option<String> = None;
                if let Some(props) = t["properties"].as_array() {
                    for p in props {
                        if p["name"].as_str() == Some("WORKING_DIRECTORY") {
                            if let Some(val) = p["value"].as_str() {
                                cwd_opt = normalize_cwd(val);
                            }
                        }
                    }
                }
                // Automatically fingerprint the compiled test executable (`command[0]`) when it is an external binary path!
                let mut extra_fp = Vec::new();
                if let Some(exe) = cmd_raw.first() {
                    if exe.starts_with('/') && !exe.starts_with("$GIV_WS_ROOT") && Path::new(exe).is_file() {
                        extra_fp.push(exe.clone());
                    }
                }
                out.push(base_from_disc(
                    format!("{}:{tname}", disc.name),
                    cmd_raw,
                    cwd_opt,
                    extra_fp,
                ));
            }
        }
        Some("pytest") => {
            let by_case = disc.by.as_deref() == Some("case");
            let mut items: Vec<String> = Vec::new();
            let mut seen = BTreeSet::new();
            for line in stdout.lines() {
                let l = line.trim();
                if l.is_empty() || !l.contains("::") {
                    continue;
                }
                let item = if by_case {
                    l.to_string()
                } else {
                    l.split("::").next().unwrap_or(l).to_string()
                };
                if seen.insert(item.clone()) {
                    items.push(item);
                }
            }
            for item in items {
                let mut cmd = vec!["python3".into(), "-m".into(), "pytest".into(), "-q".into()];
                cmd.extend(disc.run_args.iter().cloned());
                cmd.push(item.clone());
                out.push(base_from_disc(
                    format!("{}:{item}", disc.name),
                    cmd,
                    None,
                    Vec::new(),
                ));
            }
        }
        Some("vitest") => {
            let by_case = disc.by.as_deref() == Some("case");
            let mut seen = BTreeSet::new();
            for line in stdout.lines() {
                let l = line.trim();
                if l.is_empty() || !l.contains(" > ") {
                    continue;
                }
                let Some((file_part, case_part)) = l.split_once(" > ") else {
                    continue;
                };
                let file = file_part.trim().to_string();
                if by_case {
                    let key = format!("{file}::{case_part}");
                    if seen.insert(key.clone()) {
                        let mut cmd = if direct_vitest {
                            vec![
                                "vitest".into(),
                                "run".into(),
                                file,
                                "-t".into(),
                                case_part.trim().to_string(),
                            ]
                        } else {
                            vec![
                                "npx".into(),
                                "--no-install".into(),
                                "vitest".into(),
                                "run".into(),
                                file,
                                "-t".into(),
                                case_part.trim().to_string(),
                            ]
                        };
                        cmd.extend(disc.run_args.iter().cloned());
                        out.push(base_from_disc(format!("{}:{key}", disc.name), cmd, None, Vec::new()));
                    }
                } else if seen.insert(file.clone()) {
                    let mut cmd = if direct_vitest {
                        vec!["vitest".into(), "run".into(), file.clone()]
                    } else {
                        vec![
                            "npx".into(),
                            "--no-install".into(),
                            "vitest".into(),
                            "run".into(),
                            file.clone(),
                        ]
                    };
                    cmd.extend(disc.run_args.iter().cloned());
                    out.push(base_from_disc(format!("{}:{file}", disc.name), cmd, None, Vec::new()));
                }
            }
        }
        Some("cargo") => {
            let mut seen = BTreeSet::new();
            for line in stdout.lines() {
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if v["reason"].as_str() != Some("compiler-artifact") {
                    continue;
                }
                if v["profile"]["test"].as_bool() != Some(true) {
                    continue;
                }
                let Some(exe) = v["executable"].as_str() else {
                    continue;
                };
                let tname = v["target"]["name"].as_str().unwrap_or("test");
                let pkg = v["package_id"].as_str().unwrap_or("").split('/').next().unwrap_or("");
                let label = if pkg.is_empty() {
                    format!("{}:{tname}", disc.name)
                } else {
                    format!("{}:{tname}", disc.name)
                };
                let exe_norm = normalize_ws(exe);
                if seen.insert(exe_norm.clone()) {
                    let mut cmd = vec![exe_norm.clone()];
                    cmd.extend(disc.run_args.iter().cloned());
                    let extra_fp = if !exe_norm.starts_with("$GIV_WS_ROOT") && Path::new(exe).is_file() {
                        vec![exe.to_string()]
                    } else {
                        Vec::new()
                    };
                    out.push(base_from_disc(label, cmd, None, extra_fp));
                }
            }
        }
        _ => {
            // Universal JSON discovery protocol: stdout is a JSON array of `TapTargetSpec` objects!
            let specs: Vec<TapTargetSpec> = serde_json::from_str(&stdout).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("discover `{}` returned invalid JSON target array: {e}", disc.name),
                )
            })?;
            for mut s in specs {
                if !s.name.contains(':') && !disc.name.is_empty() {
                    s.name = format!("{}:{}", disc.name, s.name);
                }
                if s.cwd.is_none() {
                    s.cwd = disc.cwd.clone();
                }
                if s.build.is_none() {
                    s.build = disc.build.clone();
                }
                if s.hermetic.is_none() {
                    s.hermetic = disc.hermetic;
                }
                if s.serial.is_none() {
                    s.serial = disc.serial;
                }
                if s.retries.is_none() {
                    s.retries = disc.retries;
                }
                if s.timeout_secs.is_none() {
                    s.timeout_secs = disc.timeout_secs;
                }
                if s.writable.is_none() {
                    s.writable = disc.writable;
                }
                if s.trace_reads.is_none() {
                    s.trace_reads = disc.trace_reads;
                }
                if s.stage.is_none() {
                    s.stage = disc.stage.clone();
                }
                for fp in &disc.extra_fingerprints {
                    if !s.extra_fingerprints.contains(fp) {
                        s.extra_fingerprints.push(fp.clone());
                    }
                }
                for w in &disc.watch_env {
                    if !s.watch_env.contains(w) {
                        s.watch_env.push(w.clone());
                    }
                }
                for (k, v) in &disc.env {
                    s.env.entry(k.clone()).or_insert_with(|| v.clone());
                }
                s.link_deps = merge_string_lists(&merged_links, &s.link_deps);
                out.push(resolve_static_target(&s, defaults));
            }
        }
    }

    // Persist Constructive Trace / static-inputs discovery cache entry so future runs skip
    // expensive runner discovery (e.g. `vitest list`, `cargo test --no-run`) in < 2 ms!
    if can_cache_discover && !out.is_empty() {
        let trace_for_cache: Option<(Vec<String>, Vec<String>, Vec<String>, Vec<String>)> =
            if !use_stable_ws {
                captured_trace.as_ref().filter(|tr| !tr.truncated).map(|tr| {
                    (
                        disc.inputs.clone(),
                        tr.read_files.clone(),
                        tr.listed_dirs.clone(),
                        tr.missing_paths.clone(),
                    )
                })
            } else if !disc.inputs.is_empty() {
                Some((disc.inputs.clone(), Vec::new(), Vec::new(), Vec::new()))
            } else {
                None
            };
        if let Some((static_inputs, read_files, listed_dirs, missing_paths)) = trace_for_cache {
            let key_target = format!("discover:{}", disc.name);
            if let Ok(trace_digest) = meta::compute_trace_digest(
                store,
                tree_oid,
                &key_target,
                Some(&disc_fp),
                &static_inputs,
                &read_files,
                &listed_dirs,
                &missing_paths,
            ) {
                let mut external_digests = BTreeMap::new();
                for t in &out {
                    for fp in &t.extra_fingerprints {
                        if fp.starts_with('/') && !external_digests.contains_key(fp) {
                            if let Ok(Some(h)) = hash_single_external_file(Path::new(fp)) {
                                external_digests.insert(fp.clone(), h);
                            }
                        }
                    }
                }
                if let Ok(targets_json) = serde_json::to_value(&out) {
                    let entry = DiscoverCacheEntry {
                        discover_name: disc.name.clone(),
                        trace_digest,
                        extra_fingerprint: Some(disc_fp),
                        static_inputs,
                        read_files,
                        listed_dirs,
                        missing_paths,
                        targets_json,
                        external_digests,
                        recorded_at_ms: meta::now_unix_ms(),
                    };
                    let _ = meta.record_discover_cache(&entry);
                }
            }
        }
    }
    Ok(out)
}

// ============================================================================
// Phase 1: `giv tap run` / `giv tap list`
// ============================================================================

#[derive(Clone, Debug)]
pub struct TapRunOptions {
    pub repo_dir: PathBuf,
    pub snapshot_id: Option<String>,
    pub rev: Option<String>,
    pub config_path: Option<PathBuf>,
    pub daemon_socket: Option<PathBuf>,
    pub build_dir: Option<PathBuf>,
    pub mode: ExecMode,
    pub stage: Option<String>,
    pub filter: Option<String>,
    pub shard: Option<(usize, usize)>,
    pub jobs: Option<usize>,
    pub no_cache: bool,
    pub no_trace: bool,
    pub list_only: bool,
    pub threads: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TargetRunResult {
    pub name: String,
    /// `"cached_pass"` | `"pass"` | `"flaky_pass"` | `"fail"` | `"build_failed"`
    pub status: String,
    pub cached: bool,
    pub flaky: bool,
    pub attempts: usize,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_digest: Option<Oid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_counts: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_tail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapRunReport {
    pub ok: bool,
    pub repo: PathBuf,
    pub config_source: String,
    pub commit_oid: Oid,
    pub tree_oid: Oid,
    pub snapshot_id: Option<String>,
    pub total: usize,
    pub passed: usize,
    pub cached: usize,
    pub flaky: usize,
    pub failed: usize,
    pub duration_ms: u64,
    pub builds: Vec<Value>,
    pub targets: Vec<TargetRunResult>,
}

fn resolve_target_tree(
    repo_dir: &Path,
    snapshot_id: Option<&str>,
    rev: Option<&str>,
) -> io::Result<(MetaStore, ObjectStore, Oid, Oid, Option<String>)> {
    let meta = MetaStore::open_readonly(repo_dir)?;
    let base_git = meta.config().base_git_dir.map(PathBuf::from);
    let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())?;
    let (commit_oid, tree_oid, sid) = if let Some(s) = snapshot_id {
        let snap = meta.get_snapshot(s).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("snapshot `{s}` not found in {}", repo_dir.display()),
            )
        })?;
        let t = snap.tree_oid.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("snapshot `{s}` has no materialized tree_oid"),
            )
        })?;
        (snap.base_commit, t, Some(snap.id))
    } else {
        let spec = rev.unwrap_or("main");
        let cid = meta
            .resolve_named(spec)
            .or_else(|| store.resolve_oid_prefix(spec).ok().flatten())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("revision `{spec}` not found in {}", repo_dir.display()),
                )
            })?;
        let t = store.commit_tree(&cid)?;
        (cid, t, None)
    };
    Ok((meta, store, commit_oid, tree_oid, sid))
}

fn run_tap_with_daemon(opts: &TapRunOptions, daemon: &TapDaemon) -> io::Result<TapRunReport> {
    let started = Instant::now();
    let repo_dir = fs::canonicalize(&opts.repo_dir).unwrap_or_else(|_| opts.repo_dir.clone());
    let (meta, store, commit_oid, tree_oid, snapshot_id) =
        resolve_target_tree(&repo_dir, opts.snapshot_id.as_deref(), opts.rev.as_deref())?;

    let (cfg, config_source) = load_tap_config(&store, &tree_oid, opts.config_path.as_deref())?;

    let build_dir = opts
        .build_dir
        .clone()
        .unwrap_or_else(|| repo_dir.join("tap-build"));
    fs::create_dir_all(&build_dir)?;

    let filter_re: Option<Regex> = match &opts.filter {
        Some(f) if !f.is_empty() => Some(
            Regex::new(f)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid --filter regex `{f}`: {e}")))?,
        ),
        _ => None,
    };

    // 1. Pre-filter by `--stage` so excluded stages skip unneeded [[build]] and [[discover]] work!
    let want_stage = opts.stage.as_deref().filter(|s| !s.is_empty() && *s != "all");
    let stage_matches = |st: Option<&str>| -> bool {
        let Some(want) = want_stage else { return true };
        let s = st.unwrap_or("all");
        s == "all" || s == want
    };
    let base_git_dir = meta.config().base_git_dir.map(PathBuf::from);
    let default_links = resolve_link_deps(base_git_dir.as_deref(), &cfg.defaults.link_deps);

    let mut build_map: HashMap<String, TapBuildSpec> = HashMap::new();
    for b in &cfg.build {
        build_map.insert(b.name.clone(), b.clone());
    }

    let mut needed_builds: Vec<String> = Vec::new();
    let mut seen_builds = BTreeSet::new();
    for d in &cfg.discover {
        if !stage_matches(d.stage.as_deref()) {
            continue;
        }
        if let Some(ref b) = d.build {
            if !b.is_empty() && seen_builds.insert(b.clone()) {
                needed_builds.push(b.clone());
            }
        }
    }
    for t in &cfg.target {
        if !stage_matches(t.stage.as_deref()) {
            continue;
        }
        if let Some(ref b) = t.build {
            if !b.is_empty() && seen_builds.insert(b.clone()) {
                needed_builds.push(b.clone());
            }
        }
    }

    let mut build_outcomes: HashMap<String, Result<u64, String>> = HashMap::new();
    let mut build_reports: Vec<Value> = Vec::new();
    let mut build_ws_roots: Vec<String> = Vec::new();
    let stable_build_ws = format!(
        "tap-build-{}",
        Oid::hash_git_object(ObjKind::Blob, build_dir.to_string_lossy().as_bytes()).short(10)
    );
    if !opts.list_only {
        for bname in &needed_builds {
            let Some(bspec) = build_map.get(bname) else {
                build_outcomes.insert(bname.clone(), Err(format!("unknown build step `{bname}`")));
                continue;
            };
            let b0 = Instant::now();
            let b_links = resolve_link_deps(
                base_git_dir.as_deref(),
                &merge_string_lists(&cfg.defaults.link_deps, &bspec.link_deps),
            );
            let (code, _out, err, b_ws_root, _) = run_in_temp_workspace(
                &repo_dir,
                snapshot_id.as_deref(),
                &commit_oid,
                daemon.socket(),
                daemon.socket().map(|_| stable_build_ws.as_str()),
                opts.mode,
                &build_dir,
                &bspec.cmd,
                bspec.cwd.as_deref(),
                &bspec.env,
                &b_links,
                false,
                bspec.timeout_secs.unwrap_or(cfg.defaults.timeout_secs),
                opts.threads,
            )?;
            let b_root_str = b_ws_root.to_string_lossy().into_owned();
            if !build_ws_roots.contains(&b_root_str) {
                build_ws_roots.push(b_root_str);
            }
            let bms = b0.elapsed().as_millis() as u64;
            if code == 0 {
                build_outcomes.insert(bname.clone(), Ok(bms));
                build_reports.push(json!({ "name": bname, "status": "pass", "duration_ms": bms }));
            } else {
                let msg = format!("build `{bname}` failed (exit {code}): {}", err.trim());
                build_outcomes.insert(bname.clone(), Err(msg.clone()));
                build_reports.push(json!({ "name": bname, "status": "fail", "exit_code": code, "duration_ms": bms, "stderr_tail": err }));
            }
        }
    }

    // 1b. Optional global toolchain/environment fingerprint command (computed once, feeds discover & target caches).
    let global_fp = if !opts.list_only && !cfg.defaults.fingerprint_cmd.is_empty() {
        let (code, out, _, _, _) = run_in_temp_workspace(
            &repo_dir,
            snapshot_id.as_deref(),
            &commit_oid,
            daemon.socket(),
            None,
            opts.mode,
            &build_dir,
            &cfg.defaults.fingerprint_cmd,
            None,
            &BTreeMap::new(),
            &default_links,
            false,
            60,
            opts.threads,
        )?;
        if code == 0 {
            out.trim().to_string()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    // 2. Collect static + dynamically discovered targets.
    let mut all_targets: Vec<ResolvedTarget> = cfg
        .target
        .iter()
        .filter(|t| stage_matches(t.stage.as_deref()))
        .map(|t| resolve_static_target(t, &cfg.defaults))
        .collect();

    for disc in &cfg.discover {
        if !stage_matches(disc.stage.as_deref()) {
            continue;
        }
        if let Some(ref b) = disc.build {
            if let Some(Err(msg)) = build_outcomes.get(b) {
                all_targets.push(ResolvedTarget {
                    name: format!("{}:<discover>", disc.name),
                    cmd: Vec::new(),
                    cwd: disc.cwd.clone(),
                    inputs: Vec::new(),
                    extra_fingerprints: Vec::new(),
                    watch_env: Vec::new(),
                    env: BTreeMap::new(),
                    link_deps: Vec::new(),
                    build: Some(b.clone()),
                    hermetic: false,
                    serial: false,
                    retries: 0,
                    timeout_secs: cfg.defaults.timeout_secs,
                    writable: true,
                    trace_reads: false,
                    stage: disc.stage.clone().unwrap_or_else(|| "all".into()),
                });
                let _ = msg;
                continue;
            }
        }
        let discovered = discover_targets_for_spec(
            disc,
            &cfg.defaults,
            &meta,
            &store,
            base_git_dir.as_deref(),
            &repo_dir,
            snapshot_id.as_deref(),
            &commit_oid,
            &tree_oid,
            daemon.socket(),
            &stable_build_ws,
            &build_ws_roots,
            &global_fp,
            opts.no_cache,
            opts.no_trace,
            opts.mode,
            &build_dir,
            opts.threads,
        )?;
        all_targets.extend(discovered);
    }

    // Apply stage, filter, and shard filters.
    all_targets.retain(|t| {
        if let Some(st) = want_stage {
            if t.stage != "all" && t.stage != st {
                return false;
            }
        }
        if let Some(ref re) = filter_re {
            if !re.is_match(&t.name) {
                return false;
            }
        }
        true
    });
    if let Some((shard_idx, shard_total)) = opts.shard {
        if shard_total > 1 {
            all_targets = all_targets
                .into_iter()
                .enumerate()
                .filter(|(i, _)| (i % shard_total) + 1 == shard_idx)
                .map(|(_, t)| t)
                .collect();
        }
    }

    if opts.list_only {
        let targets: Vec<TargetRunResult> = all_targets
            .iter()
            .map(|t| TargetRunResult {
                name: t.name.clone(),
                status: "listed".into(),
                cached: false,
                flaky: false,
                attempts: 0,
                exit_code: 0,
                duration_ms: 0,
                mode: "list".into(),
                input_digest: None,
                trace_counts: None,
                stderr_tail: None,
                stdout_tail: None,
            })
            .collect();
        return Ok(TapRunReport {
            ok: true,
            repo: repo_dir,
            config_source,
            commit_oid,
            tree_oid,
            snapshot_id,
            total: targets.len(),
            passed: 0,
            cached: 0,
            flaky: 0,
            failed: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            builds: build_reports,
            targets,
        });
    }

    // 3. Execute targets across parallel worker pool with Constructive Trace caching & flaky retries.
    let jobs = opts.jobs.unwrap_or(cfg.defaults.jobs).max(1);
    let queue: Arc<Mutex<VecDeque<(usize, ResolvedTarget)>>> =
        Arc::new(Mutex::new(all_targets.into_iter().enumerate().collect()));
    let results: Arc<Mutex<Vec<(usize, TargetRunResult)>>> = Arc::new(Mutex::new(Vec::new()));
    let serial_lock: Arc<Mutex<()>> = Arc::new(Mutex::new(()));

    let worker_count = jobs.min(queue.lock().unwrap().len().max(1)).max(1);
    let build_outcomes_ref = &build_outcomes;
    let global_fp_ref = &global_fp;
    let repo_ref = &repo_dir;
    let build_dir_ref = &build_dir;
    let meta_ref = &meta;
    let store_ref = &store;
    let base_git_ref = base_git_dir.as_deref();
    let snapshot_id_ref = snapshot_id.as_deref();
    let daemon_sock = daemon.socket();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let q = queue.clone();
            let res_acc = results.clone();
            let s_lock = serial_lock.clone();
            scope.spawn(move || loop {
                let Some((idx, target)) = q.lock().unwrap().pop_front() else {
                    break;
                };
                let tr = execute_single_target(
                    &target,
                    build_outcomes_ref,
                    global_fp_ref,
                    base_git_ref,
                    repo_ref,
                    build_dir_ref,
                    meta_ref,
                    store_ref,
                    &commit_oid,
                    &tree_oid,
                    snapshot_id_ref,
                    daemon_sock,
                    opts.mode,
                    opts.no_cache,
                    opts.no_trace,
                    opts.threads,
                    &s_lock,
                );
                res_acc.lock().unwrap().push((idx, tr));
            });
        }
    });

    let mut ordered = Arc::try_unwrap(results).ok().unwrap().into_inner().unwrap();
    ordered.sort_by_key(|(i, _)| *i);
    let targets: Vec<TargetRunResult> = ordered.into_iter().map(|(_, r)| r).collect();

    let total = targets.len();
    let cached = targets.iter().filter(|r| r.cached).count();
    let flaky = targets.iter().filter(|r| r.flaky).count();
    let failed = targets.iter().filter(|r| r.status == "fail" || r.status == "build_failed").count();
    let passed = total - failed;

    Ok(TapRunReport {
        ok: failed == 0,
        repo: repo_dir,
        config_source,
        commit_oid,
        tree_oid,
        snapshot_id,
        total,
        passed,
        cached,
        flaky,
        failed,
        duration_ms: started.elapsed().as_millis() as u64,
        builds: build_reports,
        targets,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_single_target(
    target: &ResolvedTarget,
    build_outcomes: &HashMap<String, Result<u64, String>>,
    global_fp: &str,
    base_git_dir: Option<&Path>,
    repo_dir: &Path,
    build_dir: &Path,
    meta: &MetaStore,
    store: &ObjectStore,
    commit_oid: &Oid,
    tree_oid: &Oid,
    snapshot_id: Option<&str>,
    daemon_sock: Option<&Path>,
    mode: ExecMode,
    no_cache: bool,
    no_trace: bool,
    threads: usize,
    serial_lock: &Mutex<()>,
) -> TargetRunResult {
    if let Some(ref b) = target.build {
        if let Some(Err(msg)) = build_outcomes.get(b) {
            return TargetRunResult {
                name: target.name.clone(),
                status: "build_failed".into(),
                cached: false,
                flaky: false,
                attempts: 0,
                exit_code: 1,
                duration_ms: 0,
                mode: "build".into(),
                input_digest: None,
                trace_counts: None,
                stderr_tail: Some(msg.clone()),
                stdout_tail: None,
            };
        }
    }

    let resolved_links = resolve_link_deps(base_git_dir, &target.link_deps);
    let extra_fp = match compute_extra_fingerprint(target, &resolved_links, global_fp, build_dir, repo_dir) {
        Ok(fp) => fp,
        Err(e) => {
            return TargetRunResult {
                name: target.name.clone(),
                status: "fail".into(),
                cached: false,
                flaky: false,
                attempts: 0,
                exit_code: 1,
                duration_ms: 0,
                mode: "fingerprint".into(),
                input_digest: None,
                trace_counts: None,
                stderr_tail: Some(format!("fingerprint error: {e}")),
                stdout_tail: None,
            };
        }
    };

    let use_trace = target.trace_reads && !no_trace && daemon_sock.is_some();

    // Fast Constructive Trace cache probe BEFORE acquiring serial lock or creating a workspace!
    if target.hermetic && !no_cache {
        if use_trace {
            if let Ok(Some((_hit, tmpl))) =
                meta.lookup_constructive_cache(store, tree_oid, &target.name, Some(&extra_fp), false)
            {
                return TargetRunResult {
                    name: target.name.clone(),
                    status: "cached_pass".into(),
                    cached: true,
                    flaky: false,
                    attempts: 0,
                    exit_code: 0,
                    duration_ms: 0,
                    mode: "trace_cache".into(),
                    input_digest: Some(tmpl.trace_digest),
                    trace_counts: Some(json!({
                        "read_files": tmpl.read_files.len(),
                        "listed_dirs": tmpl.listed_dirs.len(),
                        "missing_paths": tmpl.missing_paths.len(),
                    })),
                    stderr_tail: None,
                    stdout_tail: None,
                };
            }
        } else {
            let base_d = if !target.inputs.is_empty() {
                crate::meta::compute_inputs_digest(store, tree_oid, &target.inputs)
                    .map(|(d, _)| d)
                    .unwrap_or(*tree_oid)
            } else {
                *tree_oid
            };
            let mut buf = Vec::with_capacity(64 + extra_fp.len());
            buf.extend_from_slice(b"giv-obs-fp-v1\n");
            buf.extend_from_slice(base_d.as_bytes());
            buf.push(0);
            buf.extend_from_slice(extra_fp.as_bytes());
            let key = Oid::hash_git_object(ObjKind::Blob, &buf);
            let hits = meta.query_observations_by_inputs(&key, Some(&target.name));
            if hits.last().is_some_and(|o| o.status == "pass") {
                return TargetRunResult {
                    name: target.name.clone(),
                    status: "cached_pass".into(),
                    cached: true,
                    flaky: false,
                    attempts: 0,
                    exit_code: 0,
                    duration_ms: 0,
                    mode: "cache".into(),
                    input_digest: Some(key),
                    trace_counts: None,
                    stderr_tail: None,
                    stdout_tail: None,
                };
            }
        }
    }

    let _serial_guard = if target.serial {
        Some(serial_lock.lock().unwrap())
    } else {
        None
    };

    let build_str = build_dir.to_string_lossy().into_owned();
    let repo_str = repo_dir.to_string_lossy().into_owned();
    let static_vars = [
        ("GIV_TAP_BUILD_DIR", build_str.as_str()),
        ("GIV_REPO", repo_str.as_str()),
    ];
    let mut env_vars: Vec<(String, String)> = vec![("GIV_TAP_BUILD_DIR".into(), build_str.clone())];
    for (k, v) in &target.env {
        env_vars.push((k.clone(), expand_vars(v, &static_vars)));
    }

    let max_attempts = target.retries + 1;
    let mut total_ms = 0u64;
    let mut last_res: Option<exec::ExecResult> = None;
    let mut last_err: Option<String> = None;

    for attempt in 1..=max_attempts {
        let cmd_expanded: Vec<String> = target
            .cmd
            .iter()
            .map(|a| expand_vars(a, &static_vars))
            .collect();
        let cwd_expanded = target.cwd.as_deref().map(|c| expand_vars(c, &static_vars));

        let exec_opts = ExecOptions {
            repo_dir: repo_dir.to_path_buf(),
            snapshot_id: snapshot_id.map(str::to_string),
            rev: if snapshot_id.is_none() {
                Some(commit_oid.to_hex())
            } else {
                None
            },
            mode,
            daemon_socket: daemon_sock.map(Path::to_path_buf),
            writable: target.writable,
            trace_reads: use_trace,
            extra_fingerprint: Some(extra_fp.clone()),
            workdir_rel: cwd_expanded,
            env_vars: env_vars.clone(),
            link_deps: resolved_links.clone(),
            timeout_secs: Some(target.timeout_secs),
            cache_target: Some(target.name.clone()),
            input_paths: target.inputs.clone(),
            skip_if_cached: false,
            record_obs: target.hermetic,
            json_output: false,
            capture_output: true,
            threads,
            command: cmd_expanded,
        };
        match exec::run_exec_result(exec_opts) {
            Ok(res) => {
                total_ms += res.duration_ms;
                let ok = res.exit_code == 0;
                last_res = Some(res);
                if ok {
                    let flaky = attempt > 1;
                    let r = last_res.unwrap();
                    return TargetRunResult {
                        name: target.name.clone(),
                        status: if flaky { "flaky_pass".into() } else { "pass".into() },
                        cached: false,
                        flaky,
                        attempts: attempt,
                        exit_code: 0,
                        duration_ms: total_ms,
                        mode: r.mode,
                        input_digest: r.input_digest,
                        trace_counts: trace_counts_json(r.trace.as_ref()),
                        stderr_tail: None,
                        stdout_tail: None,
                    };
                }
            }
            Err(e) => {
                last_err = Some(e.to_string());
            }
        }
    }

    if let Some(r) = last_res {
        TargetRunResult {
            name: target.name.clone(),
            status: "fail".into(),
            cached: false,
            flaky: false,
            attempts: max_attempts,
            exit_code: r.exit_code,
            duration_ms: total_ms,
            mode: r.mode,
            input_digest: r.input_digest,
            trace_counts: trace_counts_json(r.trace.as_ref()),
            stderr_tail: r.stderr_tail,
            stdout_tail: r.stdout_tail,
        }
    } else {
        TargetRunResult {
            name: target.name.clone(),
            status: "fail".into(),
            cached: false,
            flaky: false,
            attempts: max_attempts,
            exit_code: 1,
            duration_ms: total_ms,
            mode: "error".into(),
            input_digest: None,
            trace_counts: None,
            stderr_tail: last_err,
            stdout_tail: None,
        }
    }
}

fn trace_counts_json(tr: Option<&ReadTrace>) -> Option<Value> {
    tr.map(|t| {
        json!({
            "read_files": t.read_files.len(),
            "listed_dirs": t.listed_dirs.len(),
            "missing_paths": t.missing_paths.len(),
            "truncated": t.truncated,
        })
    })
}

pub fn run_tap(opts: TapRunOptions) -> io::Result<TapRunReport> {
    let repo_dir = fs::canonicalize(&opts.repo_dir).unwrap_or_else(|_| opts.repo_dir.clone());
    let daemon = TapDaemon::connect_or_spawn(
        &repo_dir,
        opts.daemon_socket.as_deref(),
        opts.mode,
        opts.threads,
    )?;
    run_tap_with_daemon(&opts, &daemon)
}

// ============================================================================
// Phase 2: Automatic Culprit Bisect (`giv tap bisect`) & Postsubmit Batch Watch (`giv tap watch`)
// ============================================================================

#[derive(Clone, Debug)]
pub struct TapBisectOptions {
    pub repo_dir: PathBuf,
    pub good_rev: String,
    pub bad_rev: String,
    pub target_name: String,
    pub config_path: Option<PathBuf>,
    pub daemon_socket: Option<PathBuf>,
    pub build_dir: Option<PathBuf>,
    pub mode: ExecMode,
    pub no_cache: bool,
    pub threads: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BisectStep {
    pub commit: Oid,
    pub status: String,
    pub cached: bool,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapBisectReport {
    pub target: String,
    pub good_commit: Oid,
    pub bad_commit: Oid,
    pub last_good_commit: Oid,
    pub culprit_commit: Oid,
    pub culprit_change_id: Option<String>,
    pub culprit_author: String,
    pub culprit_subject: String,
    pub chain_len: usize,
    pub steps: Vec<BisectStep>,
    pub duration_ms: u64,
}

fn extract_change_id_from_commit(meta: &MetaStore, commit_oid: &Oid, message: &str) -> Option<String> {
    for line in message.lines().rev() {
        if let Some(cid) = line.trim().strip_prefix("Giv-Change-Id:") {
            let trimmed = cid.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    for ch in meta.list_changes(None) {
        if ch.landed_oid == Some(*commit_oid) || ch.revisions.iter().any(|r| r.commit_oid == *commit_oid) {
            return Some(ch.id);
        }
    }
    None
}

fn first_parent_chain(store: &ObjectStore, good: &Oid, bad: &Oid, max_len: usize) -> io::Result<Vec<Oid>> {
    let mut rev_chain = Vec::new();
    let mut cur = *bad;
    let mut seen = BTreeSet::new();
    for _ in 0..max_len {
        if !seen.insert(cur) {
            break;
        }
        rev_chain.push(cur);
        if cur == *good {
            rev_chain.reverse();
            return Ok(rev_chain);
        }
        let c = store.read_commit(&cur)?;
        let Some(&p) = c.parents.first() else {
            break;
        };
        cur = p;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "`good` commit {} is not a first-parent ancestor of `bad` commit {} (within {max_len} commits)",
            good.short(12),
            bad.short(12)
        ),
    ))
}

fn run_bisect_with_daemon(opts: &TapBisectOptions, daemon: &TapDaemon) -> io::Result<TapBisectReport> {
    let started = Instant::now();
    let repo_dir = fs::canonicalize(&opts.repo_dir).unwrap_or_else(|_| opts.repo_dir.clone());
    let meta = MetaStore::open_readonly(&repo_dir)?;
    let base_git = meta.config().base_git_dir.map(PathBuf::from);
    let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())?;

    let resolve = |spec: &str| -> io::Result<Oid> {
        meta.resolve_named(spec)
            .or_else(|| store.resolve_oid_prefix(spec).ok().flatten())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("unknown revision `{spec}`")))
    };
    let good_oid = resolve(&opts.good_rev)?;
    let bad_oid = resolve(&opts.bad_rev)?;
    let chain = first_parent_chain(&store, &good_oid, &bad_oid, 4096)?;
    if chain.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "good and bad commits are identical — nothing to bisect",
        ));
    }

    let exact_filter = format!("^{}$", regex::escape(&opts.target_name));
    let mut lo = 0usize;
    let mut hi = chain.len() - 1;
    let mut steps = Vec::new();

    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let mid_oid = chain[mid];
        let run_opts = TapRunOptions {
            repo_dir: repo_dir.clone(),
            snapshot_id: None,
            rev: Some(mid_oid.to_hex()),
            config_path: opts.config_path.clone(),
            daemon_socket: opts.daemon_socket.clone(),
            build_dir: opts.build_dir.clone(),
            mode: opts.mode,
            stage: None,
            filter: Some(exact_filter.clone()),
            shard: None,
            jobs: Some(1),
            no_cache: opts.no_cache,
            no_trace: false,
            list_only: false,
            threads: opts.threads,
        };
        let rep = run_tap_with_daemon(&run_opts, daemon)?;
        let (st, cached, dur) = match rep.targets.first() {
            Some(t) => (t.status.clone(), t.cached, t.duration_ms),
            None => ("missing_target".into(), false, rep.duration_ms),
        };
        let passed = matches!(st.as_str(), "pass" | "cached_pass" | "flaky_pass");
        steps.push(BisectStep {
            commit: mid_oid,
            status: st,
            cached,
            duration_ms: dur,
        });
        if passed {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    let culprit_oid = chain[hi];
    let last_good_oid = chain[lo];
    let c_obj = store.read_commit(&culprit_oid)?;
    let culprit_change_id = extract_change_id_from_commit(&meta, &culprit_oid, &c_obj.message);

    Ok(TapBisectReport {
        target: opts.target_name.clone(),
        good_commit: good_oid,
        bad_commit: bad_oid,
        last_good_commit: last_good_oid,
        culprit_commit: culprit_oid,
        culprit_change_id,
        culprit_author: c_obj.author.clone(),
        culprit_subject: c_obj.subject().to_string(),
        chain_len: chain.len(),
        steps,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

pub fn run_tap_bisect(opts: TapBisectOptions) -> io::Result<TapBisectReport> {
    let repo_dir = fs::canonicalize(&opts.repo_dir).unwrap_or_else(|_| opts.repo_dir.clone());
    let daemon = TapDaemon::connect_or_spawn(
        &repo_dir,
        opts.daemon_socket.as_deref(),
        opts.mode,
        opts.threads,
    )?;
    run_bisect_with_daemon(&opts, &daemon)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TapWatchState {
    pub ref_name: String,
    pub last_seen_oid: Option<Oid>,
    #[serde(default)]
    pub target_last_green: BTreeMap<String, Oid>,
}

#[derive(Clone, Debug)]
pub struct TapWatchOptions {
    pub repo_dir: PathBuf,
    pub ref_name: String,
    pub config_path: Option<PathBuf>,
    pub daemon_socket: Option<PathBuf>,
    pub admin_control: Option<PathBuf>,
    pub build_dir: Option<PathBuf>,
    pub state_file: Option<PathBuf>,
    pub mode: ExecMode,
    pub stage: Option<String>,
    pub filter: Option<String>,
    pub jobs: Option<usize>,
    pub interval_secs: u64,
    pub once: bool,
    pub force: bool,
    pub auto_bisect: bool,
    pub auto_revert: bool,
    pub json_output: bool,
    pub threads: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapWatchTick {
    pub ref_name: String,
    pub prev_oid: Option<Oid>,
    pub tip_oid: Oid,
    pub batch_commits: usize,
    pub run: TapRunReport,
    pub culprits: Vec<TapBisectReport>,
    pub auto_reverted: Vec<Value>,
}

fn save_watch_state(path: &Path, state: &TapWatchState) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    crate::workspace::write_whole(path, &bytes)
}

fn append_culprit_log(repo_dir: &Path, culprit: &TapBisectReport) {
    let p = repo_dir.join("meta").join("tap-culprits.jsonl");
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        if let Ok(line) = serde_json::to_string(culprit) {
            let _ = writeln!(f, "{line}");
        }
    }
}

pub fn run_tap_watch(opts: TapWatchOptions) -> io::Result<Option<TapWatchTick>> {
    let repo_dir = fs::canonicalize(&opts.repo_dir).unwrap_or_else(|_| opts.repo_dir.clone());
    let state_path = opts
        .state_file
        .clone()
        .unwrap_or_else(|| repo_dir.join("meta").join("tap-state.json"));
    let ref_name = if opts.ref_name.starts_with("refs/") {
        opts.ref_name.clone()
    } else {
        format!("refs/heads/{}", opts.ref_name)
    };

    let daemon = TapDaemon::connect_or_spawn(
        &repo_dir,
        opts.daemon_socket.as_deref(),
        opts.mode,
        opts.threads,
    )?;

    let mut state: TapWatchState = fs::read(&state_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| TapWatchState {
            ref_name: ref_name.clone(),
            ..Default::default()
        });
    state.ref_name = ref_name.clone();

    loop {
        let meta = MetaStore::open_readonly(&repo_dir)?;
        let tip_opt = meta.get_ref(&ref_name).or_else(|| meta.resolve_named(&opts.ref_name));
        let Some(tip_oid) = tip_opt else {
            if opts.once {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("ref `{ref_name}` not found in {}", repo_dir.display()),
                ));
            }
            std::thread::sleep(Duration::from_secs(opts.interval_secs.max(1)));
            continue;
        };

        if !opts.force && state.last_seen_oid == Some(tip_oid) {
            if opts.once {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_secs(opts.interval_secs.max(1)));
            continue;
        }

        let base_git = meta.config().base_git_dir.map(PathBuf::from);
        let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())?;
        let batch_commits = match state.last_seen_oid {
            Some(prev) if prev != tip_oid => first_parent_chain(&store, &prev, &tip_oid, 4096)
                .map(|c| c.len().saturating_sub(1))
                .unwrap_or(1),
            _ => 1,
        };

        let run_opts = TapRunOptions {
            repo_dir: repo_dir.clone(),
            snapshot_id: None,
            rev: Some(tip_oid.to_hex()),
            config_path: opts.config_path.clone(),
            daemon_socket: opts.daemon_socket.clone(),
            build_dir: opts.build_dir.clone(),
            mode: opts.mode,
            stage: opts.stage.clone(),
            filter: opts.filter.clone(),
            shard: None,
            jobs: opts.jobs,
            no_cache: false,
            no_trace: false,
            list_only: false,
            threads: opts.threads,
        };
        if let Some(sock) = daemon.socket() {
            let _ = rpc_call(sock, &json!({ "op": "refresh" }));
        }
        let report = run_tap_with_daemon(&run_opts, &daemon)?;

        let mut culprits = Vec::new();
        let mut reverted_commits = BTreeSet::new();
        let mut auto_reverted = Vec::new();

        for tr in &report.targets {
            if matches!(tr.status.as_str(), "pass" | "cached_pass" | "flaky_pass") {
                state.target_last_green.insert(tr.name.clone(), tip_oid);
            } else if tr.status == "fail" && opts.auto_bisect {
                if let Some(&good_oid) = state.target_last_green.get(&tr.name) {
                    if good_oid != tip_oid {
                        let b_opts = TapBisectOptions {
                            repo_dir: repo_dir.clone(),
                            good_rev: good_oid.to_hex(),
                            bad_rev: tip_oid.to_hex(),
                            target_name: tr.name.clone(),
                            config_path: opts.config_path.clone(),
                            daemon_socket: opts.daemon_socket.clone(),
                            build_dir: opts.build_dir.clone(),
                            mode: opts.mode,
                            no_cache: false,
                            threads: opts.threads,
                        };
                        if let Ok(culprit) = run_bisect_with_daemon(&b_opts, &daemon) {
                            append_culprit_log(&repo_dir, &culprit);
                            if opts.auto_revert && reverted_commits.insert(culprit.culprit_commit) {
                                if let Some(ref ctrl) = opts.admin_control {
                                    if let Ok(rv) = rpc_call(
                                        ctrl,
                                        &json!({
                                            "op": "revert",
                                            "rev": culprit.culprit_commit.to_hex(),
                                            "target": ref_name,
                                        }),
                                    ) {
                                        auto_reverted.push(rv);
                                    }
                                }
                            }
                            culprits.push(culprit);
                        }
                    }
                }
            }
        }

        let prev_oid = state.last_seen_oid;
        state.last_seen_oid = Some(tip_oid);
        save_watch_state(&state_path, &state)?;

        let tick = TapWatchTick {
            ref_name: ref_name.clone(),
            prev_oid,
            tip_oid,
            batch_commits,
            run: report,
            culprits,
            auto_reverted,
        };

        if opts.once {
            return Ok(Some(tick));
        }

        if opts.json_output {
            println!("{}", serde_json::to_string(&tick).unwrap());
        } else {
            eprintln!(
                "giv tap watch: ref={} tip={} batch={} total={} pass={} cached={} fail={} culprits={}",
                tick.ref_name,
                tick.tip_oid.short(10),
                tick.batch_commits,
                tick.run.total,
                tick.run.passed,
                tick.run.cached,
                tick.run.failed,
                tick.culprits.len(),
            );
            for c in &tick.culprits {
                eprintln!(
                    "  CULPRIT target={} commit={} change={} subject={}",
                    c.target,
                    c.culprit_commit.short(10),
                    c.culprit_change_id.as_deref().unwrap_or("-"),
                    c.culprit_subject
                );
            }
        }
        std::thread::sleep(Duration::from_secs(opts.interval_secs.max(1)));
    }
}

pub fn print_human_report(rep: &TapRunReport) {
    println!(
        "giv tap: tree={} total={} pass={} (cached={}, flaky={}) fail={} ({} ms)",
        rep.tree_oid.short(12),
        rep.total,
        rep.passed,
        rep.cached,
        rep.flaky,
        rep.failed,
        rep.duration_ms
    );
    for t in &rep.targets {
        let tag = match t.status.as_str() {
            "cached_pass" => "CACHED",
            "pass" => "PASS  ",
            "flaky_pass" => "FLAKY ",
            "listed" => "TARGET",
            "build_failed" => "BFAIL ",
            _ => "FAIL  ",
        };
        let extra = match &t.trace_counts {
            Some(c) => format!(
                " [reads={} dirs={} neg={}]",
                c["read_files"].as_u64().unwrap_or(0),
                c["listed_dirs"].as_u64().unwrap_or(0),
                c["missing_paths"].as_u64().unwrap_or(0),
            ),
            None => String::new(),
        };
        println!("  [{tag}] {:36} {:>6} ms{extra}", t.name, t.duration_ms);
        if t.status == "fail" || t.status == "build_failed" {
            if let Some(ref err) = t.stderr_tail {
                for line in err.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev() {
                    println!("           | {line}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_parser_handles_defaults_builds_targets_discover_multiline_and_inline_env() {
        let raw = r#"
# TAP config example
[defaults]
jobs = 8
retries = 1
watch_env = ["RUSTFLAGS", "CC"]
link_deps = ["node_modules"]

[[build]]
name = "cmake-build"
cmd = [
  "cmake",
  "--build",
  "$GIV_TAP_BUILD_DIR/cmake",
]

[[target]]
name = "giv-unit"
cmd = ["cargo", "test", "--release", "--offline"]
cwd = "packages/giv"
env = { RUST_BACKTRACE = "1", FOO = 'bar#baz' }
link_deps = [".venv"]
hermetic = true
serial = false

[[discover]]
name = "ctest"
preset = "ctest"
args = ["--test-dir", "$GIV_TAP_BUILD_DIR/cmake"]
build = "cmake-build"
stage = "presubmit"
"#;
        let cfg = parse_tap_config(raw).unwrap();
        assert_eq!(cfg.defaults.jobs, 8);
        assert_eq!(cfg.defaults.retries, 1);
        assert_eq!(cfg.defaults.watch_env, vec!["RUSTFLAGS", "CC"]);
        assert_eq!(cfg.defaults.link_deps, vec!["node_modules"]);
        assert_eq!(cfg.build.len(), 1);
        assert_eq!(cfg.build[0].cmd, vec!["cmake", "--build", "$GIV_TAP_BUILD_DIR/cmake"]);
        assert_eq!(cfg.target.len(), 1);
        assert_eq!(cfg.target[0].env.get("FOO").map(String::as_str), Some("bar#baz"));
        let resolved = resolve_static_target(&cfg.target[0], &cfg.defaults);
        assert_eq!(resolved.link_deps, vec!["node_modules", ".venv"]);
        assert_eq!(cfg.discover.len(), 1);
        assert_eq!(cfg.discover[0].preset.as_deref(), Some("ctest"));
        assert_eq!(cfg.discover[0].stage.as_deref(), Some("presubmit"));
    }
}
