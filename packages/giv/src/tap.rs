//! Universal, language-agnostic TAP (Test Automation Platform) built on `giv`.
//!
//! Works with ANY test runner (`ctest`, `pytest`, `vitest`, shell scripts, custom
//! harnesses) with **zero changes to test code**:
//! 1. **Discovery**: reads `.giv/tap.toml` or `.giv/tap.json` from the target tree/snapshot (or
//!    `--config`), supporting static `[[target]]` entries, `[[build]]` prerequisites, and dynamic
//!    `[[discover]]` commands (JSON array protocol + test-runner presets: `ctest`, `pytest`, `vitest`).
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
use crate::merge;
use crate::meta::{self, DiscoverCacheEntry, MetaStore};
use crate::oid::{ObjKind, Oid};
use crate::sandbox::{self, SandboxContext, SandboxMode, SandboxNet, SandboxPolicy};
use crate::store::ObjectStore;
use crate::tap_index::{
    self, BuildDirStamp, DiffAffectedCache, IndexedBuildEntry, IndexedDiscoverEntry, IndexedTargetTemplate,
    InvertedPathIndex, SuspectAnalysis, TapIndex, TapIndexUpdates, MAX_UNION_TRACE_PATHS,
};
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
    /// Default environment variables injected into builds, targets, and discovery (overridden per-item).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub fingerprint_cmd: Vec<String>,
    /// Repo-relative gitignored dependency dirs (e.g. `["node_modules"]`) to symlink from host/base checkout into ephemeral workspaces.
    #[serde(default)]
    pub link_deps: Vec<String>,
    /// Optional zero-sudo execution sandbox (`"off"` | `"env"` | `"strict"`).
    #[serde(default)]
    pub sandbox: SandboxMode,
    /// Network policy inside `sandbox = "strict"` (`"deny"` | `"allow"`).
    #[serde(default)]
    pub sandbox_net: SandboxNet,
    /// Extra host read-only paths allowed inside `sandbox = "strict"`.
    #[serde(default)]
    pub sandbox_ro: Vec<String>,
    /// Extra host read-write paths allowed inside `sandbox = "strict"`.
    #[serde(default)]
    pub sandbox_rw: Vec<String>,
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
            env: BTreeMap::new(),
            fingerprint_cmd: Vec::new(),
            link_deps: Vec::new(),
            sandbox: SandboxMode::Off,
            sandbox_net: SandboxNet::Deny,
            sandbox_ro: Vec::new(),
            sandbox_rw: Vec::new(),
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
    /// Optional explicit repo-relative input paths/dirs for build change gating (`["src", "CMakeLists.txt"]`).
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Optional output files/dirs (supports `$GIV_TAP_BUILD_DIR`) verified on disk before skipping a build.
    #[serde(default)]
    pub outputs: Vec<String>,
    /// Optional environment variables whose values invalidate the build gate.
    #[serde(default)]
    pub watch_env: Vec<String>,
    /// Allow change-gating/skipping this build when inputs & active build-dir stamp match (default: `defaults.hermetic`).
    #[serde(default)]
    pub hermetic: Option<bool>,
    /// Capture FUSE read trace when `inputs` is empty for zero-config build change gating (default: `defaults.trace_reads`).
    #[serde(default)]
    pub trace_reads: Option<bool>,
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    #[serde(default)]
    pub sandbox_net: Option<SandboxNet>,
    #[serde(default)]
    pub sandbox_ro: Vec<String>,
    #[serde(default)]
    pub sandbox_rw: Vec<String>,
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
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    #[serde(default)]
    pub sandbox_net: Option<SandboxNet>,
    #[serde(default)]
    pub sandbox_ro: Vec<String>,
    #[serde(default)]
    pub sandbox_rw: Vec<String>,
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
    /// Granularity for test-runner presets such as `pytest`/`vitest`: `"file"` (default) or `"case"`.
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
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    #[serde(default)]
    pub sandbox_net: Option<SandboxNet>,
    #[serde(default)]
    pub sandbox_ro: Vec<String>,
    #[serde(default)]
    pub sandbox_rw: Vec<String>,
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
    #[serde(default)]
    pub sandbox: SandboxMode,
    #[serde(default)]
    pub sandbox_net: SandboxNet,
    #[serde(default)]
    pub sandbox_ro: Vec<String>,
    #[serde(default)]
    pub sandbox_rw: Vec<String>,
}

/// Target names are cache and trace identities, not presentation labels. Reject collisions before any result can be
/// stored under one name, for every discovery mechanism and every build tool.
fn ensure_unique_target_names<'a>(targets: impl IntoIterator<Item = &'a ResolvedTarget>) -> io::Result<()> {
    let mut seen = BTreeSet::new();
    let mut duplicate = BTreeSet::new();
    for target in targets {
        if !seen.insert(target.name.as_str()) {
            duplicate.insert(target.name.as_str());
        }
    }
    if duplicate.is_empty() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "discovery produced duplicate target names: {}. Each cached target needs a unique identity; make the \
             discovery command return distinct names",
            duplicate.into_iter().collect::<Vec<_>>().join(", ")
        ),
    ))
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
        if let Some(entry) = store.lookup_path_shallow(tree_oid, cand.as_bytes())? {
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
    #[cfg_attr(not(unix), allow(dead_code))]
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
        #[cfg(unix)]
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

fn host_home_string() -> String {
    env::var("HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| env::var("USERPROFILE").ok().filter(|v| !v.is_empty()))
        .unwrap_or_default()
}

/// Expands `${VAR}` / `$VAR` placeholders from `vars`, plus language-agnostic host placeholders:
/// - `${HOST_HOME}` -> host `HOME` (or `USERPROFILE` on Windows)
/// - `${HOST_ENV:NAME}` -> host env `NAME` (empty string if unset or empty)
/// - `${HOST_ENV:NAME:-fallback}` -> host env `NAME` if set and non-empty, else recursively expanded `fallback`
///
/// Unknown `${...}` expressions (e.g. shell parameter expansions) are preserved verbatim, and
/// substituted values are never re-scanned.
fn expand_vars(raw: &str, vars: &[(&str, &str)]) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                let mut depth = 1usize;
                let mut j = i + 2;
                while j < bytes.len() && depth > 0 {
                    if bytes[j] == b'$' && j + 1 < bytes.len() && bytes[j + 1] == b'{' {
                        depth += 1;
                        j += 2;
                        continue;
                    }
                    if bytes[j] == b'}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    j += 1;
                }
                if depth == 0 {
                    let inner = &raw[i + 2..j];
                    if let Some((_, val)) = vars.iter().find(|(k, _)| *k == inner) {
                        out.push_str(val);
                    } else if inner == "HOST_HOME" {
                        out.push_str(&host_home_string());
                    } else if let Some(spec) = inner.strip_prefix("HOST_ENV:") {
                        let (name, fallback) = match spec.split_once(":-") {
                            Some((n, fb)) => (n, Some(fb)),
                            None => (spec, None),
                        };
                        if let Some(v) = env::var(name).ok().filter(|v| !v.is_empty()) {
                            out.push_str(&v);
                        } else if let Some(fb) = fallback {
                            out.push_str(&expand_vars(fb, vars));
                        }
                    } else {
                        out.push_str(&raw[i..=j]);
                    }
                    i = j + 1;
                    continue;
                }
            } else {
                let rest = &raw[i + 1..];
                if let Some((k, v)) = vars
                    .iter()
                    .filter(|(k, _)| {
                        rest.starts_with(k)
                            && !rest[k.len()..]
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                    })
                    .max_by_key(|(k, _)| k.len())
                {
                    out.push_str(v);
                    i += 1 + k.len();
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn merge_env_maps(
    defaults: &BTreeMap<String, String>,
    specific: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = defaults.clone();
    for (k, v) in specific {
        out.insert(k.clone(), v.clone());
    }
    out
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
        let mut entries = vec![(path.to_path_buf(), true)];
        fn walk(dir: &Path, acc: &mut Vec<(PathBuf, bool)>) -> io::Result<()> {
            for ent in fs::read_dir(dir)? {
                let ent = ent?;
                let name = ent.file_name();
                if name == ".git" || name == "__pycache__" {
                    continue;
                }
                let p = ent.path();
                let is_dir = ent.file_type()?.is_dir();
                if is_dir {
                    walk(&p, acc)?;
                }
                acc.push((p, is_dir));
            }
            Ok(())
        }
        walk(path, &mut entries)?;
        entries.sort();
        for (p, is_dir) in entries {
            if is_dir {
                // Even an empty subdirectory can enable a test.
                out.extend_from_slice(b"D\0");
                out.extend_from_slice(p.to_string_lossy().as_bytes());
                out.push(0);
            } else {
                hash_fs_path(&p, out)?;
            }
        }
    }
    Ok(())
}

fn hash_extra_path(raw: &str, build_dir: &Path, repo_dir: &Path, out: &mut Vec<u8>) -> io::Result<()> {
    let path = expand_vars(
        raw,
        &[
            ("GIV_TAP_BUILD_DIR", &build_dir.to_string_lossy()),
            ("GIV_REPO", &repo_dir.to_string_lossy()),
        ],
    );
    if !path.is_empty() {
        hash_fs_path(Path::new(&path), out)?;
    }
    Ok(())
}

fn hash_output_path(path: &Path) -> io::Result<Option<String>> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(None);
    }
    let mut buf = Vec::with_capacity(256);
    hash_fs_path(path, &mut buf)?;
    Ok(Some(Oid::hash_git_object(ObjKind::Blob, &buf).to_hex()))
}

