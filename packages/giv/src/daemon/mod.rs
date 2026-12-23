//! `givd`: unified daemon serving the pack-only object store, metadata/ChangeId/stash ledger,
//! thin workspaces (FUSE3 on Unix; WinFsp/ProjFS planned for Phase 2 on Windows), in-process
//! 3-way merge, Git bridge, and sub-millisecond JSON-line RPC.

#[cfg(all(test, unix))]
mod lifecycle_fixture;
#[cfg(unix)]
mod deadline;
#[cfg(unix)]
pub(crate) use deadline::rpc_call_until;
#[cfg(unix)]
pub mod query_ops;
#[cfg(unix)]
mod remove_changes;
#[cfg(unix)]
mod rename;
#[cfg(unix)]
mod share;
#[cfg(unix)]
pub mod vcs_ops;
#[cfg(unix)]
pub mod ws_ops;
#[cfg(unix)]
mod unix_server;
#[cfg(all(test, unix))]
mod ws_ops_remove_tests;

#[cfg(unix)]
pub(crate) use unix_server::*;

use serde_json::Value;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct MaintenanceConfig {
    /// Seconds between background maintenance ticks (0 disables automatic periodic GC/checkpoint).
    pub gc_interval_secs: u64,
    /// Max age in seconds of unpinned snapshots before background pruning (0 disables age pruning).
    pub snapshot_ttl_secs: u64,
    /// Minimum newest snapshots always preserved during background pruning.
    pub keep_snapshots: usize,
    /// Grace period in seconds before unlinking compacted segments (`manifest.json` retired list).
    pub compact_grace_secs: u64,
    /// Live segment count threshold triggering background slab compaction.
    pub auto_compact_segments: usize,
    /// `meta/events.jsonl` size threshold (bytes) triggering background checkpoint compaction.
    pub auto_compact_events_bytes: u64,
    /// Optional VmRSS watermark (MiB) triggering proactive LRU cache trimming (0 disables).
    pub max_rss_mb: u64,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            gc_interval_secs: 0,
            snapshot_ttl_secs: 86_400,
            keep_snapshots: 256,
            compact_grace_secs: 3_600,
            auto_compact_segments: 16,
            auto_compact_events_bytes: 16 << 20,
            max_rss_mb: 0,
        }
    }
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
pub fn run_daemon(
    _repo_dir: PathBuf,
    _state_dir: PathBuf,
    _control: PathBuf,
    _worker_control: Option<PathBuf>,
    _mount: PathBuf,
    _threads: usize,
    _readonly: bool,
    _maintenance: MaintenanceConfig,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "giv daemon FUSE workspace mounting is currently available on Unix/Linux (Windows WinFsp/ProjFS backend is planned for Phase 2). On Windows Phase 1, use `giv init`, `giv import-git`, `giv export-git`, `giv materialize`, `giv exec`, and `giv tap` (which automatically run in materialize mode).",
    ))
}

// Preserve reference resolution failures across RPC without classifying error text.
#[derive(Debug)]
struct ReferenceError(String);

impl std::fmt::Display for ReferenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for ReferenceError {}

pub(crate) fn reference_error(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), ReferenceError(error.to_string()))
}

pub(crate) fn is_reference_error(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<ReferenceError>())
}

/// Sends one JSON request to a running `givd` over the platform control channel
/// (Unix domain socket on Unix; token-authenticated loopback TCP descriptor file on Windows).
pub fn rpc_call(control: &Path, req: &Value) -> io::Result<Value> {
    #[cfg(unix)]
    let stream = {
        let s = std::os::unix::net::UnixStream::connect(control)?;
        let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
        let _ = s.set_read_timeout(Some(Duration::from_secs(600)));
        s
    };
    #[cfg(windows)]
    let stream = {
        let s = crate::sys::connect_loopback_ipc(control)?;
        let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
        let _ = s.set_read_timeout(Some(Duration::from_secs(600)));
        s
    };

    rpc_exchange(stream, req)
}

#[cfg(not(unix))]
pub(crate) fn rpc_call_until(_: &Path, _: &Value, _: std::time::Instant) -> io::Result<Value> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "ephemeral FUSE requires Unix",
    ))
}

pub(crate) fn rpc_exchange(mut stream: impl io::Read + Write, req: &Value) -> io::Result<Value> {
    // Old daemons reject an unknown operation before doing any work. Never
    // retry a failed export with legacy semantics, even after reconnecting.
    let verified_op = match req.get("op").and_then(Value::as_str) {
        Some("export_git" | "export_git_v2") => Some("export_git_v2"),
        Some("sync_remote" | "sync_remote_v2") => Some("sync_remote_v2"),
        Some("git_push_head") => Some("git_push_head"),
        _ => None,
    };
    let mut s = if let Some(op) = verified_op {
        let mut request = req.clone();
        request["op"] = Value::from(op);
        request.to_string()
    } else {
        req.to_string()
    };
    s.push('\n');
    stream.write_all(s.as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "givd closed control channel without reply",
        ));
    }
    let val: Value = serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = val.get("error").and_then(Value::as_str).unwrap_or("unknown givd error");
        let error = io::Error::other(msg.to_string());
        return Err(if val["error_code"] == "invalid_reference" {
            reference_error(error)
        } else {
            error
        });
    }
    if let Some(op) = verified_op {
        if val.get("verified_export") != Some(&Value::Bool(true)) {
            return Err(io::Error::other(format!(
                "givd did not confirm {op}, upgrade the daemon"
            )));
        }
    }
    Ok(val)
}

pub fn hex_decode(hex: &str) -> io::Result<Vec<u8>> {
    let b = hex.as_bytes();
    if b.len() % 2 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "odd hex length"));
    }
    let val = |c: u8| -> io::Result<u8> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid hex byte")),
        }
    };
    let mut out = Vec::with_capacity(b.len() / 2);
    for i in (0..b.len()).step_by(2) {
        out.push((val(b[i])? << 4) | val(b[i + 1])?);
    }
    Ok(out)
}