fn compute_build_extra_fingerprint(
    bspec: &TapBuildSpec,
    defaults: &TapDefaults,
    resolved_links: &[(String, PathBuf)],
    global_fp: &str,
    build_dir: &Path,
    sandbox_mode: SandboxMode,
    sandbox_net: SandboxNet,
) -> String {
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(b"giv-tap-build-fp-v1\n");
    if !global_fp.is_empty() {
        buf.extend_from_slice(b"G\0");
        buf.extend_from_slice(global_fp.as_bytes());
        buf.push(b'\n');
    }
    buf.extend_from_slice(b"BDIR\0");
    buf.extend_from_slice(build_dir.to_string_lossy().as_bytes());
    buf.push(b'\n');
    buf.extend_from_slice(b"CMD\0");
    for arg in &bspec.cmd {
        let exp = expand_vars(arg, &[]);
        buf.extend_from_slice(exp.as_bytes());
        buf.push(0);
    }
    buf.push(b'\n');
    if let Some(ref cwd) = bspec.cwd {
        buf.extend_from_slice(b"CWD\0");
        buf.extend_from_slice(cwd.as_bytes());
        buf.push(b'\n');
    }
    let merged_env = merge_env_maps(&defaults.env, &bspec.env);
    for (k, v) in &merged_env {
        let exp = expand_vars(v, &[]);
        buf.extend_from_slice(b"E\0");
        buf.extend_from_slice(k.as_bytes());
        buf.push(b'=');
        buf.extend_from_slice(exp.as_bytes());
        buf.push(b'\n');
    }
    let mut watch_sorted = defaults.watch_env.clone();
    watch_sorted.extend(bspec.watch_env.iter().cloned());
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
    for out_p in &bspec.outputs {
        buf.extend_from_slice(b"O\0");
        buf.extend_from_slice(out_p.as_bytes());
        buf.push(b'\n');
    }
    if sandbox_mode != SandboxMode::Off {
        buf.extend_from_slice(b"SB\0");
        buf.extend_from_slice(sandbox_mode.as_str().as_bytes());
        buf.push(b':');
        buf.extend_from_slice(sandbox_net.as_str().as_bytes());
        buf.push(b'\n');
    }
    Oid::hash_git_object(ObjKind::Blob, &buf).to_hex()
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
            let _ = crate::sys::create_symlink(target, &dst, target.is_dir());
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
    sandbox_mode: SandboxMode,
    sandbox_net: SandboxNet,
) -> io::Result<String> {
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(b"giv-tap-extra-fp-v1\n");
    if !global_fp.is_empty() {
        buf.extend_from_slice(b"G\0");
        buf.extend_from_slice(global_fp.as_bytes());
        buf.push(b'\n');
    }
    buf.extend_from_slice(b"CMD\0");
    for arg in &target.cmd {
        let exp = expand_vars(arg, &[]);
        buf.extend_from_slice(exp.as_bytes());
        buf.push(0);
    }
    buf.push(b'\n');
    if let Some(ref cwd) = target.cwd {
        buf.extend_from_slice(b"CWD\0");
        buf.extend_from_slice(cwd.as_bytes());
        buf.push(b'\n');
    }
    for (k, v) in &target.env {
        let exp = expand_vars(v, &[]);
        buf.extend_from_slice(b"E\0");
        buf.extend_from_slice(k.as_bytes());
        buf.push(b'=');
        buf.extend_from_slice(exp.as_bytes());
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
        hash_extra_path(raw_p, build_dir, repo_dir, &mut buf)?;
    }
    if sandbox_mode != SandboxMode::Off {
        buf.extend_from_slice(b"SB\0");
        buf.extend_from_slice(sandbox_mode.as_str().as_bytes());
        buf.push(b':');
        buf.extend_from_slice(sandbox_net.as_str().as_bytes());
        buf.push(b'\n');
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
        env: merge_env_maps(&defaults.env, &spec.env),
        link_deps: merge_string_lists(&defaults.link_deps, &spec.link_deps),
        build: spec.build.clone().filter(|s| !s.is_empty()),
        hermetic: spec.hermetic.unwrap_or(defaults.hermetic),
        serial: spec.serial.unwrap_or(false),
        retries: spec.retries.unwrap_or(defaults.retries),
        timeout_secs: spec.timeout_secs.unwrap_or(defaults.timeout_secs),
        writable: spec.writable.unwrap_or(defaults.writable),
        trace_reads: spec.trace_reads.unwrap_or(defaults.trace_reads),
        stage: spec.stage.clone().unwrap_or_else(|| "all".into()),
        sandbox: spec.sandbox.unwrap_or(defaults.sandbox),
        sandbox_net: spec.sandbox_net.unwrap_or(defaults.sandbox_net),
        sandbox_ro: merge_string_lists(&defaults.sandbox_ro, &spec.sandbox_ro),
        sandbox_rw: merge_string_lists(&defaults.sandbox_rw, &spec.sandbox_rw),
    }
}

struct TempRunResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
    ws_root: PathBuf,
    trace: Option<ReadTrace>,
    ws_was_new: bool,
}

struct AuxiliaryWorkspace<'a> {
    tmp: &'a Path,
    scratch: Option<(&'a Path, String)>,
    stable_trace: Option<(&'a Path, &'a str)>,
}

impl Drop for AuxiliaryWorkspace<'_> {
    fn drop(&mut self) {
        if let Some((sock, name)) = self.stable_trace {
            let _ = rpc_call(
                sock,
                &json!({ "op": "ws_trace", "name": name, "reset": false, "enable": false }),
            );
        }
        if let Some((sock, name)) = &self.scratch {
            let _ = rpc_call(sock, &json!({ "op": "ws_remove", "name": name }));
        }
        let _ = fs::remove_dir_all(self.tmp);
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
    sandbox: &SandboxPolicy,
    capture_trace: bool,
    timeout_secs: u64,
    threads: usize,
) -> io::Result<TempRunResult> {
    if cmd.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty TAP auxiliary command",
        ));
    }
    // Use an ephemeral workspace (or persistent incremental build workspace via `ws_sync` so
    // Ninja/CMake/Cargo see exact changed-file mtime bumps!) on the shared TapDaemon.
    let ws_tmp = env::temp_dir().join(exec::make_unique_token("giv-tap-aux"));
    fs::create_dir_all(&ws_tmp)?;
    let mut cleanup = AuxiliaryWorkspace {
        tmp: &ws_tmp,
        scratch: None,
        stable_trace: None,
    };
    let trace_ws_name: Option<String>;
    let mut ws_was_new = true;
    let ws_root = if let Some(sock) = daemon_sock {
        if let Some(stable) = stable_ws_name {
            trace_ws_name = if capture_trace { Some(stable.to_string()) } else { None };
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
                ws_was_new = false;
                let st = rpc_call(sock, &json!({ "op": "stat" }))?;
                let mnt = st["mount"]
                    .as_str()
                    .map(PathBuf::from)
                    .ok_or_else(|| io::Error::other("stat returned no mount"))?;
                mnt.join(stable)
            } else {
                ws_was_new = true;
                let mut req = json!({
                    "op": "ws_create",
                    "name": stable,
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
                ws_path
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
            let response = rpc_call(sock, &req);
            // A dropped or malformed reply may follow a successful create. Reclaim only our
            // unique scratch name, never a stable build workspace or an explicitly refused create.
            if !matches!(&response, Err(e) if e.kind() == io::ErrorKind::Other) {
                cleanup.scratch = Some((sock, ws_name));
            }
            response?["path"]
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("ws_create returned no path"))?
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
        src_dir
    };

    let link_bin_dirs = apply_link_deps(&ws_root, link_deps);
    if let (Some(sock), Some(ref tws)) = (daemon_sock, &trace_ws_name) {
        cleanup.stable_trace = stable_ws_name.map(|name| (sock, name));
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
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut explicit_env: Vec<(String, String)> = vec![
        ("GIV_WS_ROOT".into(), ws_root_str.clone()),
        ("GIV_TAP_BUILD_DIR".into(), build_str.clone()),
        ("GIV_REPO".into(), repo_str.clone()),
        ("GIV_COMMIT_OID".into(), commit_oid.to_hex()),
    ];
    if let Some(sid) = snapshot_id {
        explicit_env.push(("GIV_SNAPSHOT_ID".into(), sid.to_string()));
    }
    for (k, v) in env_map {
        explicit_env.push((k.clone(), expand_vars(v, &vars)));
    }
    let path_prefixes: Vec<String> = link_bin_dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let link_dep_targets: Vec<PathBuf> = link_deps.iter().map(|(_, p)| p.clone()).collect();
    let sb_ctx = SandboxContext {
        workdir: &ws_root,
        writable: true,
        scratch_root: &ws_tmp,
        command_prog: &expanded_cmd[0],
        path_prefixes: &path_prefixes,
        link_dep_targets: &link_dep_targets,
        shim_dir: None,
        daemon_sock,
    };
    let sandbox_guard = sandbox::apply(sandbox, &sb_ctx, &mut command, &explicit_env)?;

    let mut child = command.spawn()?;
    let _child_job = crate::sys::ChildJob::attach(&child);
    drop(sandbox_guard);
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
    Ok(TempRunResult {
        exit_code,
        stdout,
        stderr,
        ws_root,
        trace: captured_trace,
        ws_was_new,
    })
}

#[allow(clippy::too_many_arguments)]
fn discover_targets_for_spec(
    disc: &TapDiscoverSpec,
    defaults: &TapDefaults,
    meta: &MetaStore,
    store: &ObjectStore,
    tap_index: &TapIndex,
    index_updates: &Mutex<TapIndexUpdates>,
    build_digests: &HashMap<String, String>,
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
    let use_stable_ws = daemon_sock.is_some() && disc.build.is_some();
    let build_digest_opt = disc.build.as_deref().and_then(|b| build_digests.get(b));
    let can_cache_discover = !no_cache
        && !no_trace
        && disc.hermetic.unwrap_or(defaults.hermetic)
        && ((disc.build.is_none() && (!use_stable_ws || !disc.inputs.is_empty()))
            || (disc.build.is_some() && build_digest_opt.is_some()));

    let disc_fp = {
        let mut buf = Vec::with_capacity(512);
        buf.extend_from_slice(b"giv-tap-discover-fp-v2\n");
        if let Ok(j) = serde_json::to_vec(disc) {
            buf.extend_from_slice(&j);
        }
        buf.push(b'\n');
        buf.extend_from_slice(global_fp.as_bytes());
        buf.push(b'\n');
        if let Some(bd) = build_digest_opt {
            buf.extend_from_slice(b"BUILD_DIGEST=");
            buf.extend_from_slice(bd.as_bytes());
            buf.push(b'\n');
        }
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

    // Keep expressions as keys so a HOST_ENV change is visible even if the old path still exists.
    // Version 1 entries may lack entire dependencies, so they cannot be revalidated.
    let hash_external = |raw: &Path| -> io::Result<Option<String>> {
        let mut buf = Vec::new();
        hash_extra_path(&raw.to_string_lossy(), build_dir, repo_dir, &mut buf)?;
        Ok(Some(Oid::hash_git_object(ObjKind::Blob, &buf).to_hex()))
    };
    if can_cache_discover {
        if let Ok(Some(hit)) = tap_index.lookup_discover(store, tree_oid, &disc.name, &disc_fp, hash_external) {
            if let Ok(cached_targets) = serde_json::from_value::<Vec<ResolvedTarget>>(hit.targets_json) {
                return Ok(cached_targets);
            }
        }
        if let Ok(Some(hit)) = meta.lookup_discover_cache(store, tree_oid, &disc.name, Some(&disc_fp), hash_external) {
            if let Ok(cached_targets) = serde_json::from_value::<Vec<ResolvedTarget>>(hit.targets_json.clone()) {
                index_updates.lock().unwrap().discovers.push(IndexedDiscoverEntry {
                    entry: hit,
                    verified_tree_oid: Some(*tree_oid),
                });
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
            env: merge_env_maps(&defaults.env, &disc.env),
            link_deps: merged_links.clone(),
            build: disc.build.clone().filter(|s| !s.is_empty()),
            hermetic: disc.hermetic.unwrap_or(defaults.hermetic),
            serial: disc.serial.unwrap_or(false),
            retries: disc.retries.unwrap_or(defaults.retries),
            timeout_secs: disc.timeout_secs.unwrap_or(defaults.timeout_secs),
            writable: disc.writable.unwrap_or(defaults.writable),
            trace_reads: disc.trace_reads.unwrap_or(defaults.trace_reads),
            stage: disc.stage.clone().unwrap_or_else(|| "all".into()),
            sandbox: disc.sandbox.unwrap_or(defaults.sandbox),
            sandbox_net: disc.sandbox_net.unwrap_or(defaults.sandbox_net),
            sandbox_ro: merge_string_lists(&defaults.sandbox_ro, &disc.sandbox_ro),
            sandbox_rw: merge_string_lists(&defaults.sandbox_rw, &disc.sandbox_rw),
        }
    };

    let disc_env = merge_env_maps(&defaults.env, &disc.env);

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
        Some(other) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "unknown discover preset `{other}` (expected ctest, pytest or vitest; use cmd for other tools)"
                ),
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

    let tr = run_in_temp_workspace(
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
        &SandboxPolicy::default(),
        can_cache_discover && !use_stable_ws,
        disc.timeout_secs.unwrap_or(defaults.timeout_secs),
        threads,
    )?;
    let (code, stdout, stderr, ws_root, captured_trace) =
        (tr.exit_code, tr.stdout, tr.stderr, tr.ws_root, tr.trace);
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
                    if Path::new(exe).is_absolute() {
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
                if s.sandbox.is_none() {
                    s.sandbox = disc.sandbox;
                }
                if s.sandbox_net.is_none() {
                    s.sandbox_net = disc.sandbox_net;
                }
                s.sandbox_ro = merge_string_lists(&disc.sandbox_ro, &s.sandbox_ro);
                s.sandbox_rw = merge_string_lists(&disc.sandbox_rw, &s.sandbox_rw);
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

    ensure_unique_target_names(&out)?;

    // Persist Constructive Trace / static-inputs discovery cache entry so future runs skip
    // expensive runner discovery (e.g. `vitest list`, `cargo test --no-run`, `ctest`) in < 2 ms!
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
            } else if !disc.inputs.is_empty() || build_digest_opt.is_some() {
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
                        if !external_digests.contains_key(fp) {
                            let Ok(Some(h)) = hash_external(Path::new(fp)) else {
                                // An incomplete dependency set must never authorize a cache hit.
                                return Ok(out);
                            };
                            external_digests.insert(fp.clone(), h);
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
                    index_updates.lock().unwrap().discovers.push(IndexedDiscoverEntry {
                        entry,
                        verified_tree_oid: Some(*tree_oid),
                    });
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
    /// Optional CLI override for target/build execution sandbox mode.
    pub sandbox: Option<SandboxMode>,
    /// Optional CLI override for strict sandbox network policy.
    pub sandbox_net: Option<SandboxNet>,
    /// When true, runs each passing traced target twice on the same tree and rejects caching
    /// if the Constructive Trace drifts outside declared `inputs` (catches random file sampling).
    pub verify_determinism: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceDrift {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run1_only_reads: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run2_only_reads: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run1_only_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run2_only_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run1_only_missing: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run2_only_missing: Vec<String>,
}

fn path_covered_by_static_inputs(path: &str, static_inputs: &[String]) -> bool {
    let norm = path.trim().trim_matches('/');
    for raw in static_inputs {
        let p = raw.trim().trim_matches('/');
        if p.is_empty() || p == "." {
            return true;
        }
        if norm == p || norm.starts_with(&format!("{p}/")) {
            return true;
        }
    }
    false
}

fn sym_diff_uncovered(a: &[String], b: &[String], static_inputs: &[String]) -> (Vec<String>, Vec<String>) {
    let sa: BTreeSet<&str> = a
        .iter()
        .map(String::as_str)
        .filter(|p| !path_covered_by_static_inputs(p, static_inputs))
        .collect();
    let sb: BTreeSet<&str> = b
        .iter()
        .map(String::as_str)
        .filter(|p| !path_covered_by_static_inputs(p, static_inputs))
        .collect();
    let only_a: Vec<String> = sa.difference(&sb).map(|s| (*s).to_string()).collect();
    let only_b: Vec<String> = sb.difference(&sa).map(|s| (*s).to_string()).collect();
    (only_a, only_b)
}

/// Compares two FUSE traces captured on the exact same tree, ignoring paths already covered by
/// declared Merkle `static_inputs`. Returns `Some(TraceDrift)` when uncovered read/dir/missing sets differ.
fn compute_uncovered_trace_drift(
    static_inputs: &[String],
    t1: &ReadTrace,
    t2: &ReadTrace,
) -> Option<TraceDrift> {
    let (r1, r2) = sym_diff_uncovered(&t1.read_files, &t2.read_files, static_inputs);
    let (d1, d2) = sym_diff_uncovered(&t1.listed_dirs, &t2.listed_dirs, static_inputs);
    let (m1, m2) = sym_diff_uncovered(&t1.missing_paths, &t2.missing_paths, static_inputs);
    if r1.is_empty() && r2.is_empty() && d1.is_empty() && d2.is_empty() && m1.is_empty() && m2.is_empty() {
        None
    } else {
        Some(TraceDrift {
            run1_only_reads: r1,
            run2_only_reads: r2,
            run1_only_dirs: d1,
            run2_only_dirs: d2,
            run1_only_missing: m1,
            run2_only_missing: m2,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TargetRunResult {
    pub name: String,
    /// `"cached_pass"` | `"pass"` | `"flaky_pass"` | `"fail"` | `"build_failed"` | `"nondeterministic"`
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_drift: Option<TraceDrift>,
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
            .resolve_named_or_oid(&store, spec)?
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

    // 0. Load aggregated Constructive Trace index ONCE (1 file read, 0 per-target `read_dir`)
    //    and precompute O(changed) inverted-index delta affected sets against recent base trees.
    let tap_index = TapIndex::load(&repo_dir);
    let inverted_index = InvertedPathIndex::from_index(&tap_index);
    let diff_cache = DiffAffectedCache::build(&store, &tree_oid, &tap_index, &inverted_index);
    let index_updates: Mutex<TapIndexUpdates> = Mutex::new(TapIndexUpdates::default());

    // 1. Pre-filter by `--stage` (and exact `--filter` for static targets / preset discovers)
    //    so excluded stages/targets skip unneeded [[build]] and [[discover]] work!
    let want_stage = opts.stage.as_deref().filter(|s| !s.is_empty() && *s != "all");
    let stage_matches = |st: Option<&str>| -> bool {
        let Some(want) = want_stage else { return true };
        let s = st.unwrap_or("all");
        s == "all" || s == want
    };
    let exact_filter_target: Option<String> = opts.filter.as_deref().and_then(|f| {
        let inner = f.strip_prefix('^')?.strip_suffix('$')?;
        // Unescape simple `regex::escape` literals when there are no regex metacharacters.
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                // Character classes and encoded characters (e.g. \w and \x73) are not escaped literals.
                let escaped = chars.next()?;
                if escaped.is_ascii_alphanumeric() {
                    return None;
                }
                out.push(escaped);
            } else if matches!(
                c,
                '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$'
            ) {
                return None;
            } else {
                out.push(c);
            }
        }
        Some(out)
    });
    let discover_could_match_filter = |d: &TapDiscoverSpec| -> bool {
        if let (Some(ref exact), Some(preset)) = (&exact_filter_target, d.preset.as_deref()) {
            if matches!(preset, "ctest" | "pytest" | "vitest") {
                return exact.starts_with(&format!("{}:", d.name));
            }
        }
        true
    };
    let base_git_dir = meta.config().base_git_dir.map(PathBuf::from);
    let default_links = resolve_link_deps(base_git_dir.as_deref(), &cfg.defaults.link_deps);

    // 1a. Optional global toolchain/environment fingerprint command (computed once, feeds build, discover & target gates).
    let global_fp = if !opts.list_only && !cfg.defaults.fingerprint_cmd.is_empty() {
        let tr = run_in_temp_workspace(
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
            &SandboxPolicy::default(),
            false,
            60,
            opts.threads,
        )?;
        if tr.exit_code == 0 {
            tr.stdout.trim().to_string()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let mut build_map: HashMap<String, TapBuildSpec> = HashMap::new();
    for b in &cfg.build {
        build_map.insert(b.name.clone(), b.clone());
    }

    let mut needed_builds: Vec<String> = Vec::new();
    let mut seen_builds = BTreeSet::new();
    for d in &cfg.discover {
        if !stage_matches(d.stage.as_deref()) || !discover_could_match_filter(d) {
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
        if let Some(ref re) = filter_re {
            if !re.is_match(&t.name) {
                continue;
            }
        }
        if let Some(ref b) = t.build {
            if !b.is_empty() && seen_builds.insert(b.clone()) {
                needed_builds.push(b.clone());
            }
        }
    }

    let mut build_outcomes: HashMap<String, Result<u64, String>> = HashMap::new();
    let mut build_digests: HashMap<String, String> = HashMap::new();
    let mut build_reports: Vec<Value> = Vec::new();
    let mut build_ws_roots: Vec<String> = Vec::new();
    let stable_ws_for = |scope_name: &str| -> String {
        let key = format!("{}\0{scope_name}", build_dir.to_string_lossy());
        format!(
            "tap-build-{}",
            Oid::hash_git_object(ObjKind::Blob, key.as_bytes()).short(10)
        )
    };
    if !opts.list_only {
        let build_str = build_dir.to_string_lossy().into_owned();
        let repo_str = repo_dir.to_string_lossy().into_owned();
        let bvars = [
            ("GIV_TAP_BUILD_DIR", build_str.as_str()),
            ("GIV_REPO", repo_str.as_str()),
        ];
        for bname in &needed_builds {
            let Some(bspec) = build_map.get(bname) else {
                build_outcomes.insert(bname.clone(), Err(format!("unknown build step `{bname}`")));
                continue;
            };
            let b_ws_name = stable_ws_for(bname);
            let b_links = resolve_link_deps(
                base_git_dir.as_deref(),
                &merge_string_lists(&cfg.defaults.link_deps, &bspec.link_deps),
            );
            let b_hermetic = bspec.hermetic.unwrap_or(cfg.defaults.hermetic);
            let b_trace_reads = bspec.trace_reads.unwrap_or(cfg.defaults.trace_reads);
            let b_sb_mode = opts.sandbox.unwrap_or(bspec.sandbox.unwrap_or(cfg.defaults.sandbox));
            let b_sb_net = opts
                .sandbox_net
                .unwrap_or(bspec.sandbox_net.unwrap_or(cfg.defaults.sandbox_net));
            let b_extra_fp = compute_build_extra_fingerprint(
                bspec,
                &cfg.defaults,
                &b_links,
                &global_fp,
                &build_dir,
                b_sb_mode,
                b_sb_net,
            );
            let mut b_pass_env = cfg.defaults.watch_env.clone();
            b_pass_env.extend(bspec.watch_env.iter().cloned());
            b_pass_env.sort();
            b_pass_env.dedup();
            let b_extra_ro: Vec<PathBuf> = merge_string_lists(&cfg.defaults.sandbox_ro, &bspec.sandbox_ro)
                .iter()
                .map(|p| expand_vars(p, &bvars))
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .collect();
            let mut b_extra_rw: Vec<PathBuf> = merge_string_lists(&cfg.defaults.sandbox_rw, &bspec.sandbox_rw)
                .iter()
                .map(|p| expand_vars(p, &bvars))
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .collect();
            b_extra_rw.push(build_dir.clone());
            let b_env = merge_env_maps(&cfg.defaults.env, &bspec.env);
            let b_sandbox = SandboxPolicy {
                mode: b_sb_mode,
                net: b_sb_net,
                pass_env: b_pass_env,
                extra_ro: b_extra_ro,
                extra_rw: b_extra_rw,
            };

            // [[build]] Change Gating: skip build when active build-dir stamp + inputs/trace + outputs match!
            if b_hermetic && !opts.no_cache {
                if let Some(stamp) = tap_index::read_build_stamp(&build_dir, bname) {
                    if let Ok(Some(hit)) = tap_index.lookup_build_gate(
                        &store,
                        &tree_oid,
                        bname,
                        &b_extra_fp,
                        &stamp,
                        Some(&diff_cache),
                        hash_output_path,
                    ) {
                        if let Some(sock) = daemon.socket() {
                            if let Ok(st) = rpc_call(sock, &json!({ "op": "stat" })) {
                                if let Some(mnt) = st["mount"].as_str() {
                                    let r = PathBuf::from(mnt)
                                        .join(&b_ws_name)
                                        .to_string_lossy()
                                        .into_owned();
                                    if !build_ws_roots.contains(&r) {
                                        build_ws_roots.push(r);
                                    }
                                }
                            }
                        }
                        build_outcomes.insert(bname.clone(), Ok(0));
                        build_digests.insert(bname.clone(), hit.build_digest.to_hex());
                        build_reports.push(json!({
                            "name": bname,
                            "status": "cached",
                            "cached": true,
                            "duration_ms": 0,
                            "build_digest": hit.build_digest,
                        }));
                        // Refresh `verified_tree_oid` on the gated build entry so future diffs stay O(1) commits.
                        if hit.verified_tree_oid != tree_oid {
                            let mut refreshed = hit;
                            refreshed.verified_tree_oid = tree_oid;
                            refreshed.recorded_at = meta::now_unix();
                            refreshed.recorded_at_ms = meta::now_unix_ms();
                            index_updates.lock().unwrap().builds.push(refreshed);
                        }
                        continue;
                    }
                }
            }

            // Invalidate any stale build stamp BEFORE running the build command!
            tap_index::remove_build_stamp(&build_dir, bname);

            let capture_build_trace =
                b_hermetic && b_trace_reads && !opts.no_trace && bspec.inputs.is_empty() && daemon.socket().is_some();
            let b0 = Instant::now();
            let tr = run_in_temp_workspace(
                &repo_dir,
                snapshot_id.as_deref(),
                &commit_oid,
                daemon.socket(),
                daemon.socket().map(|_| b_ws_name.as_str()),
                opts.mode,
                &build_dir,
                &bspec.cmd,
                bspec.cwd.as_deref(),
                &b_env,
                &b_links,
                &b_sandbox,
                capture_build_trace,
                bspec.timeout_secs.unwrap_or(cfg.defaults.timeout_secs),
                opts.threads,
            )?;
            let b_root_str = tr.ws_root.to_string_lossy().into_owned();
            if !build_ws_roots.contains(&b_root_str) {
                build_ws_roots.push(b_root_str);
            }
            let bms = b0.elapsed().as_millis() as u64;
            if tr.exit_code == 0 {
                build_outcomes.insert(bname.clone(), Ok(bms));
                let mut recorded_digest: Option<Oid> = None;

                if b_hermetic {
                    // Determine sound dependency set for this build:
                    // - Explicit `bspec.inputs`: exact Merkle subtree hash (always sound).
                    // - Zero-config FUSE trace: sound on freshly-created `stable_build_ws` (`ws_was_new`),
                    //   or via monotonic union with prior build trace when reused incrementally!
                    let dep_tuple: Option<(Vec<String>, Vec<String>, Vec<String>, Vec<String>)> =
                        if !bspec.inputs.is_empty() {
                            Some((bspec.inputs.clone(), Vec::new(), Vec::new(), Vec::new()))
                        } else if let Some(ref btr) = tr.trace {
                            if btr.truncated {
                                None
                            } else if tr.ws_was_new {
                                Some((
                                    Vec::new(),
                                    btr.read_files.clone(),
                                    btr.listed_dirs.clone(),
                                    btr.missing_paths.clone(),
                                ))
                            } else if let Some(prev) = tap_index.latest_build_entry(bname, &b_extra_fp) {
                                let (rf, t1) = tap_index::union_sorted_paths(
                                    &prev.read_files,
                                    &btr.read_files,
                                    MAX_UNION_TRACE_PATHS,
                                );
                                let (ld, t2) = tap_index::union_sorted_paths(
                                    &prev.listed_dirs,
                                    &btr.listed_dirs,
                                    MAX_UNION_TRACE_PATHS,
                                );
                                let (mp, t3) = tap_index::union_sorted_paths(
                                    &prev.missing_paths,
                                    &btr.missing_paths,
                                    MAX_UNION_TRACE_PATHS,
                                );
                                if !t1 && !t2 && !t3 {
                                    Some((Vec::new(), rf, ld, mp))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                    if let Some((static_inputs, read_files, listed_dirs, missing_paths)) = dep_tuple {
                        let key_target = format!("build:{bname}");
                        if let Ok(bd) = meta::compute_trace_digest(
                            &store,
                            &tree_oid,
                            &key_target,
                            Some(&b_extra_fp),
                            &static_inputs,
                            &read_files,
                            &listed_dirs,
                            &missing_paths,
                        ) {
                            let mut output_digests = BTreeMap::new();
                            let mut outputs_present = true;
                            for raw_out in &bspec.outputs {
                                let exp = expand_vars(raw_out, &bvars);
                                match hash_output_path(Path::new(&exp)) {
                                    Ok(Some(h)) => {
                                        output_digests.insert(exp, h);
                                    }
                                    _ => {
                                        outputs_present = false;
                                        break;
                                    }
                                }
                            }
                            if outputs_present {
                                let ts = meta::now_unix();
                                let ts_ms = meta::now_unix_ms();
                                let stamp = BuildDirStamp {
                                    name: bname.clone(),
                                    build_digest: bd,
                                    extra_fingerprint: b_extra_fp.clone(),
                                    tree_oid,
                                    output_digests: output_digests.clone(),
                                    recorded_at_ms: ts_ms,
                                };
                                let _ = tap_index::write_build_stamp(&build_dir, &stamp);
                                index_updates.lock().unwrap().builds.push(IndexedBuildEntry {
                                    name: bname.clone(),
                                    build_digest: bd,
                                    extra_fingerprint: b_extra_fp,
                                    static_inputs,
                                    read_files,
                                    listed_dirs,
                                    missing_paths,
                                    verified_tree_oid: tree_oid,
                                    output_digests,
                                    duration_ms: bms,
                                    recorded_at: ts,
                                    recorded_at_ms: ts_ms,
                                });
                                build_digests.insert(bname.clone(), bd.to_hex());
                                recorded_digest = Some(bd);
                            }
                        }
                    }
                }

                build_reports.push(json!({
                    "name": bname,
                    "status": "pass",
                    "cached": false,
                    "duration_ms": bms,
                    "build_digest": recorded_digest,
                }));
            } else {
                let msg = format!("build `{bname}` failed (exit {}): {}", tr.exit_code, tr.stderr.trim());
                build_outcomes.insert(bname.clone(), Err(msg.clone()));
                build_reports.push(json!({
                    "name": bname,
                    "status": "fail",
                    "cached": false,
                    "exit_code": tr.exit_code,
                    "duration_ms": bms,
                    "stderr_tail": tr.stderr,
                }));
            }
        }
    }

    // 2. Collect static + dynamically discovered targets.
    let mut all_targets: Vec<ResolvedTarget> = cfg
        .target
        .iter()
        .filter(|t| stage_matches(t.stage.as_deref()))
        .map(|t| resolve_static_target(t, &cfg.defaults))
        .collect();

    let mut blocked_discoveries = Vec::new();
    for disc in &cfg.discover {
        if !stage_matches(disc.stage.as_deref()) || !discover_could_match_filter(disc) {
            continue;
        }
        if let Some(ref b) = disc.build {
            if matches!(build_outcomes.get(b), Some(Err(_))) {
                // A blocked discovery cannot tell us its target names or shard assignments.
                // Report its prerequisite failure separately from the targets we can filter.
                blocked_discoveries.push(resolve_static_target(
                    &TapTargetSpec {
                        name: format!("{}:<discover>", disc.name),
                        build: Some(b.clone()),
                        ..Default::default()
                    },
                    &cfg.defaults,
                ));
                continue;
            }
        }
        let disc_stable_ws = stable_ws_for(disc.build.as_deref().unwrap_or(&disc.name));
        let discovered = discover_targets_for_spec(
            disc,
            &cfg.defaults,
            &meta,
            &store,
            &tap_index,
            &index_updates,
            &build_digests,
            base_git_dir.as_deref(),
            &repo_dir,
            snapshot_id.as_deref(),
            &commit_oid,
            &tree_oid,
            daemon.socket(),
            &disc_stable_ws,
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
    ensure_unique_target_names(all_targets.iter().chain(&blocked_discoveries))?;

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

    all_targets.extend(blocked_discoveries);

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
                trace_drift: None,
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
    let tap_index_ref = &tap_index;
    let diff_cache_ref = &diff_cache;
    let index_updates_ref = &index_updates;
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
                    tap_index_ref,
                    diff_cache_ref,
                    index_updates_ref,
                    &commit_oid,
                    &tree_oid,
                    snapshot_id_ref,
                    daemon_sock,
                    opts.mode,
                    opts.no_cache,
                    opts.no_trace,
                    opts.sandbox,
                    opts.sandbox_net,
                    opts.verify_determinism,
                    opts.threads,
                    &s_lock,
                );
                res_acc.lock().unwrap().push((idx, tr));
            });
        }
    });

    // Atomically merge all newly captured target/build/discover templates into `<repo>/meta/tap-index.json`.
    let pending_updates = index_updates.into_inner().unwrap();
    if !pending_updates.is_empty() {
        if let Err(e) = TapIndex::merge_and_save(&repo_dir, pending_updates) {
            log::warn!("giv tap: failed to persist meta/tap-index.json: {e}");
        }
    }

    let mut ordered = Arc::try_unwrap(results).ok().unwrap().into_inner().unwrap();
    ordered.sort_by_key(|(i, _)| *i);
    let targets: Vec<TargetRunResult> = ordered.into_iter().map(|(_, r)| r).collect();

    let total = targets.len();
    let cached = targets.iter().filter(|r| r.cached).count();
    let flaky = targets.iter().filter(|r| r.flaky).count();
    let failed = targets
        .iter()
        .filter(|r| r.status == "fail" || r.status == "build_failed" || r.status == "nondeterministic")
        .count();
    let passed = total - failed;

    Ok(TapRunReport {
        ok: failed == 0 && build_outcomes.values().all(Result::is_ok),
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
    tap_index: &TapIndex,
    diff_cache: &DiffAffectedCache,
    index_updates: &Mutex<TapIndexUpdates>,
    commit_oid: &Oid,
    tree_oid: &Oid,
    snapshot_id: Option<&str>,
    daemon_sock: Option<&Path>,
    mode: ExecMode,
    no_cache: bool,
    no_trace: bool,
    sandbox_override: Option<SandboxMode>,
    sandbox_net_override: Option<SandboxNet>,
    verify_determinism: bool,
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
                trace_drift: None,
                stderr_tail: Some(msg.clone()),
                stdout_tail: None,
            };
        }
    }

    let sb_mode = sandbox_override.unwrap_or(target.sandbox);
    let sb_net = sandbox_net_override.unwrap_or(target.sandbox_net);
    let resolved_links = resolve_link_deps(base_git_dir, &target.link_deps);
    let extra_fp = match compute_extra_fingerprint(
        target,
        &resolved_links,
        global_fp,
        build_dir,
        repo_dir,
        sb_mode,
        sb_net,
    ) {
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
                trace_drift: None,
                stderr_tail: Some(format!("fingerprint error: {e}")),
                stdout_tail: None,
            };
        }
    };

    let use_trace = target.hermetic && target.trace_reads && !no_trace && daemon_sock.is_some();

    // Fast Constructive Trace cache probe BEFORE acquiring serial lock or creating a workspace!
    // 1. O(1) Inverted-Index delta hit / in-memory TapIndex lookup (0 per-target `read_dir` syscalls)
    // 2. Fallback to legacy per-target `meta/tap-traces/` directory (backfilling into TapIndex on hit)
    if target.hermetic && !no_cache && !verify_determinism {
        if use_trace {
            if let Ok(Some((hit_obs, tmpl, hit_mode))) =
                tap_index.lookup_target(store, tree_oid, &target.name, &extra_fp, Some(diff_cache))
            {
                let needs_vt_refresh = tap_index
                    .targets
                    .get(&target.name)
                    .and_then(|v| v.iter().find(|e| e.trace_digest == tmpl.trace_digest))
                    .is_some_and(|e| e.verified_tree_oid != Some(*tree_oid));
                if needs_vt_refresh {
                    index_updates.lock().unwrap().targets.push(IndexedTargetTemplate {
                        target: target.name.clone(),
                        extra_fingerprint: Some(extra_fp.clone()),
                        static_inputs: tmpl.static_inputs.clone(),
                        read_files: tmpl.read_files.clone(),
                        listed_dirs: tmpl.listed_dirs.clone(),
                        missing_paths: tmpl.missing_paths.clone(),
                        trace_digest: tmpl.trace_digest,
                        verified_tree_oid: Some(*tree_oid),
                        last_status: "pass".into(),
                        last_pass: Some(hit_obs),
                        last_duration_ms: 0,
                        build_name: target.build.clone(),
                        recorded_at: meta::now_unix(),
                        recorded_at_ms: meta::now_unix_ms(),
                    });
                }
                return TargetRunResult {
                    name: target.name.clone(),
                    status: "cached_pass".into(),
                    cached: true,
                    flaky: false,
                    attempts: 0,
                    exit_code: 0,
                    duration_ms: 0,
                    mode: hit_mode.into(),
                    input_digest: Some(tmpl.trace_digest),
                    trace_counts: Some(json!({
                        "read_files": tmpl.read_files.len(),
                        "listed_dirs": tmpl.listed_dirs.len(),
                        "missing_paths": tmpl.missing_paths.len(),
                    })),
                    trace_drift: None,
                    stderr_tail: None,
                    stdout_tail: None,
                };
            }
            if let Ok(Some((hit_obs, tmpl))) =
                meta.lookup_constructive_cache(store, tree_oid, &target.name, Some(&extra_fp), false)
            {
                index_updates.lock().unwrap().targets.push(IndexedTargetTemplate {
                    target: target.name.clone(),
                    extra_fingerprint: Some(extra_fp.clone()),
                    static_inputs: tmpl.static_inputs.clone(),
                    read_files: tmpl.read_files.clone(),
                    listed_dirs: tmpl.listed_dirs.clone(),
                    missing_paths: tmpl.missing_paths.clone(),
                    trace_digest: tmpl.trace_digest,
                    verified_tree_oid: Some(*tree_oid),
                    last_status: "pass".into(),
                    last_pass: Some(hit_obs.clone()),
                    last_duration_ms: hit_obs.duration_ms,
                    build_name: target.build.clone(),
                    recorded_at: tmpl.recorded_at,
                    recorded_at_ms: meta::now_unix_ms(),
                });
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
                    trace_drift: None,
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
                    trace_drift: None,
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

    let mut sandbox_ro: Vec<PathBuf> = target
        .sandbox_ro
        .iter()
        .map(|p| expand_vars(p, &static_vars))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    // Explicitly fingerprinted external files and build_dir artifacts are declared read-only inputs.
    for fp in &target.extra_fingerprints {
        let exp = expand_vars(fp, &static_vars);
        if !exp.is_empty() {
            sandbox_ro.push(PathBuf::from(exp));
        }
    }
    if build_dir.exists() {
        sandbox_ro.push(build_dir.to_path_buf());
    }
    let sandbox_rw: Vec<PathBuf> = target
        .sandbox_rw
        .iter()
        .map(|p| expand_vars(p, &static_vars))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    let sandbox_policy = SandboxPolicy {
        mode: sb_mode,
        net: sb_net,
        pass_env: target.watch_env.clone(),
        extra_ro: sandbox_ro,
        extra_rw: sandbox_rw,
    };

    let defer_record_for_det = verify_determinism && target.hermetic && use_trace;
    let max_attempts = target.retries + 1;
    let mut total_ms = 0u64;
    let mut last_res: Option<exec::ExecResult> = None;
    let mut last_err: Option<String> = None;

    let build_exec_opts = |record: bool| -> ExecOptions {
        let cmd_expanded: Vec<String> = target
            .cmd
            .iter()
            .map(|a| expand_vars(a, &static_vars))
            .collect();
        let cwd_expanded = target.cwd.as_deref().map(|c| expand_vars(c, &static_vars));
        ExecOptions {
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
            cache_target: record.then(|| target.name.clone()),
            input_paths: target.inputs.clone(),
            skip_if_cached: false,
            record_obs: record,
            json_output: false,
            capture_output: true,
            threads,
            sandbox: sandbox_policy.clone(),
            command: cmd_expanded,
        }
    };

    for attempt in 1..=max_attempts {
        let exec_opts = build_exec_opts(target.hermetic && !defer_record_for_det);
        match exec::run_exec_result(exec_opts) {
            Ok(res) => {
                total_ms += res.duration_ms;
                let ok = res.exit_code == 0;
                last_res = Some(res);
                if ok {
                    let flaky = attempt > 1;
                    let r = last_res.unwrap();
                    if defer_record_for_det {
                        // Second independent run on the exact same tree to detect random file sampling / trace drift!
                        let r2 = match exec::run_exec_result(build_exec_opts(false)) {
                            Ok(res2) => res2,
                            Err(e) => {
                                return TargetRunResult {
                                    name: target.name.clone(),
                                    status: "nondeterministic".into(),
                                    cached: false,
                                    flaky: true,
                                    attempts: attempt + 1,
                                    exit_code: 1,
                                    duration_ms: total_ms,
                                    mode: r.mode,
                                    input_digest: None,
                                    trace_counts: trace_counts_json(r.trace.as_ref()),
                                    trace_drift: None,
                                    stderr_tail: Some(format!(
                                        "verify-determinism: run #2 execution error after run #1 passed: {e}"
                                    )),
                                    stdout_tail: None,
                                };
                            }
                        };
                        total_ms += r2.duration_ms;
                        if r2.exit_code != 0 {
                            return TargetRunResult {
                                name: target.name.clone(),
                                status: "nondeterministic".into(),
                                cached: false,
                                flaky: true,
                                attempts: attempt + 1,
                                exit_code: r2.exit_code,
                                duration_ms: total_ms,
                                mode: r2.mode,
                                input_digest: None,
                                trace_counts: trace_counts_json(r.trace.as_ref()),
                                trace_drift: None,
                                stderr_tail: Some(format!(
                                    "verify-determinism: run #1 passed but run #2 failed (exit {}): {}",
                                    r2.exit_code,
                                    r2.stderr_tail.as_deref().unwrap_or("").trim()
                                )),
                                stdout_tail: r2.stdout_tail,
                            };
                        }
                        if let (Some(tr1), Some(tr2)) = (&r.trace, &r2.trace) {
                            if !tr1.truncated && !tr2.truncated {
                                if let Some(drift) = compute_uncovered_trace_drift(&r.input_paths, tr1, tr2) {
                                    let msg = format!(
                                        "verify-determinism: Constructive Trace drifted across two identical runs on the same tree (run1_only_reads={:?}, run2_only_reads={:?}, run1_only_dirs={:?}, run2_only_dirs={:?}, run1_only_missing={:?}, run2_only_missing={:?}). Fix the RNG seed, declare the sampled subtree in `inputs = [...]`, or set `hermetic = false`.",
                                        drift.run1_only_reads,
                                        drift.run2_only_reads,
                                        drift.run1_only_dirs,
                                        drift.run2_only_dirs,
                                        drift.run1_only_missing,
                                        drift.run2_only_missing,
                                    );
                                    return TargetRunResult {
                                        name: target.name.clone(),
                                        status: "nondeterministic".into(),
                                        cached: false,
                                        flaky: false,
                                        attempts: attempt + 1,
                                        exit_code: 1,
                                        duration_ms: total_ms,
                                        mode: r.mode,
                                        input_digest: None,
                                        trace_counts: trace_counts_json(r.trace.as_ref()),
                                        trace_drift: Some(drift),
                                        stderr_tail: Some(msg),
                                        stdout_tail: None,
                                    };
                                }
                                // Verified deterministic! Persist Constructive Trace template + observation now.
                                if let Ok(td) = meta::compute_trace_digest(
                                    store,
                                    tree_oid,
                                    &target.name,
                                    Some(&extra_fp),
                                    &r.input_paths,
                                    &tr1.read_files,
                                    &tr1.listed_dirs,
                                    &tr1.missing_paths,
                                ) {
                                    let ts = meta::now_unix();
                                    let ts_ms = meta::now_unix_ms();
                                    let tmpl = meta::TraceTemplate {
                                        target: target.name.clone(),
                                        extra_fingerprint: Some(extra_fp.clone()),
                                        static_inputs: r.input_paths.clone(),
                                        read_files: tr1.read_files.clone(),
                                        listed_dirs: tr1.listed_dirs.clone(),
                                        missing_paths: tr1.missing_paths.clone(),
                                        trace_digest: td,
                                        recorded_at: ts,
                                    };
                                    let _ = meta.record_trace_template(&tmpl);
                                    let obs = meta::Observation {
                                        id: meta::make_obs_id(tree_oid, &target.name),
                                        tree_oid: *tree_oid,
                                        input_digest: Some(td),
                                        input_paths: r.input_paths.clone(),
                                        snapshot_id: snapshot_id.map(str::to_string),
                                        change_id: None,
                                        target: target.name.clone(),
                                        status: "pass".into(),
                                        duration_ms: r.duration_ms,
                                        recorded_at: ts,
                                        recorded_at_ms: ts_ms,
                                        meta: json!({
                                            "exit_code": 0,
                                            "mode": r.mode,
                                            "verified_determinism": true,
                                        }),
                                    };
                                    let saved_obs = meta.record_observation(obs).ok();
                                    index_updates.lock().unwrap().targets.push(IndexedTargetTemplate {
                                        target: target.name.clone(),
                                        extra_fingerprint: Some(extra_fp.clone()),
                                        static_inputs: r.input_paths.clone(),
                                        read_files: tr1.read_files.clone(),
                                        listed_dirs: tr1.listed_dirs.clone(),
                                        missing_paths: tr1.missing_paths.clone(),
                                        trace_digest: td,
                                        verified_tree_oid: Some(*tree_oid),
                                        last_status: "pass".into(),
                                        last_pass: saved_obs,
                                        last_duration_ms: r.duration_ms,
                                        build_name: target.build.clone(),
                                        recorded_at: ts,
                                        recorded_at_ms: ts_ms,
                                    });
                                    return TargetRunResult {
                                        name: target.name.clone(),
                                        status: if flaky { "flaky_pass".into() } else { "pass".into() },
                                        cached: false,
                                        flaky,
                                        attempts: attempt + 1,
                                        exit_code: 0,
                                        duration_ms: total_ms,
                                        mode: r.mode,
                                        input_digest: Some(td),
                                        trace_counts: trace_counts_json(r.trace.as_ref()),
                                        trace_drift: None,
                                        stderr_tail: None,
                                        stdout_tail: None,
                                    };
                                }
                            }
                        }
                    } else if let (Some(ref tr), Some(td)) = (&r.trace, r.input_digest) {
                        if !tr.truncated && target.hermetic {
                            index_updates.lock().unwrap().targets.push(IndexedTargetTemplate {
                                target: target.name.clone(),
                                extra_fingerprint: Some(extra_fp.clone()),
                                static_inputs: r.input_paths.clone(),
                                read_files: tr.read_files.clone(),
                                listed_dirs: tr.listed_dirs.clone(),
                                missing_paths: tr.missing_paths.clone(),
                                trace_digest: td,
                                verified_tree_oid: Some(*tree_oid),
                                last_status: "pass".into(),
                                last_pass: r.observation.clone(),
                                last_duration_ms: total_ms,
                                build_name: target.build.clone(),
                                recorded_at: meta::now_unix(),
                                recorded_at_ms: meta::now_unix_ms(),
                            });
                        }
                    }
                    return TargetRunResult {
                        name: target.name.clone(),
                        status: if flaky { "flaky_pass".into() } else { "pass".into() },
                        cached: false,
                        flaky,
                        attempts: if defer_record_for_det { attempt + 1 } else { attempt },
                        exit_code: 0,
                        duration_ms: total_ms,
                        mode: r.mode,
                        input_digest: r.input_digest,
                        trace_counts: trace_counts_json(r.trace.as_ref()),
                        trace_drift: None,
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
        // Record failing trace into TapIndex (with `last_pass: None`) so Trace dependency pruning
        // has BOTH `T_good` and `T_bad` when locating the culprit commit!
        if let (Some(ref tr), Some(td)) = (&r.trace, r.input_digest) {
            if !tr.truncated && target.hermetic && !defer_record_for_det {
                index_updates.lock().unwrap().targets.push(IndexedTargetTemplate {
                    target: target.name.clone(),
                    extra_fingerprint: Some(extra_fp.clone()),
                    static_inputs: r.input_paths.clone(),
                    read_files: tr.read_files.clone(),
                    listed_dirs: tr.listed_dirs.clone(),
                    missing_paths: tr.missing_paths.clone(),
                    trace_digest: td,
                    verified_tree_oid: Some(*tree_oid),
                    last_status: "fail".into(),
                    last_pass: None,
                    last_duration_ms: total_ms,
                    build_name: target.build.clone(),
                    recorded_at: meta::now_unix(),
                    recorded_at_ms: meta::now_unix_ms(),
                });
            }
        }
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
            trace_drift: None,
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
            trace_drift: None,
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
// Phase 2: Trace Dependency Pruning (`giv tap suspects`, `giv tap affected`),
//          Automatic Culprit Bisect (`giv tap bisect`) & Postsubmit Batch Watch (`giv tap watch`)
// ============================================================================

fn is_build_hermetic(cfg: &TapConfig, bname: &str) -> bool {
    cfg.build
        .iter()
        .find(|b| b.name == bname)
        .and_then(|b| b.hermetic)
        .unwrap_or(cfg.defaults.hermetic)
}

fn is_target_hermetic(
    cfg: &TapConfig,
    tname: &str,
    target_builds: &HashMap<String, Option<String>>,
) -> bool {
    let t_herm = if let Some(t) = cfg.target.iter().find(|t| t.name == tname) {
        t.hermetic.unwrap_or(cfg.defaults.hermetic)
    } else if let Some(d) = cfg
        .discover
        .iter()
        .find(|d| tname.starts_with(&format!("{}:", d.name)))
    {
        d.hermetic.unwrap_or(cfg.defaults.hermetic)
    } else {
        cfg.defaults.hermetic
    };
    if !t_herm {
        return false;
    }
    if let Some(Some(bname)) = target_builds.get(tname) {
        if !is_build_hermetic(cfg, bname) {
            return false;
        }
    }
    true
}

fn any_non_hermetic(
    cfg_opt: Option<&TapConfig>,
    target_names: &[String],
    target_builds: &HashMap<String, Option<String>>,
) -> bool {
    let Some(cfg) = cfg_opt else {
        return false;
    };
    target_names
        .iter()
        .any(|t| !is_target_hermetic(cfg, t, target_builds))
}

fn build_maps_for_config(
    cfg_opt: Option<&TapConfig>,
    tap_index: &TapIndex,
    target_names: &[String],
) -> (HashMap<String, Option<String>>, HashMap<String, Vec<String>>) {
    let mut target_builds: HashMap<String, Option<String>> = HashMap::new();
    let mut build_inputs: HashMap<String, Vec<String>> = HashMap::new();

    if let Some(cfg) = cfg_opt {
        for b in &cfg.build {
            if !b.inputs.is_empty() {
                build_inputs.insert(b.name.clone(), b.inputs.clone());
            }
        }
        for t in &cfg.target {
            if let Some(ref b) = t.build {
                if !b.is_empty() {
                    target_builds.insert(t.name.clone(), Some(b.clone()));
                }
            }
        }
    }

    for tname in target_names {
        if target_builds.contains_key(tname) {
            continue;
        }
        if let Some(bname) = tap_index
            .targets
            .get(tname)
            .and_then(|v| v.iter().find_map(|e| e.build_name.clone()))
        {
            target_builds.insert(tname.clone(), Some(bname));
            continue;
        }
        if let Some(cfg) = cfg_opt {
            for d in &cfg.discover {
                if let Some(ref b) = d.build {
                    if !b.is_empty() && tname.starts_with(&format!("{}:", d.name)) {
                        target_builds.insert(tname.clone(), Some(b.clone()));
                        break;
                    }
                }
            }
        }
    }

    (target_builds, build_inputs)
}

#[derive(Clone, Debug)]
pub struct TapSuspectsOptions {
    pub repo_dir: PathBuf,
    pub target_names: Vec<String>,
    /// Explicit sequence of commit revisions `H[0], H[1], ..., H[N]` (e.g. landing train stack heads).
    pub heads: Vec<String>,
    /// Alternative to `heads`: expand first-parent chain `good_rev..=bad_rev`.
    pub good_rev: Option<String>,
    pub bad_rev: Option<String>,
    pub config_path: Option<PathBuf>,
}

pub fn run_tap_suspects(opts: TapSuspectsOptions) -> io::Result<SuspectAnalysis> {
    let repo_dir = fs::canonicalize(&opts.repo_dir).unwrap_or_else(|_| opts.repo_dir.clone());
    let meta = MetaStore::open_readonly(&repo_dir)?;
    let base_git = meta.config().base_git_dir.map(PathBuf::from);
    let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())?;

    let resolve = |spec: &str| -> io::Result<Oid> {
        meta.resolve_named_or_oid(&store, spec)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("unknown revision `{spec}`")))
    };

    let chain: Vec<Oid> = if !opts.heads.is_empty() {
        let mut out = Vec::with_capacity(opts.heads.len());
        for h in &opts.heads {
            out.push(resolve(h)?);
        }
        out
    } else if let (Some(g), Some(b)) = (&opts.good_rev, &opts.bad_rev) {
        let good_oid = resolve(g)?;
        let bad_oid = resolve(b)?;
        first_parent_chain(&store, &good_oid, &bad_oid, 4096)?
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tap suspects requires either --heads <h0,h1,...> or --good <rev> --bad <rev>",
        ));
    };

    if chain.len() < 2 {
        return Ok(SuspectAnalysis {
            pruned: false,
            reason: "chain_too_short".into(),
            total_steps: 0,
            suspects: Vec::new(),
            skipped_steps: 0,
            matched_paths: BTreeMap::new(),
        });
    }

    let tap_index = TapIndex::load(&repo_dir);
    let tip_tree = store.commit_tree(chain.last().unwrap())?;
    let cfg_loaded = load_tap_config(&store, &tip_tree, opts.config_path.as_deref()).ok();
    let cfg_opt = cfg_loaded.as_ref().map(|(c, _)| c);
    let cfg_src = cfg_loaded.as_ref().map(|(_, s)| s.as_str());
    let (target_builds, build_inputs) = build_maps_for_config(cfg_opt, &tap_index, &opts.target_names);

    if any_non_hermetic(cfg_opt, &opts.target_names, &target_builds) {
        let total_steps = chain.len() - 1;
        return Ok(SuspectAnalysis {
            pruned: false,
            reason: "non_hermetic_target".into(),
            total_steps,
            suspects: (1..=total_steps).collect(),
            skipped_steps: 0,
            matched_paths: BTreeMap::new(),
        });
    }

    tap_index::compute_suspects(
        &store,
        &meta,
        &tap_index,
        cfg_src,
        &opts.target_names,
        &target_builds,
        &build_inputs,
        &chain,
    )
}

#[derive(Clone, Debug)]
pub struct TapAffectedOptions {
    pub repo_dir: PathBuf,
    pub from_rev: String,
    pub to_rev: Option<String>,
    pub config_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapAffectedReport {
    pub from_commit: Oid,
    pub to_commit: Oid,
    pub changed_files: usize,
    pub config_changed: bool,
    pub indexed_targets: usize,
    pub indexed_builds: usize,
    pub affected_targets: Vec<String>,
    pub unaffected_targets: Vec<String>,
    pub affected_builds: Vec<String>,
    pub unaffected_builds: Vec<String>,
    pub duration_ms: u64,
}

pub fn run_tap_affected(opts: TapAffectedOptions) -> io::Result<TapAffectedReport> {
    let started = Instant::now();
    let repo_dir = fs::canonicalize(&opts.repo_dir).unwrap_or_else(|_| opts.repo_dir.clone());
    let meta = MetaStore::open_readonly(&repo_dir)?;
    let base_git = meta.config().base_git_dir.map(PathBuf::from);
    let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())?;

    let resolve = |spec: &str| -> io::Result<Oid> {
        meta.resolve_named_or_oid(&store, spec)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("unknown revision `{spec}`")))
    };

    let from_oid = resolve(&opts.from_rev)?;
    let to_oid = resolve(opts.to_rev.as_deref().unwrap_or("main"))?;
    let from_tree = store.commit_tree(&from_oid)?;
    let to_tree = store.commit_tree(&to_oid)?;

    let (diff, changed_dirs) = merge::diff_trees_detailed(&store, Some(&from_tree), Some(&to_tree))?;
    let tap_index = TapIndex::load(&repo_dir);
    let inv = InvertedPathIndex::from_index(&tap_index);

    let cfg_loaded = load_tap_config(&store, &to_tree, opts.config_path.as_deref()).ok();
    let cfg_opt = cfg_loaded.as_ref().map(|(c, _)| c);
    let cfg_src = cfg_loaded.as_ref().map(|(_, s)| s.as_str());
    let config_changed = cfg_src
        .filter(|s| !s.starts_with('/'))
        .is_some_and(|src| diff.iter().any(|d| d.path.trim_matches('/') == src.trim_matches('/')));

    let all_indexed_targets: Vec<String> = tap_index.targets.keys().cloned().collect();
    let (target_builds, _) = build_maps_for_config(cfg_opt, &tap_index, &all_indexed_targets);

    let aff = inv.affected_for_detailed_diff(&diff, Some(&changed_dirs));
    let mut affected_targets = Vec::new();
    let mut unaffected_targets = Vec::new();
    let mut seen_targets: BTreeSet<String> = BTreeSet::new();
    for tname in tap_index.targets.keys() {
        seen_targets.insert(tname.clone());
        let non_hermetic = cfg_opt.is_some_and(|cfg| !is_target_hermetic(cfg, tname, &target_builds));
        if config_changed || non_hermetic || aff.targets.contains(tname) {
            affected_targets.push(tname.clone());
        } else {
            unaffected_targets.push(tname.clone());
        }
    }
    if let Some(cfg) = cfg_opt {
        for t in &cfg.target {
            if !seen_targets.contains(&t.name) && !is_target_hermetic(cfg, &t.name, &target_builds) {
                affected_targets.push(t.name.clone());
            }
        }
    }
    let mut affected_builds = Vec::new();
    let mut unaffected_builds = Vec::new();
    let mut seen_builds: BTreeSet<String> = BTreeSet::new();
    for bname in tap_index.builds.keys() {
        seen_builds.insert(bname.clone());
        let non_hermetic = cfg_opt.is_some_and(|cfg| !is_build_hermetic(cfg, bname));
        if config_changed || non_hermetic || aff.builds.contains(bname) {
            affected_builds.push(bname.clone());
        } else {
            unaffected_builds.push(bname.clone());
        }
    }
    if let Some(cfg) = cfg_opt {
        for b in &cfg.build {
            if !seen_builds.contains(&b.name) && !is_build_hermetic(cfg, &b.name) {
                affected_builds.push(b.name.clone());
            }
        }
    }

    Ok(TapAffectedReport {
        from_commit: from_oid,
        to_commit: to_oid,
        changed_files: diff.len(),
        config_changed,
        indexed_targets: inv.indexed_target_count(),
        indexed_builds: inv.indexed_build_count(),
        affected_targets,
        unaffected_targets,
        affected_builds,
        unaffected_builds,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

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
    pub no_prune: bool,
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
    #[serde(default)]
    pub pruned: bool,
    #[serde(default)]
    pub suspect_count: usize,
    #[serde(default)]
    pub pruned_commits: usize,
    #[serde(default)]
    pub prune_reason: String,
    pub steps: Vec<BisectStep>,
    pub duration_ms: u64,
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
        meta.resolve_named_or_oid(&store, spec)?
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

    // Trace dependency pruning: intersect commit diffs against recorded Constructive Traces
    // (`T_good ∪ T_bad ∪ [[build]] ∪ config`) so unrelated commits are skipped during bisect!
    // Soundness is strictly preserved: `next_pruned_probe` always proves `PASS(culprit - 1) && FAIL(culprit)`,
    // automatically falling back to standard binary search if an untracked dependency breaks a non-suspect.
    let (pruned, suspect_count, pruned_commits, prune_reason, active_suspects) = if opts.no_prune {
        (false, chain.len() - 1, 0, "disabled".to_string(), Vec::new())
    } else {
        let tap_index = TapIndex::load(&repo_dir);
        let bad_tree = store.commit_tree(&bad_oid)?;
        let cfg_loaded = load_tap_config(&store, &bad_tree, opts.config_path.as_deref()).ok();
        let cfg_opt = cfg_loaded.as_ref().map(|(c, _)| c);
        let cfg_src = cfg_loaded.as_ref().map(|(_, s)| s.as_str());
        let target_list = vec![opts.target_name.clone()];
        let (target_builds, build_inputs) = build_maps_for_config(cfg_opt, &tap_index, &target_list);
        if any_non_hermetic(cfg_opt, &target_list, &target_builds) {
            (false, chain.len() - 1, 0, "non_hermetic_target".to_string(), Vec::new())
        } else {
            match tap_index::compute_suspects(
                &store,
                &meta,
                &tap_index,
                cfg_src,
                &target_list,
                &target_builds,
                &build_inputs,
                &chain,
            ) {
                Ok(an) if an.pruned && !an.suspects.is_empty() => (
                    true,
                    an.suspects.len(),
                    an.skipped_steps,
                    an.reason,
                    an.suspects,
                ),
                Ok(an) => (false, an.total_steps, 0, an.reason, Vec::new()),
                Err(_) => (false, chain.len() - 1, 0, "analysis_error".into(), Vec::new()),
            }
        }
    };

    let mut lo = 0usize;
    let mut hi = chain.len() - 1;
    let mut steps = Vec::new();

    while lo + 1 < hi {
        let probe = if pruned {
            tap_index::next_pruned_probe(lo, hi, &active_suspects)
        } else {
            lo + (hi - lo) / 2
        };
        let probe_oid = chain[probe];
        let run_opts = TapRunOptions {
            repo_dir: repo_dir.clone(),
            snapshot_id: None,
            rev: Some(probe_oid.to_hex()),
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
            sandbox: None,
            sandbox_net: None,
            verify_determinism: false,
        };
        let rep = run_tap_with_daemon(&run_opts, daemon)?;
        let (st, cached, dur) = match rep.targets.first() {
            Some(t) => (t.status.clone(), t.cached, t.duration_ms),
            None => ("missing_target".into(), false, rep.duration_ms),
        };
        let passed = matches!(st.as_str(), "pass" | "cached_pass" | "flaky_pass");
        steps.push(BisectStep {
            commit: probe_oid,
            status: st,
            cached,
            duration_ms: dur,
        });
        if passed {
            lo = probe;
        } else {
            hi = probe;
        }
    }

    let culprit_oid = chain[hi];
    let last_good_oid = chain[lo];
    let c_obj = store.read_commit(&culprit_oid)?;
    let culprit_change_id = meta.change_id_for_commit(&culprit_oid, &c_obj.message);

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
        pruned,
        suspect_count,
        pruned_commits,
        prune_reason,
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
            sandbox: None,
            sandbox_net: None,
            verify_determinism: false,
        };
        if let Some(sock) = daemon.socket() {
            let _ = rpc_call(sock, &json!({ "op": "refresh" }));
        }
        let report = run_tap_with_daemon(&run_opts, &daemon)?;

        let mut culprits = Vec::new();
        let mut reverted_commits = BTreeSet::new();
        let mut auto_reverted = Vec::new();
        let mut failed_items: Vec<(String, Oid, u64)> = Vec::new();
        let tap_index = TapIndex::load(&repo_dir);

        for tr in &report.targets {
            if matches!(tr.status.as_str(), "pass" | "cached_pass" | "flaky_pass") {
                state.target_last_green.insert(tr.name.clone(), tip_oid);
            } else if (tr.status == "fail" || tr.status == "build_failed") && opts.auto_bisect {
                if let Some(&good_oid) = state.target_last_green.get(&tr.name) {
                    if good_oid != tip_oid {
                        let dur_hint = tap_index.target_duration_hint(&tr.name).min(tr.duration_ms.max(1));
                        failed_items.push((tr.name.clone(), good_oid, dur_hint));
                    }
                }
            }
        }

        // Suspect-pruned Failure Clustering:
        // Sort failed targets by `(good_oid, fastest_duration_first)` so the quickest representative
        // pinpoints the culprit first; sibling targets sharing that culprit confirm it in 1-2 probes
        // (`PASS(culprit - 1) && FAIL(culprit)`) instead of re-running full binary searches!
        failed_items.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)).then_with(|| a.0.cmp(&b.0)));

        let mut known_culprits: Vec<Oid> = Vec::new();
        let mut chain_cache: HashMap<Oid, Vec<Oid>> = HashMap::new();

        for (tname, good_oid, _) in failed_items {
            let chain_opt = chain_cache
                .entry(good_oid)
                .or_insert_with(|| first_parent_chain(&store, &good_oid, &tip_oid, 4096).unwrap_or_default())
                .clone();

            let mut resolved: Option<TapBisectReport> = None;
            let mut narrowed_good = good_oid;
            let mut narrowed_bad = tip_oid;

            // Try verifying against already-discovered culprits in this watch tick first!
            if chain_opt.len() >= 2 && !known_culprits.is_empty() {
                let exact_filter = format!("^{}$", regex::escape(&tname));
                let probe_one = |oid: Oid| -> io::Result<(bool, BisectStep)> {
                    let ro = TapRunOptions {
                        repo_dir: repo_dir.clone(),
                        snapshot_id: None,
                        rev: Some(oid.to_hex()),
                        config_path: opts.config_path.clone(),
                        daemon_socket: opts.daemon_socket.clone(),
                        build_dir: opts.build_dir.clone(),
                        mode: opts.mode,
                        stage: None,
                        filter: Some(exact_filter.clone()),
                        shard: None,
                        jobs: Some(1),
                        no_cache: false,
                        no_trace: false,
                        list_only: false,
                        threads: opts.threads,
                        sandbox: None,
                        sandbox_net: None,
                        verify_determinism: false,
                    };
                    let rep = run_tap_with_daemon(&ro, &daemon)?;
                    let (st, cached, dur) = match rep.targets.first() {
                        Some(t) => (t.status.clone(), t.cached, t.duration_ms),
                        None => ("missing_target".into(), false, rep.duration_ms),
                    };
                    let passed = matches!(st.as_str(), "pass" | "cached_pass" | "flaky_pass");
                    Ok((
                        passed,
                        BisectStep {
                            commit: oid,
                            status: st,
                            cached,
                            duration_ms: dur,
                        },
                    ))
                };

                for &cand_oid in &known_culprits {
                    let Some(idx) = chain_opt.iter().position(|&o| o == cand_oid) else {
                        continue;
                    };
                    if idx == 0 {
                        continue;
                    }
                    let t0 = Instant::now();
                    let mut steps = Vec::new();
                    let prev_oid = chain_opt[idx - 1];
                    let prev_ok = if idx == 1 {
                        true // `chain_opt[0] == good_oid` is already proven green!
                    } else if let Ok((ok, step)) = probe_one(prev_oid) {
                        steps.push(step);
                        ok
                    } else {
                        continue;
                    };
                    if !prev_ok {
                        // Already broken before `cand_oid` — narrow upper bound for bisect!
                        narrowed_bad = prev_oid;
                        break;
                    }
                    let cur_bad = if idx == chain_opt.len() - 1 {
                        true // `chain_opt[last] == tip_oid` is already proven failing!
                    } else if let Ok((ok, step)) = probe_one(cand_oid) {
                        steps.push(step);
                        !ok
                    } else {
                        continue;
                    };
                    if cur_bad {
                        if let Ok(c_obj) = store.read_commit(&cand_oid) {
                            let cid = meta.change_id_for_commit(&cand_oid, &c_obj.message);
                            resolved = Some(TapBisectReport {
                                target: tname.clone(),
                                good_commit: good_oid,
                                bad_commit: tip_oid,
                                last_good_commit: prev_oid,
                                culprit_commit: cand_oid,
                                culprit_change_id: cid,
                                culprit_author: c_obj.author.clone(),
                                culprit_subject: c_obj.subject().to_string(),
                                chain_len: chain_opt.len(),
                                pruned: true,
                                suspect_count: 1,
                                pruned_commits: chain_opt.len().saturating_sub(2),
                                prune_reason: "cluster_culprit_verified".into(),
                                steps,
                                duration_ms: t0.elapsed().as_millis() as u64,
                            });
                            break;
                        }
                    } else {
                        // Still green at `cand_oid` — narrow lower bound for bisect!
                        narrowed_good = cand_oid;
                    }
                }
            }

            let culprit_opt = if let Some(r) = resolved {
                Some(r)
            } else {
                let b_opts = TapBisectOptions {
                    repo_dir: repo_dir.clone(),
                    good_rev: narrowed_good.to_hex(),
                    bad_rev: narrowed_bad.to_hex(),
                    target_name: tname.clone(),
                    config_path: opts.config_path.clone(),
                    daemon_socket: opts.daemon_socket.clone(),
                    build_dir: opts.build_dir.clone(),
                    mode: opts.mode,
                    no_cache: false,
                    no_prune: false,
                    threads: opts.threads,
                };
                run_bisect_with_daemon(&b_opts, &daemon).ok()
            };

            if let Some(culprit) = culprit_opt {
                if !known_culprits.contains(&culprit.culprit_commit) {
                    known_culprits.push(culprit.culprit_commit);
                }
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
    for b in &rep.builds {
        let name = b["name"].as_str().unwrap_or("build");
        let st = b["status"].as_str().unwrap_or("pass");
        let dur = b["duration_ms"].as_u64().unwrap_or(0);
        let tag = match st {
            "cached" => "B-SKIP",
            "pass" => "BUILD ",
            _ => "B-FAIL",
        };
        println!("  [{tag}] {:36} {:>6} ms", name, dur);
    }
    for t in &rep.targets {
        let tag = match t.status.as_str() {
            "cached_pass" => "CACHED",
            "pass" => "PASS  ",
            "flaky_pass" => "FLAKY ",
            "listed" => "TARGET",
            "build_failed" => "BFAIL ",
            "nondeterministic" => "NONDET",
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
        if t.status == "fail" || t.status == "build_failed" || t.status == "nondeterministic" {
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
inputs = ["src", "CMakeLists.txt"]
outputs = ["$GIV_TAP_BUILD_DIR/cmake/bin"]
watch_env = ["CXX"]
hermetic = true
trace_reads = false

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
        assert_eq!(cfg.build[0].inputs, vec!["src", "CMakeLists.txt"]);
        assert_eq!(cfg.build[0].outputs, vec!["$GIV_TAP_BUILD_DIR/cmake/bin"]);
        assert_eq!(cfg.build[0].watch_env, vec!["CXX"]);
        assert_eq!(cfg.build[0].hermetic, Some(true));
        assert_eq!(cfg.build[0].trace_reads, Some(false));
        assert_eq!(cfg.target.len(), 1);
        assert_eq!(cfg.target[0].env.get("FOO").map(String::as_str), Some("bar#baz"));
        let resolved = resolve_static_target(&cfg.target[0], &cfg.defaults);
        assert_eq!(resolved.link_deps, vec!["node_modules", ".venv"]);
        assert_eq!(cfg.discover.len(), 1);
        assert_eq!(cfg.discover[0].preset.as_deref(), Some("ctest"));
        assert_eq!(cfg.discover[0].stage.as_deref(), Some("presubmit"));
    }

    #[test]
    fn non_hermetic_helper_covers_targets_discovers_and_builds() {
        let raw = r#"
[defaults]
hermetic = true

[[build]]
name = "b_ok"
cmd = ["true"]

[[build]]
name = "b_impure"
cmd = ["true"]
hermetic = false

[[target]]
name = "t_ok"
cmd = ["true"]
build = "b_ok"

[[target]]
name = "t_impure"
cmd = ["true"]
hermetic = false

[[target]]
name = "t_via_impure_build"
cmd = ["true"]
build = "b_impure"

[[discover]]
name = "ext"
cmd = ["true"]
hermetic = false
"#;
        let cfg = parse_tap_config(raw).unwrap();
        let idx = TapIndex::default();
        let names = vec![
            "t_ok".to_string(),
            "t_impure".to_string(),
            "t_via_impure_build".to_string(),
            "ext:case1".to_string(),
        ];
        let (target_builds, _) = build_maps_for_config(Some(&cfg), &idx, &names);
        assert!(is_build_hermetic(&cfg, "b_ok"));
        assert!(!is_build_hermetic(&cfg, "b_impure"));
        assert!(is_target_hermetic(&cfg, "t_ok", &target_builds));
        assert!(!is_target_hermetic(&cfg, "t_impure", &target_builds));
        assert!(!is_target_hermetic(&cfg, "t_via_impure_build", &target_builds));
        assert!(!is_target_hermetic(&cfg, "ext:case1", &target_builds));
        assert!(!any_non_hermetic(Some(&cfg), &["t_ok".to_string()], &target_builds));
        assert!(any_non_hermetic(Some(&cfg), &["t_ok".to_string(), "t_impure".to_string()], &target_builds));
        assert!(any_non_hermetic(Some(&cfg), &["t_via_impure_build".to_string()], &target_builds));
    }

    #[test]
    fn toml_sandbox_config_and_trace_drift_detection() {
        let raw = r#"
[defaults]
sandbox = "strict"
sandbox_net = "deny"
sandbox_ro = ["/opt/shared"]

[[build]]
name = "b1"
cmd = ["true"]
sandbox = "env"

[[target]]
name = "t1"
cmd = ["true"]
sandbox_ro = ["/opt/extra"]
sandbox_rw = ["/tmp/custom"]

[[target]]
name = "t_net"
cmd = ["true"]
sandbox_net = "allow"
"#;
        let cfg = parse_tap_config(raw).unwrap();
        assert_eq!(cfg.defaults.sandbox, SandboxMode::Strict);
        assert_eq!(cfg.defaults.sandbox_net, SandboxNet::Deny);
        assert_eq!(cfg.build[0].sandbox, Some(SandboxMode::Env));
        let r1 = resolve_static_target(&cfg.target[0], &cfg.defaults);
        assert_eq!(r1.sandbox, SandboxMode::Strict);
        assert_eq!(r1.sandbox_net, SandboxNet::Deny);
        assert_eq!(r1.sandbox_ro, vec!["/opt/shared", "/opt/extra"]);
        assert_eq!(r1.sandbox_rw, vec!["/tmp/custom"]);
        let r2 = resolve_static_target(&cfg.target[1], &cfg.defaults);
        assert_eq!(r2.sandbox_net, SandboxNet::Allow);

        // Trace drift checks: catches random sampling outside `inputs`, ignores drift covered by `inputs`.
        let t1 = ReadTrace {
            read_files: vec!["src/runner.py".into(), "cases/c1.json".into()],
            listed_dirs: vec!["cases".into()],
            missing_paths: vec![],
            truncated: false,
        };
        let t2 = ReadTrace {
            read_files: vec!["src/runner.py".into(), "cases/c2.json".into()],
            listed_dirs: vec!["cases".into()],
            missing_paths: vec![],
            truncated: false,
        };
        assert!(compute_uncovered_trace_drift(&[], &t1, &t1).is_none());
        let drift = compute_uncovered_trace_drift(&[], &t1, &t2).expect("must catch uncovered drift");
        assert_eq!(drift.run1_only_reads, vec!["cases/c1.json"]);
        assert_eq!(drift.run2_only_reads, vec!["cases/c2.json"]);
        // Once `cases` is declared as a Merkle static input, random sampling within `cases/` is sound!
        assert!(compute_uncovered_trace_drift(&["cases".into()], &t1, &t2).is_none());
    }

    #[test]
    fn expand_vars_supports_host_home_host_env_nesting_and_defaults_env() {
        let vars = [("GIV_TAP_BUILD_DIR", "/tmp/build"), ("GIV_REPO", "/srv/repo")];
        let host_home = host_home_string();
        assert_eq!(expand_vars("${GIV_TAP_BUILD_DIR}/out", &vars), "/tmp/build/out");
        assert_eq!(expand_vars("$GIV_REPO/a:$GIV_REPO_OTHER", &vars), "/srv/repo/a:$GIV_REPO_OTHER");
        assert_eq!(expand_vars("${HOST_HOME}/.sdk", &vars), format!("{host_home}/.sdk"));
        // Unset host env expands to empty without fallback, or recursively expands nested fallback.
        assert_eq!(expand_vars("${HOST_ENV:GIV_TAP_UNSET_VAR_8821}", &vars), "");
        assert_eq!(
            expand_vars("${HOST_ENV:GIV_TAP_UNSET_A:-${HOST_ENV:GIV_TAP_UNSET_B:-${HOST_HOME}/.tool}}", &vars),
            format!("{host_home}/.tool")
        );
        assert_eq!(
            expand_vars("${HOST_ENV:GIV_TAP_UNSET_CACHE:-${GIV_TAP_BUILD_DIR}/cache}", &vars),
            "/tmp/build/cache"
        );
        // Existing host env wins over fallback.
        if let Ok(path_val) = env::var("PATH") {
            if !path_val.is_empty() {
                assert_eq!(expand_vars("${HOST_ENV:PATH:-/fallback}", &vars), path_val);
            }
        }
        // Unknown shell parameter expansions are preserved verbatim.
        assert_eq!(expand_vars("echo ${SHELL_ONLY:-keep}", &vars), "echo ${SHELL_ONLY:-keep}");

        // `[defaults] env` merges into targets with target-level override.
        let raw = r#"
[defaults]
sandbox = "strict"
env = { SDK_ROOT = "${HOST_ENV:GIV_TAP_UNSET_SDK:-${HOST_HOME}/.sdk}", MODE = "default" }
sandbox_ro = ["${HOST_ENV:GIV_TAP_UNSET_SDK:-${HOST_HOME}/.sdk}"]

[[target]]
name = "t_merged"
cmd = ["true"]
env = { MODE = "override", EXTRA = "1" }
"#;
        let cfg = parse_tap_config(raw).unwrap();
        let resolved = resolve_static_target(&cfg.target[0], &cfg.defaults);
        assert_eq!(
            resolved.env.get("SDK_ROOT").map(String::as_str),
            Some("${HOST_ENV:GIV_TAP_UNSET_SDK:-${HOST_HOME}/.sdk}")
        );
        assert_eq!(resolved.env.get("MODE").map(String::as_str), Some("override"));
        assert_eq!(resolved.env.get("EXTRA").map(String::as_str), Some("1"));
    }

    #[test]
    fn discovery_target_names_must_be_unique_before_they_become_cache_keys() {
        let mut spec = TapTargetSpec::default();
        spec.name = "suite:same".into();
        spec.cmd = vec!["true".into()];
        let first = resolve_static_target(&spec, &TapDefaults::default());
        let mut second = first.clone();
        assert!(ensure_unique_target_names(&[first.clone(), second.clone()])
            .unwrap_err()
            .to_string()
            .contains("suite:same"));
        second.name = "suite:other".into();
        assert!(ensure_unique_target_names(&[first, second]).is_ok());
    }
}
