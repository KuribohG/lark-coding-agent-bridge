//! Repository metadata: refs, monotonic main revision counter, stable ChangeIds, immutable
//! Delta Snapshots, Operation Log (audit/undo), and content-addressed Observation/Test Cache.
//!
//! All mutations are appended to crash-safe JSONL logs under `<repo>/meta/` and kept indexed in memory.

#![cfg_attr(not(unix), allow(dead_code))]

use crate::oid::{make_id, ObjKind, Oid};
use crate::store::sync_dir;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_INMEM_OPS: usize = 4_096;
const OPS_COMPACT_BYTES: u64 = 4 << 20;
const MAX_CLOSED_CHANGES: usize = 2_000;

static META_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static PROCESS_NONCE: OnceLock<u64> = OnceLock::new();

pub fn process_nonce() -> u64 {
    *PROCESS_NONCE.get_or_init(|| {
        let mut h = RandomState::new().build_hasher();
        h.write_u32(std::process::id());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        h.write_u128(nanos);
        h.finish()
    })
}

fn tmp_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}.{:x}.{}.{:x}", std::process::id(), process_nonce(), seq, nanos)
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Generates a collision-resistant observation ID across multiple hosts sharing 3FS/Weka.
pub fn make_obs_id(tree_oid: &Oid, target: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nonce = process_nonce();
    make_id(
        "obs",
        &[
            tree_oid.as_bytes(),
            target.as_bytes(),
            &nanos.to_le_bytes(),
            &std::process::id().to_le_bytes(),
            &nonce.to_le_bytes(),
            &seq.to_le_bytes(),
        ],
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepoConfig {
    pub format_version: u32,
    pub default_ref: String,
    pub base_git_dir: Option<String>,
    pub git_remote: Option<String>,
    pub last_exported_oid: Option<Oid>,
}

impl Default for RepoConfig {
    fn default() -> Self {
        RepoConfig {
            format_version: 1,
            default_ref: "refs/heads/main".into(),
            base_git_dir: None,
            git_remote: None,
            last_exported_oid: None,
        }
    }
}

/// A single delta entry in an immutable workspace snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SnapshotDelta {
    Set {
        path: String,
        executable: bool,
        #[serde(default)]
        symlink: bool,
        oid: Oid,
        size: u64,
    },
    Delete {
        path: String,
    },
}

/// A named stash backed by an immutable snapshot (O(changed), zero loose objects).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StashEntry {
    pub id: String,
    pub workspace: String,
    pub base_commit: Oid,
    pub base_tree: Oid,
    pub snapshot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_snapshot_id: Option<String>,
    pub message: String,
    pub created_at: i64,
}

/// CitC-style immutable snapshot: globally readable by any local or remote worker/verifier.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub base_commit: Oid,
    pub base_tree: Oid,
    /// Computed full Git tree OID (materialized lazily or eagerly on commit/merge).
    pub tree_oid: Option<Oid>,
    pub changes: Vec<SnapshotDelta>,
    pub workspace: String,
    pub label: Option<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangeRevision {
    pub rev: u32,
    pub base_commit: Oid,
    pub commit_oid: Oid,
    pub tree_oid: Oid,
    pub snapshot_id: Option<String>,
    pub changed_paths: Vec<String>,
    pub message: String,
    pub author: String,
    pub created_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Open,
    Landed,
    Abandoned,
}

/// Piper CL / Jujutsu-style stable Change object whose ID survives rebases & landing replays.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    pub id: String,
    pub status: ChangeStatus,
    pub workspace: Option<String>,
    /// Optional parent CL for stacked changes (`giv stack`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_change_id: Option<String>,
    pub landed_oid: Option<Oid>,
    pub landed_rev: Option<u64>,
    pub revisions: Vec<ChangeRevision>,
}

impl Change {
    pub fn latest(&self) -> Option<&ChangeRevision> {
        self.revisions.last()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpRecord {
    pub op_id: u64,
    pub ts: i64,
    pub kind: String,
    pub actor: String,
    pub ref_name: Option<String>,
    pub before_oid: Option<Oid>,
    pub after_oid: Option<Oid>,
    pub main_rev: u64,
    pub details: serde_json::Value,
}

/// Content-addressed verification/observation record (TAP / Discovery Loop style).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Observation {
    pub id: String,
    pub tree_oid: Oid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_digest: Option<Oid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_paths: Vec<String>,
    pub snapshot_id: Option<String>,
    pub change_id: Option<String>,
    pub target: String,
    pub status: String,
    pub duration_ms: u64,
    pub recorded_at: i64,
    #[serde(default)]
    pub recorded_at_ms: i64,
    pub meta: serde_json::Value,
}

/// Computes a deterministic content-addressed digest over only the declared `input_paths`
/// (files or directories — directories hash via their Git Merkle subtree OID in O(depth)!).
/// Unrelated edits outside `input_paths` yield the exact same digest -> 100% TAP cache hit.
pub fn compute_inputs_digest(
    store: &crate::store::ObjectStore,
    root_tree: &Oid,
    input_paths: &[String],
) -> io::Result<(Oid, Vec<String>)> {
    let mut norm: Vec<String> = input_paths
        .iter()
        .map(|p| p.trim().trim_matches('/').to_string())
        .filter(|p| !p.is_empty() && p != ".")
        .collect();
    norm.sort();
    norm.dedup();
    if norm.is_empty() {
        return Ok((*root_tree, Vec::new()));
    }
    let mut buf = Vec::with_capacity(norm.len() * 64 + 32);
    buf.extend_from_slice(b"giv-obs-inputs-v1\n");
    for p in &norm {
        match store.lookup_path(root_tree, p.as_bytes())? {
            Some(entry) => {
                buf.extend_from_slice(b"P\0");
                buf.extend_from_slice(p.as_bytes());
                buf.push(0);
                buf.extend_from_slice(entry.kind.git_mode_bytes());
                buf.push(0);
                buf.extend_from_slice(entry.oid.as_bytes());
                buf.push(b'\n');
            }
            None => {
                buf.extend_from_slice(b"M\0");
                buf.extend_from_slice(p.as_bytes());
                buf.push(b'\n');
            }
        }
    }
    Ok((Oid::hash_git_object(ObjKind::Blob, &buf), norm))
}

/// Constructive Trace dependency template (Shake / BuildXL model):
/// records the exact repo-relative VFS observations made during a target execution,
/// plus optional static `static_inputs` and `extra_fingerprint` (external build artifact/env hash).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceTemplate {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub static_inputs: Vec<String>,
    #[serde(default)]
    pub read_files: Vec<String>,
    /// Directories enumerated via `readdir`; hashed by SHALLOW `(name, is_dir)` immediate children
    /// ONLY so editing an untouched sibling file never causes false cache invalidation!
    #[serde(default)]
    pub listed_dirs: Vec<String>,
    /// Paths probed with `ENOENT` (negative dependencies); invalidates if any such path appears.
    #[serde(default)]
    pub missing_paths: Vec<String>,
    pub trace_digest: Oid,
    pub recorded_at: i64,
}

/// Evaluates a Constructive Trace dependency template against `root_tree` in O(deps) memory lookups.
#[allow(clippy::too_many_arguments)]
pub fn compute_trace_digest(
    store: &crate::store::ObjectStore,
    root_tree: &Oid,
    target: &str,
    extra_fingerprint: Option<&str>,
    static_inputs: &[String],
    read_files: &[String],
    listed_dirs: &[String],
    missing_paths: &[String],
) -> io::Result<Oid> {
    let mut buf = Vec::with_capacity((read_files.len() + listed_dirs.len() + missing_paths.len()) * 64 + 128);
    buf.extend_from_slice(b"giv-constructive-trace-v1\n");
    buf.extend_from_slice(b"T\0");
    buf.extend_from_slice(target.as_bytes());
    buf.push(b'\n');
    if let Some(fp) = extra_fingerprint {
        buf.extend_from_slice(b"E\0");
        buf.extend_from_slice(fp.as_bytes());
        buf.push(b'\n');
    }

    for p in static_inputs {
        let norm = p.trim().trim_matches('/');
        if norm.is_empty() || norm == "." {
            buf.extend_from_slice(b"S\0.\0");
            buf.extend_from_slice(root_tree.as_bytes());
            buf.push(b'\n');
            continue;
        }
        match store.lookup_path(root_tree, norm.as_bytes())? {
            Some(entry) => {
                buf.extend_from_slice(b"S\0");
                buf.extend_from_slice(norm.as_bytes());
                buf.push(0);
                buf.extend_from_slice(entry.kind.git_mode_bytes());
                buf.push(0);
                buf.extend_from_slice(entry.oid.as_bytes());
                buf.push(b'\n');
            }
            None => {
                buf.extend_from_slice(b"SM\0");
                buf.extend_from_slice(norm.as_bytes());
                buf.push(b'\n');
            }
        }
    }

    for p in read_files {
        match store.lookup_path(root_tree, p.as_bytes())? {
            Some(entry) => {
                buf.extend_from_slice(b"R\0");
                buf.extend_from_slice(p.as_bytes());
                buf.push(0);
                buf.extend_from_slice(entry.kind.git_mode_bytes());
                buf.push(0);
                buf.extend_from_slice(entry.oid.as_bytes());
                buf.push(b'\n');
            }
            None => {
                buf.extend_from_slice(b"RM\0");
                buf.extend_from_slice(p.as_bytes());
                buf.push(b'\n');
            }
        }
    }

    for d in listed_dirs {
        let dir_oid = if d.is_empty() {
            Some(*root_tree)
        } else {
            store
                .lookup_path(root_tree, d.as_bytes())?
                .filter(|e| e.kind.is_dir())
                .map(|e| e.oid)
        };
        match dir_oid {
            Some(oid) => {
                buf.extend_from_slice(b"D\0");
                buf.extend_from_slice(d.as_bytes());
                buf.push(0);
                let tree = store.tree(&oid)?;
                for e in &tree.entries {
                    buf.push(if e.kind.is_dir() { b'd' } else { b'f' });
                    buf.extend_from_slice(&e.name);
                    buf.push(0);
                }
                buf.push(b'\n');
            }
            None => {
                buf.extend_from_slice(b"DM\0");
                buf.extend_from_slice(d.as_bytes());
                buf.push(b'\n');
            }
        }
    }

    for m in missing_paths {
        let present = store.lookup_path(root_tree, m.as_bytes())?.is_some();
        buf.extend_from_slice(if present { b"N1\0" } else { b"N0\0" });
        buf.extend_from_slice(m.as_bytes());
        buf.push(b'\n');
    }

    Ok(Oid::hash_git_object(ObjKind::Blob, &buf))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum MetaEvent {
    SetRef { name: String, oid: Oid, main_rev: Option<u64> },
    DeleteRef { name: String },
    PutSnapshot { snapshot: Snapshot },
    SetSnapshotTree { id: String, tree_oid: Oid },
    UpsertChange { change: Change },
    PushStash { stash: StashEntry },
    DropStash { id: String },
    RecordObs { obs: Observation },
    SetExported { oid: Oid },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetaCompactReport {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub before_snapshots: usize,
    pub after_snapshots: usize,
    pub pruned_snapshots: usize,
}

#[derive(Default)]
struct State {
    config: RepoConfig,
    refs: BTreeMap<String, Oid>,
    main_rev: u64,
    rev_to_oid: BTreeMap<u64, Oid>,
    snapshots: HashMap<String, Snapshot>,
    snapshot_seq: HashMap<String, u64>,
    next_snapshot_seq: u64,
    changes: BTreeMap<String, Change>,
    stashes: Vec<StashEntry>,
    ops: VecDeque<OpRecord>,
    last_op_id: u64,
    /// Legacy observations loaded from `events.jsonl` (`RecordObs`); new file-backed observations live under `meta/obs/`.
    obs_by_tree: HashMap<Oid, Vec<Observation>>,
    events_offset: u64,
    events_ino: u64,
    ops_offset: u64,
    ops_ino: u64,
}

impl State {
    fn push_op(&mut self, op: OpRecord) {
        self.last_op_id = self.last_op_id.max(op.op_id);
        self.ops.push_back(op);
        while self.ops.len() > MAX_INMEM_OPS {
            self.ops.pop_front();
        }
    }
}

pub struct MetaStore {
    repo_dir: PathBuf,
    meta_dir: PathBuf,
    readonly: bool,
    state: RwLock<State>,
}

fn append_jsonl<T: Serialize>(path: &Path, value: &T) -> io::Result<u64> {
    let mut line = serde_json::to_string(value).map_err(io::Error::other)?;
    line.push('\n');
    let bytes = line.as_bytes();
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let orig_len = file.metadata().map_or(0, |m| m.len());
    if let Err(e) = file.write_all(bytes) {
        let _ = file.set_len(orig_len);
        return Err(e);
    }
    file.sync_data()?;
    Ok(bytes.len() as u64)
}

fn write_atomic_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let tmp = path.with_extension(format!("tmp.{}", tmp_suffix()));
    {
        let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    crate::sys::atomic_replace(&tmp, path)?;
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

fn trim_ascii_whitespace(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

/// Lock-free cached `[[discover]]` result bound to a Constructive Trace (or static input set)
/// plus external artifact digests (e.g. compiled Cargo test executables under `$GIV_TAP_BUILD_DIR`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiscoverCacheEntry {
    pub discover_name: String,
    pub trace_digest: Oid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_fingerprint: Option<String>,
    #[serde(default)]
    pub static_inputs: Vec<String>,
    #[serde(default)]
    pub read_files: Vec<String>,
    #[serde(default)]
    pub listed_dirs: Vec<String>,
    #[serde(default)]
    pub missing_paths: Vec<String>,
    pub targets_json: serde_json::Value,
    #[serde(default)]
    pub external_digests: BTreeMap<String, String>,
    pub recorded_at_ms: i64,
}

impl MetaStore {
    pub fn init(repo_dir: &Path, config: RepoConfig) -> io::Result<MetaStore> {
        let meta_dir = repo_dir.join("meta");
        fs::create_dir_all(&meta_dir)?;
        write_atomic_json(&repo_dir.join("config.json"), &config)?;
        MetaStore::open(repo_dir)
    }

    pub fn open(repo_dir: &Path) -> io::Result<MetaStore> {
        Self::open_mode(repo_dir, false)
    }

    pub fn open_readonly(repo_dir: &Path) -> io::Result<MetaStore> {
        Self::open_mode(repo_dir, true)
    }

    fn open_mode(repo_dir: &Path, readonly: bool) -> io::Result<MetaStore> {
        let meta_dir = repo_dir.join("meta");
        if !readonly && !meta_dir.exists() {
            fs::create_dir_all(&meta_dir)?;
        }
        let cfg_path = repo_dir.join("config.json");
        let config: RepoConfig = if cfg_path.exists() {
            serde_json::from_slice(&fs::read(&cfg_path)?).map_err(io::Error::other)?
        } else {
            RepoConfig::default()
        };

        let mut st = State {
            config,
            ..Default::default()
        };

        let events_path = meta_dir.join("events.jsonl");
        if events_path.exists() {
            let file = fs::File::open(&events_path)?;
            let md = file.metadata()?;
            st.events_ino = crate::sys::file_identity_of(&file).map_or_else(|_| crate::sys::file_identity(&md).1, |(_, i)| i);
            let file_len = md.len();
            let mut reader = BufReader::new(file);
            let mut pos = 0u64;
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let n = reader.read_until(b'\n', &mut buf)?;
                if n == 0 {
                    break;
                }
                if !buf.ends_with(b"\n") {
                    break;
                }
                let trimmed = trim_ascii_whitespace(&buf);
                if !trimmed.is_empty() {
                    let Ok(ev) = serde_json::from_slice::<MetaEvent>(trimmed) else {
                        log::warn!("ignoring torn tail line in meta/events.jsonl at offset {pos}");
                        break;
                    };
                    apply_event(&mut st, ev);
                }
                pos += n as u64;
            }
            if !readonly && pos < file_len {
                log::warn!("truncating torn tail in meta/events.jsonl from {file_len} to {pos} bytes");
                let f = OpenOptions::new().write(true).open(&events_path)?;
                f.set_len(pos)?;
                f.sync_all()?;
            }
            st.events_offset = pos;
        }

        let ops_path = meta_dir.join("ops.jsonl");
        if ops_path.exists() {
            let file = fs::File::open(&ops_path)?;
            let md = file.metadata()?;
            st.ops_ino = crate::sys::file_identity_of(&file).map_or_else(|_| crate::sys::file_identity(&md).1, |(_, i)| i);
            let file_len = md.len();
            let mut reader = BufReader::new(file);
            let mut pos = 0u64;
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let n = reader.read_until(b'\n', &mut buf)?;
                if n == 0 {
                    break;
                }
                if !buf.ends_with(b"\n") {
                    break;
                }
                let trimmed = trim_ascii_whitespace(&buf);
                if !trimmed.is_empty() {
                    let Ok(op) = serde_json::from_slice::<OpRecord>(trimmed) else {
                        log::warn!("ignoring torn tail line in meta/ops.jsonl at offset {pos}");
                        break;
                    };
                    st.push_op(op);
                }
                pos += n as u64;
            }
            if !readonly && pos < file_len {
                log::warn!("truncating torn tail in meta/ops.jsonl from {file_len} to {pos} bytes");
                let f = OpenOptions::new().write(true).open(&ops_path)?;
                f.set_len(pos)?;
                f.sync_all()?;
            }
            st.ops_offset = pos;
        }

        Ok(MetaStore {
            repo_dir: repo_dir.to_path_buf(),
            meta_dir,
            readonly,
            state: RwLock::new(st),
        })
    }

    /// Incrementally loads newly appended events/ops written by the primary givd on shared storage.
    /// Automatically detects checkpoint-compacted `events.jsonl` / `ops.jsonl` (inode change or file shrink) and reloads cleanly.
    pub fn refresh(&self) -> io::Result<usize> {
        use std::io::Seek;
        let mut st = self.state.write().unwrap();
        let mut loaded = 0usize;
        let events_path = self.meta_dir.join("events.jsonl");
        if events_path.exists() {
            let mut file = fs::File::open(&events_path)?;
            let md = file.metadata()?;
            let cur_ino = crate::sys::file_identity_of(&file).map_or_else(|_| crate::sys::file_identity(&md).1, |(_, i)| i);
            let len = md.len();
            let replaced = (st.events_ino != 0 && cur_ino != st.events_ino) || len < st.events_offset;
            if replaced {
                st.refs.clear();
                st.main_rev = 0;
                st.rev_to_oid.clear();
                st.snapshots.clear();
                st.changes.clear();
                st.stashes.clear();
                st.obs_by_tree.clear();
                st.events_offset = 0;
                st.events_ino = cur_ino;
            } else if st.events_ino == 0 {
                st.events_ino = cur_ino;
            }
            if len > st.events_offset {
                file.seek(io::SeekFrom::Start(st.events_offset))?;
                let mut reader = BufReader::new(file);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    let n = reader.read_until(b'\n', &mut buf)?;
                    if n == 0 || !buf.ends_with(b"\n") {
                        break;
                    }
                    let trimmed = trim_ascii_whitespace(&buf);
                    if !trimmed.is_empty() {
                        if let Ok(ev) = serde_json::from_slice::<MetaEvent>(trimmed) {
                            apply_event(&mut st, ev);
                            loaded += 1;
                        } else {
                            break;
                        }
                    }
                    st.events_offset += n as u64;
                }
            }
        }
        let ops_path = self.meta_dir.join("ops.jsonl");
        if ops_path.exists() {
            let mut file = fs::File::open(&ops_path)?;
            let md = file.metadata()?;
            let cur_ino = crate::sys::file_identity_of(&file).map_or_else(|_| crate::sys::file_identity(&md).1, |(_, i)| i);
            let len = md.len();
            let replaced = (st.ops_ino != 0 && cur_ino != st.ops_ino) || len < st.ops_offset;
            if replaced {
                st.ops.clear();
                st.ops_offset = 0;
                st.ops_ino = cur_ino;
            } else if st.ops_ino == 0 {
                st.ops_ino = cur_ino;
            }
            if len > st.ops_offset {
                file.seek(io::SeekFrom::Start(st.ops_offset))?;
                let mut reader = BufReader::new(file);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    let n = reader.read_until(b'\n', &mut buf)?;
                    if n == 0 || !buf.ends_with(b"\n") {
                        break;
                    }
                    let trimmed = trim_ascii_whitespace(&buf);
                    if !trimmed.is_empty() {
                        if let Ok(op) = serde_json::from_slice::<OpRecord>(trimmed) {
                            st.push_op(op);
                        } else {
                            break;
                        }
                    }
                    st.ops_offset += n as u64;
                }
            }
        }
        Ok(loaded)
    }

    /// Collects all root commit/tree/blob OIDs referenced by refs, open changes, snapshots, and optional
    /// extra live roots (for compaction GC). Propagates read errors so GC aborts rather than dropping live subtrees.
    pub fn reachable_slab_oids(
        &self,
        store: &crate::store::ObjectStore,
    ) -> io::Result<HashSet<Oid>> {
        self.reachable_slab_oids_with_extras(store, &[], &[])
    }

    pub fn reachable_slab_oids_with_extras(
        &self,
        store: &crate::store::ObjectStore,
        extra_commits: &[Oid],
        extra_trees: &[Oid],
    ) -> io::Result<HashSet<Oid>> {
        let mut keep = HashSet::new();
        let mut obj_q = VecDeque::new();
        let mut tree_q = VecDeque::new();
        for &cid in extra_commits {
            if store.has_in_slab(&cid) {
                obj_q.push_back(cid);
            }
        }
        for &tid in extra_trees {
            if store.has_in_slab(&tid) {
                tree_q.push_back(tid);
            }
        }
        {
            let st = self.state.read().unwrap();
            for &oid in st.refs.values().chain(st.rev_to_oid.values()) {
                if store.has_in_slab(&oid) {
                    obj_q.push_back(oid);
                }
            }
            for ch in st.changes.values() {
                if let Some(oid) = ch.landed_oid {
                    if store.has_in_slab(&oid) {
                        obj_q.push_back(oid);
                    }
                }
                // Only Open changes pin their draft revisions; Landed/Abandoned revisions are GC-eligible
                // (landed commits remain reachable via `landed_oid` / refs / `rev_to_oid`).
                if ch.status == ChangeStatus::Open {
                    for r in &ch.revisions {
                        if store.has_in_slab(&r.commit_oid) {
                            obj_q.push_back(r.commit_oid);
                        }
                        if store.has_in_slab(&r.tree_oid) {
                            tree_q.push_back(r.tree_oid);
                        }
                    }
                }
            }
            for s in st.snapshots.values() {
                if store.has_in_slab(&s.base_commit) {
                    obj_q.push_back(s.base_commit);
                }
                if store.has_in_slab(&s.base_tree) {
                    tree_q.push_back(s.base_tree);
                }
                if let Some(t) = s.tree_oid {
                    if store.has_in_slab(&t) {
                        tree_q.push_back(t);
                    }
                }
                for d in &s.changes {
                    if let SnapshotDelta::Set { oid, .. } = d {
                        if store.has_in_slab(oid) {
                            keep.insert(*oid);
                        }
                    }
                }
            }
        }
        while let Some(oid) = obj_q.pop_front() {
            if !keep.insert(oid) {
                continue;
            }
            let (kind, _) = store.object_header(&oid)?;
            match kind {
                ObjKind::Commit => {
                    let c = store.read_commit(&oid)?;
                    if store.has_in_slab(&c.tree) {
                        tree_q.push_back(c.tree);
                    }
                    for p in c.parents {
                        if store.has_in_slab(&p) && !keep.contains(&p) {
                            obj_q.push_back(p);
                        }
                    }
                }
                ObjKind::Tag => {
                    if let Some(target) = store.read_tag_target(&oid)? {
                        if store.has_in_slab(&target) && !keep.contains(&target) {
                            obj_q.push_back(target);
                        }
                    }
                }
                ObjKind::Tree => {
                    keep.remove(&oid);
                    tree_q.push_back(oid);
                }
                ObjKind::Blob => {}
            }
        }
        while let Some(tid) = tree_q.pop_front() {
            if !keep.insert(tid) {
                continue;
            }
            for (kind, child_oid) in store.read_raw_tree_entries(&tid)? {
                if kind == crate::store::EntryKind::Dir {
                    if store.has_in_slab(&child_oid) && !keep.contains(&child_oid) {
                        tree_q.push_back(child_oid);
                    }
                } else if store.has_in_slab(&child_oid) {
                    keep.insert(child_oid);
                }
            }
        }
        Ok(keep)
    }

    pub fn config(&self) -> RepoConfig {
        self.state.read().unwrap().config.clone()
    }

    pub fn get_ref(&self, name: &str) -> Option<Oid> {
        self.state.read().unwrap().refs.get(name).copied()
    }

    pub fn default_ref(&self) -> String {
        self.state.read().unwrap().config.default_ref.clone()
    }

    pub fn main_oid(&self) -> Option<Oid> {
        let st = self.state.read().unwrap();
        st.refs.get(&st.config.default_ref).copied()
    }

    pub fn main_rev(&self) -> u64 {
        self.state.read().unwrap().main_rev
    }

    pub fn list_refs(&self) -> BTreeMap<String, Oid> {
        self.state.read().unwrap().refs.clone()
    }

    /// Resolves `@<rev>`, ref name, `main`, `change_id`, or `snapshot_id`.
    pub fn resolve_named(&self, spec: &str) -> Option<Oid> {
        let st = self.state.read().unwrap();
        if let Some(num) = spec.strip_prefix('@').and_then(|s| s.parse::<u64>().ok()) {
            return st.rev_to_oid.get(&num).copied();
        }
        if let Some(oid) = st.refs.get(spec) {
            return Some(*oid);
        }
        let full_head = format!("refs/heads/{spec}");
        if let Some(oid) = st.refs.get(&full_head) {
            return Some(*oid);
        }
        let full_tag = format!("refs/tags/{spec}");
        if let Some(oid) = st.refs.get(&full_tag) {
            return Some(*oid);
        }
        if let Some(ch) = st.changes.get(spec) {
            return ch.landed_oid.or_else(|| ch.latest().map(|r| r.commit_oid));
        }
        None
    }

    /// Named revisions take precedence over hex IDs. Preserve lookup errors,
    /// including ambiguous abbreviations, for the caller's diagnostic.
    pub fn resolve_named_or_oid(&self, store: &crate::store::ObjectStore, spec: &str) -> io::Result<Option<Oid>> {
        match self.resolve_named(spec) {
            Some(oid) => Ok(Some(oid)),
            None => store.resolve_oid_prefix(spec),
        }
    }

    pub fn set_ref_cas(
        &self,
        name: &str,
        expected: Option<Oid>,
        new_oid: Oid,
        actor: &str,
        kind: &str,
        details: serde_json::Value,
    ) -> io::Result<(u64, u64)> {
        self.publish_ref(name, expected.map(Some), new_oid, actor, kind, details, Vec::new())
    }

    pub fn create_ref(&self, name: &str, oid: Oid, actor: &str, details: serde_json::Value) -> io::Result<(u64, u64)> {
        self.publish_ref(name, Some(None), oid, actor, "ref_create", details, Vec::new())
    }

    // None permits an unconditional admin update. Some(None) requires an absent ref.
    #[allow(clippy::too_many_arguments)]
    fn publish_ref(
        &self,
        name: &str,
        expected: Option<Option<Oid>>,
        new_oid: Oid,
        actor: &str,
        kind: &str,
        details: serde_json::Value,
        mut events: Vec<MetaEvent>,
    ) -> io::Result<(u64, u64)> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let current = st.refs.get(name).copied();
        if let Some(exp) = expected {
            if current != exp {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("ref {name} CAS mismatch: expected {exp:?}, actual {current:?}; inspect the ref before retrying"),
                ));
            }
        }
        let is_default = name == st.config.default_ref;
        let next_rev = if is_default {
            st.main_rev + 1
        } else {
            st.main_rev
        };
        let ev = MetaEvent::SetRef {
            name: name.to_string(),
            oid: new_oid,
            main_rev: if is_default { Some(next_rev) } else { None },
        };
        // The ref must never become visible before its change and snapshot.
        events.push(ev);
        self.append_events_batch_locked(&mut st, events)?;
        Ok(self.log_ref_update(&mut st, name, current, new_oid, actor, kind, details))
    }

    pub fn rename_ref(&self, old: &str, new: &str, force: bool, actor: &str) -> io::Result<Oid> {
        if self.readonly {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "meta store is read-only",
            ));
        }
        let mut st = self.state.write().unwrap();
        let oid = st
            .refs
            .get(old)
            .copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("ref `{old}` not found")))?;
        if old == new {
            return Ok(oid);
        }
        let current = st.refs.get(new).copied();
        if !force && current.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("ref `{new}` already exists"),
            ));
        }
        // Validate both names and publish the destination before removing the source under one lock.
        let main_rev = (new == st.config.default_ref).then(|| st.main_rev + 1);
        self.append_events_batch_locked(
            &mut st,
            vec![
                MetaEvent::SetRef {
                    name: new.to_owned(),
                    oid,
                    main_rev,
                },
                MetaEvent::DeleteRef { name: old.to_owned() },
            ],
        )?;
        self.log_ref_update(
            &mut st,
            new,
            current,
            oid,
            actor,
            "ref_rename",
            serde_json::json!({"from":old}),
        );
        self.log_ref_delete(&mut st, old, oid, actor);
        Ok(oid)
    }

    #[allow(clippy::too_many_arguments)]
    fn log_ref_update(
        &self,
        st: &mut State,
        name: &str,
        current: Option<Oid>,
        new_oid: Oid,
        actor: &str,
        kind: &str,
        details: serde_json::Value,
    ) -> (u64, u64) {
        let op_id = st.last_op_id + 1;
        let op = OpRecord {
            op_id,
            ts: now_unix(),
            kind: kind.to_string(),
            actor: actor.to_string(),
            ref_name: Some(name.to_string()),
            before_oid: current,
            after_oid: Some(new_oid),
            main_rev: st.main_rev,
            details,
        };
        match append_jsonl(&self.meta_dir.join("ops.jsonl"), &op) {
            Ok(n) => {
                st.ops_offset += n;
                st.push_op(op);
            }
            Err(e) => {
                log::warn!("set_ref_cas({name}) committed but failed to append ops.jsonl: {e}");
                st.push_op(op);
            }
        }
        (op_id, st.main_rev)
    }

    /// Atomically imports many refs (e.g. `refs/tags/*`) in a single buffered append + single `sync_data()`,
    /// avoiding O(N) fsync overhead during repository onboarding.
    pub fn set_refs_batch(&self, refs: &[(String, Oid)]) -> io::Result<usize> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        if refs.is_empty() {
            return Ok(0);
        }
        let mut st = self.state.write().unwrap();
        let mut buf = String::new();
        let mut applied = Vec::new();
        for (name, oid) in refs {
            if st.refs.get(name) == Some(oid) {
                continue;
            }
            let ev = MetaEvent::SetRef {
                name: name.clone(),
                oid: *oid,
                main_rev: None,
            };
            buf.push_str(&serde_json::to_string(&ev).map_err(io::Error::other)?);
            buf.push('\n');
            applied.push(ev);
        }
        if applied.is_empty() {
            return Ok(0);
        }
        let events_path = self.meta_dir.join("events.jsonl");
        let mut file = OpenOptions::new().create(true).append(true).open(&events_path)?;
        let orig_len = file.metadata().map_or(0, |m| m.len());
        let bytes = buf.as_bytes();
        if let Err(e) = file.write_all(bytes) {
            let _ = file.set_len(orig_len);
            return Err(e);
        }
        file.sync_data()?;
        st.events_offset += bytes.len() as u64;
        let count = applied.len();
        for ev in applied {
            apply_event(&mut st, ev);
        }
        Ok(count)
    }

    pub fn record_op(
        &self,
        kind: &str,
        actor: &str,
        ref_name: Option<String>,
        before_oid: Option<Oid>,
        after_oid: Option<Oid>,
        details: serde_json::Value,
    ) -> io::Result<u64> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let op_id = st.last_op_id + 1;
        let op = OpRecord {
            op_id,
            ts: now_unix(),
            kind: kind.to_string(),
            actor: actor.to_string(),
            ref_name,
            before_oid,
            after_oid,
            main_rev: st.main_rev,
            details,
        };
        st.ops_offset += append_jsonl(&self.meta_dir.join("ops.jsonl"), &op)?;
        st.push_op(op);
        Ok(op_id)
    }

    pub fn assign_snapshot_id(snap: &mut Snapshot) {
        if !snap.id.is_empty() {
            return;
        }
        let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut seeds: Vec<Vec<u8>> = vec![
            snap.base_commit.as_bytes().to_vec(),
            snap.workspace.as_bytes().to_vec(),
            snap.created_at.to_le_bytes().to_vec(),
            nanos.to_le_bytes().to_vec(),
            seq.to_le_bytes().to_vec(),
            process_nonce().to_le_bytes().to_vec(),
        ];
        if let Some(ref lbl) = snap.label {
            seeds.push(lbl.as_bytes().to_vec());
        }
        if let Some(t) = snap.tree_oid {
            seeds.push(t.as_bytes().to_vec());
        }
        for ch in &snap.changes {
            seeds.push(serde_json::to_vec(ch).unwrap_or_default());
        }
        let refs: Vec<&[u8]> = seeds.iter().map(Vec::as_slice).collect();
        snap.id = make_id("snap", &refs);
    }

    fn append_events_batch_locked(&self, st: &mut State, events: Vec<MetaEvent>) -> io::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut buf = String::with_capacity(events.len() * 256);
        for ev in &events {
            buf.push_str(&serde_json::to_string(ev).map_err(io::Error::other)?);
            buf.push('\n');
        }
        let events_path = self.meta_dir.join("events.jsonl");
        let mut file = OpenOptions::new().create(true).append(true).open(&events_path)?;
        let orig_len = file.metadata()?.len();
        let bytes = buf.as_bytes();
        if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_data()) {
            if let Err(rollback) = file.set_len(orig_len).and_then(|_| file.sync_data()) {
                return Err(io::Error::other(format!(
                    "metadata write failed: {e}; rollback failed: {rollback}. Publication uncertain, inspect history before retrying"
                )));
            }
            return Err(e);
        }
        st.events_offset += bytes.len() as u64;
        for ev in events {
            apply_event(st, ev);
        }
        Ok(())
    }

    pub fn put_snapshot(&self, mut snap: Snapshot) -> io::Result<Snapshot> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        Self::assign_snapshot_id(&mut snap);
        let mut st = self.state.write().unwrap();
        let ev = MetaEvent::PutSnapshot { snapshot: snap.clone() };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        Ok(snap)
    }

    /// Atomically persists an optional commit `Snapshot` and `Change` revision in a single
    /// `events.jsonl` write + single `sync_data()`, avoiding back-to-back fsyncs on commit.
    pub fn commit_snapshot_and_change(
        &self,
        snap: Option<Snapshot>,
        change: Change,
        target: Option<(&str, Oid)>,
        amend: bool,
    ) -> io::Result<()> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut events = Vec::with_capacity(3);
        if let Some(mut snapshot) = snap {
            Self::assign_snapshot_id(&mut snapshot);
            events.push(MetaEvent::PutSnapshot { snapshot });
        }
        if let Some((name, base)) = target {
            let oid = change
                .latest()
                .ok_or_else(|| io::Error::other("missing revision"))?
                .commit_oid;
            let actor = change.workspace.clone().unwrap_or_default();
            let details = serde_json::json!({ "change_id": change.id, "workspace": actor });
            events.push(MetaEvent::UpsertChange { change });
            self.publish_ref(
                name,
                Some(Some(base)),
                oid,
                &actor,
                if amend { "amend" } else { "commit" },
                details,
                events,
            )?;
            Ok(())
        } else {
            events.push(MetaEvent::UpsertChange { change });
            self.append_events_batch_locked(&mut self.state.write().unwrap(), events)
        }
    }

    pub fn set_snapshot_tree(&self, id: &str, tree_oid: Oid) -> io::Result<()> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let ev = MetaEvent::SetSnapshotTree {
            id: id.to_string(),
            tree_oid,
        };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        Ok(())
    }

    pub fn get_snapshot(&self, id: &str) -> Option<Snapshot> {
        self.state.read().unwrap().snapshots.get(id).cloned()
    }

    pub fn list_snapshots(&self) -> Vec<Snapshot> {
        let st = self.state.read().unwrap();
        let mut v: Vec<Snapshot> = st.snapshots.values().cloned().collect();
        v.sort_by_key(|s| {
            let seq = st.snapshot_seq.get(&s.id).copied().unwrap_or(0);
            std::cmp::Reverse((s.created_at, seq))
        });
        v
    }

    pub fn upsert_change(&self, change: Change) -> io::Result<Change> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let ev = MetaEvent::UpsertChange {
            change: change.clone(),
        };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        Ok(change)
    }

    /// Atomically upserts multiple `Change` records in one `events.jsonl` write + one `sync_data()`.
    pub fn upsert_changes_batch(&self, changes: Vec<Change>) -> io::Result<()> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        if changes.is_empty() {
            return Ok(());
        }
        let events: Vec<MetaEvent> = changes
            .into_iter()
            .map(|change| MetaEvent::UpsertChange { change })
            .collect();
        let mut st = self.state.write().unwrap();
        self.append_events_batch_locked(&mut st, events)
    }

    /// Marks any Open changes belonging to `workspace` as `status` (e.g. `Abandoned` when a workspace
    /// is removed after landing/abandonment so its draft revisions and snapshots become GC-eligible).
    pub fn close_workspace_changes(&self, workspace: &str, status: ChangeStatus) -> io::Result<usize> {
        if self.readonly {
            return Ok(0);
        }
        let mut st = self.state.write().unwrap();
        let to_close: Vec<Change> = st
            .changes
            .values()
            .filter(|c| c.status == ChangeStatus::Open && c.workspace.as_deref() == Some(workspace))
            .cloned()
            .collect();
        let mut closed = 0usize;
        for mut ch in to_close {
            ch.status = status;
            let ev = MetaEvent::UpsertChange { change: ch };
            st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
            apply_event(&mut st, ev);
            closed += 1;
        }
        Ok(closed)
    }

    pub fn get_change(&self, id: &str) -> Option<Change> {
        self.state.read().unwrap().changes.get(id).cloned()
    }

    pub fn list_changes(&self, status: Option<ChangeStatus>) -> Vec<Change> {
        self.state
            .read()
            .unwrap()
            .changes
            .values()
            .filter(|c| status.is_none_or(|s| c.status == s))
            .cloned()
            .collect()
    }

    pub fn change_children(&self, parent_id: &str) -> Vec<Change> {
        self.state
            .read()
            .unwrap()
            .changes
            .values()
            .filter(|c| c.parent_change_id.as_deref() == Some(parent_id))
            .cloned()
            .collect()
    }

    pub fn has_change_ancestor(&self, start_id: &str, ancestor_id: &str) -> bool {
        let st = self.state.read().unwrap();
        let mut cur = Some(start_id.to_string());
        let mut seen = HashSet::new();
        while let Some(id) = cur {
            if id == ancestor_id {
                return true;
            }
            if !seen.insert(id.clone()) {
                break;
            }
            cur = st.changes.get(&id).and_then(|c| c.parent_change_id.clone());
        }
        false
    }

    pub fn obs_dir_for_tree(&self, tree_oid: &Oid) -> PathBuf {
        let hex = tree_oid.to_hex();
        self.meta_dir.join("obs").join(&hex[..2]).join(&hex)
    }

    pub fn obs_dir_for_inputs(&self, input_digest: &Oid) -> PathBuf {
        let hex = input_digest.to_hex();
        self.meta_dir.join("obs-input").join(&hex[..2]).join(&hex)
    }

    pub fn tap_traces_dir_for_target(&self, target: &str) -> PathBuf {
        let th = Oid::hash_git_object(ObjKind::Blob, target.as_bytes()).to_hex();
        self.meta_dir.join("tap-traces").join(&th[..2]).join(&th)
    }

    /// Atomically persists a Constructive Trace template under `meta/tap-traces/<aa>/<target_sha>/<digest>.json`.
    /// Lock-free and safe for concurrent multi-node TAP workers over 3FS/Weka.
    pub fn record_trace_template(&self, tmpl: &TraceTemplate) -> io::Result<()> {
        let dir = self.tap_traces_dir_for_target(&tmpl.target);
        fs::create_dir_all(&dir)?;
        let data = serde_json::to_vec_pretty(tmpl).map_err(io::Error::other)?;
        let final_path = dir.join(format!("{}.json", tmpl.trace_digest.to_hex()));
        let tmp_path = dir.join(format!("{}.tmp.{}", tmpl.trace_digest.to_hex(), tmp_suffix()));
        {
            let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp_path)?;
            f.write_all(&data)?;
            f.sync_all()?;
        }
        crate::sys::atomic_replace(&tmp_path, &final_path)?;
        sync_dir(&dir);
        Ok(())
    }

    /// Evaluates recent Constructive Trace templates for `target` against `tree_oid`.
    /// Returns the first matching cached `Observation` whose evaluated trace digest equals the
    /// template's recorded `trace_digest` (O(deps) per template, < 0.5 ms typical).
    pub fn lookup_constructive_cache(
        &self,
        store: &crate::store::ObjectStore,
        tree_oid: &Oid,
        target: &str,
        extra_fingerprint: Option<&str>,
        allow_failed: bool,
    ) -> io::Result<Option<(Observation, TraceTemplate)>> {
        let dir = self.tap_traces_dir_for_target(target);
        let Ok(rd) = fs::read_dir(&dir) else {
            return Ok(None);
        };
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let mt = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            files.push((mt, p));
        }
        files.sort_by(|a, b| b.0.cmp(&a.0));
        files.truncate(16);

        for (_, p) in files {
            let Ok(bytes) = fs::read(&p) else {
                continue;
            };
            let Ok(tmpl) = serde_json::from_slice::<TraceTemplate>(&bytes) else {
                continue;
            };
            if tmpl.target != target || tmpl.extra_fingerprint.as_deref() != extra_fingerprint {
                continue;
            }
            let eval = compute_trace_digest(
                store,
                tree_oid,
                target,
                extra_fingerprint,
                &tmpl.static_inputs,
                &tmpl.read_files,
                &tmpl.listed_dirs,
                &tmpl.missing_paths,
            )?;
            if eval == tmpl.trace_digest {
                let obs_list = self.query_observations_by_inputs(&eval, Some(target));
                if let Some(hit) = obs_list
                    .into_iter()
                    .rev()
                    .find(|o| allow_failed || o.status == "pass")
                {
                    return Ok(Some((hit, tmpl)));
                }
            }
        }
        Ok(None)
    }

    pub fn tap_discover_dir_for_spec(&self, discover_name: &str) -> PathBuf {
        let th = Oid::hash_git_object(ObjKind::Blob, discover_name.as_bytes()).to_hex();
        self.meta_dir.join("tap-discover").join(&th[..2]).join(&th)
    }

    /// Atomically persists a Constructive Trace discovery cache entry under
    /// `meta/tap-discover/<aa>/<name_sha>/<trace_digest>.json`.
    pub fn record_discover_cache(&self, entry: &DiscoverCacheEntry) -> io::Result<()> {
        let dir = self.tap_discover_dir_for_spec(&entry.discover_name);
        fs::create_dir_all(&dir)?;
        let data = serde_json::to_vec_pretty(entry).map_err(io::Error::other)?;
        let final_path = dir.join(format!("{}.json", entry.trace_digest.to_hex()));
        let tmp_path = dir.join(format!("{}.tmp.{}", entry.trace_digest.to_hex(), tmp_suffix()));
        {
            let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp_path)?;
            f.write_all(&data)?;
            f.sync_all()?;
        }
        crate::sys::atomic_replace(&tmp_path, &final_path)?;
        sync_dir(&dir);
        Ok(())
    }

    /// Evaluates recent Constructive Trace discovery entries against `tree_oid`, verifying that
    /// every recorded external artifact file still exists on disk with an identical content hash.
    pub fn lookup_discover_cache<F>(
        &self,
        store: &crate::store::ObjectStore,
        tree_oid: &Oid,
        discover_name: &str,
        extra_fingerprint: Option<&str>,
        mut hash_external: F,
    ) -> io::Result<Option<DiscoverCacheEntry>>
    where
        F: FnMut(&Path) -> io::Result<Option<String>>,
    {
        let dir = self.tap_discover_dir_for_spec(discover_name);
        let Ok(rd) = fs::read_dir(&dir) else {
            return Ok(None);
        };
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let mt = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            files.push((mt, p));
        }
        files.sort_by(|a, b| b.0.cmp(&a.0));
        files.truncate(8);

        let key_target = format!("discover:{discover_name}");
        for (_, p) in files {
            let Ok(bytes) = fs::read(&p) else {
                continue;
            };
            let Ok(entry) = serde_json::from_slice::<DiscoverCacheEntry>(&bytes) else {
                continue;
            };
            if entry.discover_name != discover_name || entry.extra_fingerprint.as_deref() != extra_fingerprint {
                continue;
            }
            let eval = compute_trace_digest(
                store,
                tree_oid,
                &key_target,
                extra_fingerprint,
                &entry.static_inputs,
                &entry.read_files,
                &entry.listed_dirs,
                &entry.missing_paths,
            )?;
            if eval != entry.trace_digest {
                continue;
            }
            let mut ext_ok = true;
            for (ext_path, expected_hash) in &entry.external_digests {
                match hash_external(Path::new(ext_path)) {
                    Ok(Some(actual)) if &actual == expected_hash => {}
                    _ => {
                        ext_ok = false;
                        break;
                    }
                }
            }
            if ext_ok {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    /// Writes an observation atomically as a per-record JSON file under `meta/obs/<aa>/<tree_oid>/<obs_id>.json`
    /// and (when `input_digest` is set) also under `meta/obs-input/<aa>/<input_digest>/<obs_id>.json`.
    /// Safe for lock-free concurrent writes from multiple remote nodes (HFAI / DSec) over 3FS/Weka without
    /// touching `events.jsonl` or growing in-memory caches unboundedly.
    pub fn record_observation(&self, mut obs: Observation) -> io::Result<Observation> {
        if obs.recorded_at_ms == 0 {
            obs.recorded_at_ms = now_unix_ms();
        }
        let data = serde_json::to_vec_pretty(&obs).map_err(io::Error::other)?;
        let write_into = |dir: &Path| -> io::Result<()> {
            fs::create_dir_all(dir)?;
            let final_path = dir.join(format!("{}.json", obs.id));
            let tmp_path = dir.join(format!("{}.tmp.{}", obs.id, tmp_suffix()));
            {
                let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp_path)?;
                f.write_all(&data)?;
                f.sync_all()?;
            }
            crate::sys::atomic_replace(&tmp_path, &final_path)?;
            sync_dir(dir);
            Ok(())
        };
        write_into(&self.obs_dir_for_tree(&obs.tree_oid))?;
        if let Some(ref digest) = obs.input_digest {
            write_into(&self.obs_dir_for_inputs(digest))?;
        }
        Ok(obs)
    }

    pub fn query_observations_by_inputs(&self, input_digest: &Oid, target: Option<&str>) -> Vec<Observation> {
        let mut by_id: BTreeMap<String, Observation> = BTreeMap::new();
        let dir = self.obs_dir_for_inputs(input_digest);
        if let Ok(entries) = fs::read_dir(&dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(bytes) = fs::read(&p) {
                    if let Ok(o) = serde_json::from_slice::<Observation>(&bytes) {
                        if o.input_digest == Some(*input_digest) && target.is_none_or(|t| o.target == t) {
                            by_id.insert(o.id.clone(), o);
                        }
                    }
                }
            }
        }
        let mut out: Vec<Observation> = by_id.into_values().collect();
        out.sort_by(|a, b| {
            a.recorded_at
                .cmp(&b.recorded_at)
                .then_with(|| a.recorded_at_ms.cmp(&b.recorded_at_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub fn query_observations(&self, tree_oid: &Oid, target: Option<&str>) -> Vec<Observation> {
        let mut by_id: BTreeMap<String, Observation> = BTreeMap::new();
        if let Some(list) = self.state.read().unwrap().obs_by_tree.get(tree_oid) {
            for o in list {
                if target.is_none_or(|t| o.target == t) {
                    by_id.insert(o.id.clone(), o.clone());
                }
            }
        }
        let dir = self.obs_dir_for_tree(tree_oid);
        if let Ok(entries) = fs::read_dir(&dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(bytes) = fs::read(&p) {
                    if let Ok(o) = serde_json::from_slice::<Observation>(&bytes) {
                        if o.tree_oid == *tree_oid && target.is_none_or(|t| o.target == t) {
                            by_id.insert(o.id.clone(), o);
                        }
                    }
                }
            }
        }
        let mut out: Vec<Observation> = by_id.into_values().collect();
        out.sort_by(|a, b| {
            a.recorded_at
                .cmp(&b.recorded_at)
                .then_with(|| a.recorded_at_ms.cmp(&b.recorded_at_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub fn set_last_exported(&self, oid: Oid) -> io::Result<()> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let ev = MetaEvent::SetExported { oid };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        if let Err(e) = write_atomic_json(&self.repo_dir.join("config.json"), &st.config) {
            log::warn!("set_last_exported committed to events.jsonl but failed to update config.json: {e}");
        }
        Ok(())
    }

    pub fn push_stash(&self, mut stash: StashEntry) -> io::Result<StashEntry> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        if stash.id.is_empty() {
            let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            stash.id = make_id(
                "stash",
                &[
                    stash.workspace.as_bytes(),
                    stash.snapshot_id.as_bytes(),
                    &nanos.to_le_bytes(),
                    &seq.to_le_bytes(),
                ],
            );
        }
        let mut st = self.state.write().unwrap();
        let ev = MetaEvent::PushStash { stash: stash.clone() };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        Ok(stash)
    }

    /// Lists stashes newest-first (`stash@{0}` is index 0).
    pub fn list_stashes(&self, workspace: Option<&str>) -> Vec<StashEntry> {
        let st = self.state.read().unwrap();
        st.stashes
            .iter()
            .rev()
            .filter(|s| workspace.is_none_or(|w| s.workspace == w))
            .cloned()
            .collect()
    }

    /// Resolves a stash by ID (`stash_...`), `stash@{N}`, or numeric index `N` (0 = newest).
    pub fn resolve_stash(&self, spec: Option<&str>, workspace: Option<&str>) -> Option<StashEntry> {
        let list = self.list_stashes(workspace);
        let Some(raw) = spec else {
            return list.into_iter().next();
        };
        if let Some(found) = list.iter().find(|s| s.id == raw) {
            return Some(found.clone());
        }
        let idx_str = raw
            .strip_prefix("stash@{")
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(raw);
        let idx = idx_str.parse::<usize>().ok()?;
        list.into_iter().nth(idx)
    }

    pub fn drop_stash(&self, id: &str) -> io::Result<bool> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        if !st.stashes.iter().any(|s| s.id == id) {
            return Ok(false);
        }
        let ev = MetaEvent::DropStash { id: id.to_string() };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        Ok(true)
    }

    pub fn op_log(&self, limit: usize) -> Vec<OpRecord> {
        let st = self.state.read().unwrap();
        st.ops.iter().rev().take(limit).cloned().collect()
    }

    pub fn undo_op(&self, op_id: Option<u64>, actor: &str) -> io::Result<OpRecord> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let target = {
            let st = self.state.read().unwrap();
            match op_id {
                Some(id) => st.ops.iter().find(|o| o.op_id == id).cloned(),
                None => st
                    .ops
                    .iter()
                    .rev()
                    .find(|o| o.ref_name.is_some() && o.before_oid.is_some())
                    .cloned(),
            }
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no undoable ref operation found"))?
        };
        let ref_name = target
            .ref_name
            .as_deref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "operation did not move a ref"))?;
        let before = target
            .before_oid
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "operation had no previous oid"))?;
        // For implicit "undo latest", use CAS on `target.after_oid` so concurrent ref updates aren't overwritten.
        let expected = if op_id.is_none() { target.after_oid } else { None };
        self.set_ref_cas(
            ref_name,
            expected,
            before,
            actor,
            "undo",
            serde_json::json!({ "undone_op_id": target.op_id }),
        )?;
        Ok(target)
    }

    /// Returns the number of snapshots currently eligible for pruning under `(max_snapshot_age_secs, keep_recent_snapshots)`.
    pub fn pruneable_snapshot_count(
        &self,
        max_snapshot_age_secs: Option<u64>,
        keep_recent_snapshots: Option<usize>,
    ) -> usize {
        if max_snapshot_age_secs.is_none() && keep_recent_snapshots.is_none() {
            return 0;
        }
        let st = self.state.read().unwrap();
        select_pruneable_snapshots(&st, max_snapshot_age_secs, keep_recent_snapshots).len()
    }

    /// Prunes expired snapshots (while pinning snapshots referenced by open changes and the newest
    /// `keep_recent_snapshots`) and atomically rewrites `meta/events.jsonl` as a deduplicated checkpoint.
    /// Also compacts `meta/ops.jsonl` if it has grown past `OPS_COMPACT_BYTES`.
    pub fn compact_meta(
        &self,
        max_snapshot_age_secs: Option<u64>,
        keep_recent_snapshots: Option<usize>,
    ) -> io::Result<MetaCompactReport> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let events_path = self.meta_dir.join("events.jsonl");
        let before_bytes = fs::metadata(&events_path).map_or(0, |m| m.len());
        let before_snapshots = st.snapshots.len();

        let mut pruned_snapshots = 0usize;
        if max_snapshot_age_secs.is_some() || keep_recent_snapshots.is_some() {
            let to_remove = select_pruneable_snapshots(&st, max_snapshot_age_secs, keep_recent_snapshots);
            for sid in to_remove {
                if st.snapshots.remove(&sid).is_some() {
                    pruned_snapshots += 1;
                }
            }
        }

        // Bound closed (Landed/Abandoned) changes so long-running multi-day workloads don't grow events.jsonl unboundedly.
        let closed_count = st
            .changes
            .values()
            .filter(|c| c.status != ChangeStatus::Open)
            .count();
        if closed_count > MAX_CLOSED_CHANGES {
            let mut closed: Vec<(String, i64)> = st
                .changes
                .values()
                .filter(|c| c.status != ChangeStatus::Open)
                .map(|c| {
                    let ts = c.latest().map_or(0, |r| r.created_at);
                    (c.id.clone(), ts)
                })
                .collect();
            closed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
            for (cid, _) in closed.into_iter().skip(MAX_CLOSED_CHANGES) {
                st.changes.remove(&cid);
            }
        }

        // Build canonical checkpoint events representing full live state.
        let mut out = String::new();
        let mut push_ev = |ev: &MetaEvent| -> io::Result<()> {
            let line = serde_json::to_string(ev).map_err(io::Error::other)?;
            out.push_str(&line);
            out.push('\n');
            Ok(())
        };

        let default_ref = st.config.default_ref.clone();
        let mut last_default_oid: Option<Oid> = None;
        for (&rev, &oid) in &st.rev_to_oid {
            push_ev(&MetaEvent::SetRef {
                name: default_ref.clone(),
                oid,
                main_rev: Some(rev),
            })?;
            last_default_oid = Some(oid);
        }
        // If `default_ref` was explicitly deleted, emit DeleteRef so checkpoint reload doesn't resurrect it!
        if last_default_oid.is_some() && !st.refs.contains_key(&default_ref) {
            push_ev(&MetaEvent::DeleteRef {
                name: default_ref.clone(),
            })?;
        }
        for (name, &oid) in &st.refs {
            if name == &default_ref && last_default_oid == Some(oid) {
                continue;
            }
            push_ev(&MetaEvent::SetRef {
                name: name.clone(),
                oid,
                main_rev: None,
            })?;
        }
        for ch in st.changes.values() {
            push_ev(&MetaEvent::UpsertChange { change: ch.clone() })?;
        }
        let mut snaps: Vec<&Snapshot> = st.snapshots.values().collect();
        snaps.sort_by(|a, b| {
            let sa = st.snapshot_seq.get(&a.id).copied().unwrap_or(0);
            let sb = st.snapshot_seq.get(&b.id).copied().unwrap_or(0);
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| sa.cmp(&sb))
                .then_with(|| a.id.cmp(&b.id))
        });
        for snap in snaps {
            push_ev(&MetaEvent::PutSnapshot { snapshot: snap.clone() })?;
        }
        for stash in &st.stashes {
            push_ev(&MetaEvent::PushStash { stash: stash.clone() })?;
        }
        for list in st.obs_by_tree.values() {
            for obs in list {
                let file_path = self.obs_dir_for_tree(&obs.tree_oid).join(format!("{}.json", obs.id));
                if !file_path.exists() {
                    push_ev(&MetaEvent::RecordObs { obs: obs.clone() })?;
                }
            }
        }
        if let Some(oid) = st.config.last_exported_oid {
            push_ev(&MetaEvent::SetExported { oid })?;
        }

        let tmp = self.meta_dir.join(format!("events.jsonl.tmp.{}", tmp_suffix()));
        {
            let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp)?;
            f.write_all(out.as_bytes())?;
            f.sync_all()?;
        }
        crate::sys::atomic_replace(&tmp, &events_path)?;
        sync_dir(&self.meta_dir);
        let md = fs::metadata(&events_path)?;
        st.events_offset = md.len();
        st.events_ino = fs::File::open(&events_path)
            .and_then(|f| crate::sys::file_identity_of(&f))
            .map_or_else(|_| crate::sys::file_identity(&md).1, |(_, i)| i);

        // Compact `ops.jsonl` if it has grown past `OPS_COMPACT_BYTES`, keeping the recent in-memory ring.
        let ops_path = self.meta_dir.join("ops.jsonl");
        let ops_len = fs::metadata(&ops_path).map_or(0, |m| m.len());
        if ops_len >= OPS_COMPACT_BYTES {
            let mut ops_out = String::new();
            for op in &st.ops {
                if let Ok(line) = serde_json::to_string(op) {
                    ops_out.push_str(&line);
                    ops_out.push('\n');
                }
            }
            let ops_tmp = self.meta_dir.join(format!("ops.jsonl.tmp.{}", tmp_suffix()));
            if let Ok(mut f) = OpenOptions::new().create(true).write(true).truncate(true).open(&ops_tmp) {
                if f.write_all(ops_out.as_bytes()).is_ok()
                    && f.sync_all().is_ok()
                    && crate::sys::atomic_replace(&ops_tmp, &ops_path).is_ok()
                {
                    sync_dir(&self.meta_dir);
                    if let Ok(omd) = fs::metadata(&ops_path) {
                        st.ops_offset = omd.len();
                        st.ops_ino = fs::File::open(&ops_path)
                            .and_then(|f| crate::sys::file_identity_of(&f))
                            .map_or_else(|_| crate::sys::file_identity(&omd).1, |(_, i)| i);
                    }
                } else {
                    let _ = fs::remove_file(&ops_tmp);
                }
            }
        }

        let after_snapshots = st.snapshots.len();
        Ok(MetaCompactReport {
            before_bytes,
            after_bytes: md.len(),
            before_snapshots,
            after_snapshots,
            pruned_snapshots,
        })
    }

    pub fn delete_ref(&self, name: &str, actor: &str) -> io::Result<bool> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let Some(prev) = st.refs.get(name).copied() else {
            return Ok(false);
        };
        let ev = MetaEvent::DeleteRef { name: name.to_string() };
        self.append_events_batch_locked(&mut st, vec![ev])?;
        self.log_ref_delete(&mut st, name, prev, actor);
        Ok(true)
    }

    fn log_ref_delete(&self, st: &mut State, name: &str, prev: Oid, actor: &str) {
        let op_id = st.last_op_id + 1;
        let op = OpRecord {
            op_id,
            ts: now_unix(),
            kind: "delete_ref".to_string(),
            actor: actor.to_string(),
            ref_name: Some(name.to_string()),
            before_oid: Some(prev),
            after_oid: None,
            main_rev: st.main_rev,
            details: serde_json::json!({}),
        };
        match append_jsonl(&self.meta_dir.join("ops.jsonl"), &op) {
            Ok(n) => {
                st.ops_offset += n;
                st.push_op(op);
            }
            Err(e) => {
                log::warn!("delete_ref({name}) committed but failed to append ops.jsonl: {e}");
                st.push_op(op);
            }
        }
    }

    pub fn events_file_bytes(&self) -> u64 {
        fs::metadata(self.meta_dir.join("events.jsonl")).map_or(0, |m| m.len())
    }

    #[allow(dead_code)]
    pub fn snapshot_count(&self) -> usize {
        self.state.read().unwrap().snapshots.len()
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let st = self.state.read().unwrap();
        (st.refs.len(), st.changes.len(), st.snapshots.len(), st.ops.len())
    }
}

fn select_pruneable_snapshots(
    st: &State,
    max_snapshot_age_secs: Option<u64>,
    keep_recent_snapshots: Option<usize>,
) -> Vec<String> {
    let mut pinned: HashSet<String> = HashSet::new();
    for ch in st.changes.values() {
        if ch.status == ChangeStatus::Open {
            for r in &ch.revisions {
                if let Some(ref sid) = r.snapshot_id {
                    pinned.insert(sid.clone());
                }
            }
        }
    }
    for s in &st.stashes {
        pinned.insert(s.snapshot_id.clone());
        pinned.extend(s.index_snapshot_id.iter().cloned());
    }
    let mut ranked: Vec<(String, i64)> = st
        .snapshots
        .values()
        .map(|s| (s.id.clone(), s.created_at))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let keep_top = keep_recent_snapshots.unwrap_or(0);
    for (sid, _) in ranked.iter().take(keep_top) {
        pinned.insert(sid.clone());
    }
    let now = now_unix();
    ranked
        .into_iter()
        .filter_map(|(sid, created_at)| {
            if pinned.contains(&sid) {
                return None;
            }
            match max_snapshot_age_secs {
                Some(max_age) => {
                    if now.saturating_sub(created_at) >= max_age as i64 {
                        Some(sid)
                    } else {
                        None
                    }
                }
                None => Some(sid),
            }
        })
        .collect()
}

fn apply_event(st: &mut State, ev: MetaEvent) {
    match ev {
        MetaEvent::SetRef { name, oid, main_rev } => {
            st.refs.insert(name, oid);
            if let Some(rev) = main_rev {
                st.main_rev = st.main_rev.max(rev);
                st.rev_to_oid.insert(rev, oid);
            }
        }
        MetaEvent::DeleteRef { name } => {
            st.refs.remove(&name);
        }
        MetaEvent::PutSnapshot { snapshot } => {
            st.next_snapshot_seq += 1;
            st.snapshot_seq
                .insert(snapshot.id.clone(), st.next_snapshot_seq);
            st.snapshots.insert(snapshot.id.clone(), snapshot);
        }
        MetaEvent::SetSnapshotTree { id, tree_oid } => {
            if let Some(s) = st.snapshots.get_mut(&id) {
                s.tree_oid = Some(tree_oid);
            }
        }
        MetaEvent::UpsertChange { change } => {
            st.changes.insert(change.id.clone(), change);
        }
        MetaEvent::PushStash { stash } => {
            st.stashes.retain(|s| s.id != stash.id);
            st.stashes.push(stash);
        }
        MetaEvent::DropStash { id } => {
            st.stashes.retain(|s| s.id != id);
        }
        MetaEvent::RecordObs { obs } => {
            st.obs_by_tree.entry(obs.tree_oid).or_default().push(obs);
        }
        MetaEvent::SetExported { oid } => {
            st.config.last_exported_oid = Some(oid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_rejects_stale_and_deleted_refs_without_publishing_a_revision() {
        let tmp = std::env::temp_dir().join(format!("giv-publish-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let meta = MetaStore::init(&tmp, RepoConfig::default()).unwrap();
        let tr = "refs/heads/main";
        let a = Oid([1; 20]);
        let b = Oid([2; 20]);
        meta.create_ref(tr, a, "test", serde_json::json!({})).unwrap();
        assert!(meta.create_ref(tr, b, "test", serde_json::json!({})).is_err());
        let publish = |base, new, id: &str| {
            let change = Change {
                id: id.to_owned(),
                status: ChangeStatus::Open,
                workspace: Some("writer".into()),
                parent_change_id: None,
                landed_oid: None,
                landed_rev: None,
                revisions: vec![ChangeRevision {
                    rev: 1,
                    base_commit: base,
                    commit_oid: new,
                    tree_oid: new,
                    snapshot_id: None,
                    changed_paths: vec![],
                    message: "test".into(),
                    author: "tester".into(),
                    created_at: now_unix(),
                }],
            };
            meta.commit_snapshot_and_change(None, change, Some((tr, base)), false)
        };
        publish(a, b, "winner").unwrap();
        assert!(publish(a, a, "stale").is_err());
        assert_eq!(meta.get_ref(tr), Some(b));
        assert!(meta.delete_ref(tr, "test").unwrap());
        assert!(publish(b, a, "deleted").is_err());
        let restored = MetaStore::open(&tmp).unwrap();
        assert_eq!(restored.get_ref(tr), None);
        assert!(restored.get_change("winner").is_some());
        assert!(restored.get_change("stale").is_none());
        assert!(restored.get_change("deleted").is_none());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn meta_refresh_tails_without_duplicating_self_writes() {
        let tmp = std::env::temp_dir().join(format!("giv-meta-refresh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let primary = MetaStore::init(&tmp, RepoConfig::default()).unwrap();
        let ro = MetaStore::open(&tmp).unwrap();

        let oid1 = Oid::from_hex("1111111111111111111111111111111111111111").unwrap();
        primary
            .set_ref_cas("refs/heads/main", None, oid1, "tester", "init", serde_json::json!({}))
            .unwrap();

        // Calling refresh on primary must NOT duplicate its own ops/events.
        assert_eq!(primary.refresh().unwrap(), 0);
        assert_eq!(primary.counts().3, 1);

        // Readonly peer discovers the new event and op incrementally.
        assert!(ro.main_oid().is_none());
        assert_eq!(ro.refresh().unwrap(), 1);
        assert_eq!(ro.main_oid(), Some(oid1));
        assert_eq!(ro.counts().3, 1);
        assert_eq!(ro.refresh().unwrap(), 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn atomic_obs_visible_across_independent_readers() {
        let dir = std::env::temp_dir().join(format!("giv-obs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let primary = MetaStore::init(&dir, RepoConfig::default()).unwrap();
        let remote = MetaStore::open(&dir).unwrap();

        let tree = Oid::hash_git_object(crate::oid::ObjKind::Tree, b"");
        let obs = Observation {
            id: make_id("obs", &[tree.as_bytes(), b"unit", &1234i64.to_le_bytes()]),
            tree_oid: tree,
            input_digest: None,
            input_paths: Vec::new(),
            snapshot_id: Some("snap_test123".into()),
            change_id: None,
            target: "unit-tests".into(),
            status: "pass".into(),
            duration_ms: 321,
            recorded_at: 1234,
            recorded_at_ms: 1_234_000,
            meta: serde_json::json!({ "host": "hfai-node-07", "exit_code": 0 }),
        };
        remote.record_observation(obs.clone()).unwrap();

        // Primary sees the remote observation immediately without calling refresh() or touching events.jsonl.
        let found = primary.query_observations(&tree, Some("unit-tests"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, obs.id);
        assert_eq!(found[0].status, "pass");
        assert!(primary.query_observations(&tree, Some("other")).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_checkpoint_prunes_snapshots_and_readonly_peer_refreshes() {
        let dir = std::env::temp_dir().join(format!("giv-meta-ckpt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let primary = MetaStore::init(&dir, RepoConfig::default()).unwrap();
        let ro = MetaStore::open(&dir).unwrap();

        let oid1 = Oid::from_hex("1111111111111111111111111111111111111111").unwrap();
        let oid2 = Oid::from_hex("2222222222222222222222222222222222222222").unwrap();
        primary
            .set_ref_cas("refs/heads/main", None, oid1, "t", "init", serde_json::json!({}))
            .unwrap();
        primary
            .set_ref_cas("refs/heads/main", Some(oid1), oid2, "t", "land", serde_json::json!({}))
            .unwrap();

        let now = now_unix();
        let mk_snap = |id: &str, created_at: i64| Snapshot {
            id: id.into(),
            base_commit: oid2,
            base_tree: oid2,
            tree_oid: Some(oid2),
            changes: vec![],
            workspace: "w1".into(),
            label: None,
            created_at,
        };
        primary.put_snapshot(mk_snap("snap_old_unpinned", now - 7200)).unwrap();
        primary.put_snapshot(mk_snap("snap_old_pinned", now - 7200)).unwrap();
        primary.put_snapshot(mk_snap("snap_recent", now - 10)).unwrap();
        // Pin `snap_old_pinned` via an Open change, and also update it twice to create redundant JSONL lines.
        let mut ch = Change {
            id: "chg_open1".into(),
            status: ChangeStatus::Open,
            workspace: Some("w1".into()),
            parent_change_id: None,
            landed_oid: None,
            landed_rev: None,
            revisions: vec![ChangeRevision {
                rev: 1,
                base_commit: oid2,
                commit_oid: oid2,
                tree_oid: oid2,
                snapshot_id: Some("snap_old_pinned".into()),
                changed_paths: vec![],
                message: "v1".into(),
                author: "a".into(),
                created_at: now - 7200,
            }],
        };
        primary.upsert_change(ch.clone()).unwrap();
        ch.revisions[0].message = "v2".into();
        primary.upsert_change(ch).unwrap();

        // Sync readonly peer BEFORE compaction.
        ro.refresh().unwrap();
        assert_eq!(ro.list_snapshots().len(), 3);

        // Compact meta: prune snapshots older than 3600s, keeping at least 1 newest + pinned.
        let rep = primary.compact_meta(Some(3600), Some(1)).unwrap();
        assert_eq!(rep.before_snapshots, 3);
        assert_eq!(rep.pruned_snapshots, 1);
        assert_eq!(rep.after_snapshots, 2);
        assert!(rep.after_bytes < rep.before_bytes);
        assert!(primary.get_snapshot("snap_old_unpinned").is_none());
        assert!(primary.get_snapshot("snap_old_pinned").is_some());
        assert!(primary.get_snapshot("snap_recent").is_some());
        assert_eq!(primary.resolve_named("@1"), Some(oid1));
        assert_eq!(primary.resolve_named("@2"), Some(oid2));

        // Readonly peer detects checkpoint inode/size replacement and reloads cleanly!
        ro.refresh().unwrap();
        assert_eq!(ro.list_snapshots().len(), 2);
        assert!(ro.get_snapshot("snap_old_unpinned").is_none());
        assert!(ro.get_snapshot("snap_old_pinned").is_some());
        assert_eq!(ro.resolve_named("@1"), Some(oid1));
        assert_eq!(ro.main_oid(), Some(oid2));

        // Subsequent append after checkpoint is still tailed incrementally by readonly peer.
        let oid3 = Oid::from_hex("3333333333333333333333333333333333333333").unwrap();
        primary
            .set_ref_cas("refs/heads/main", Some(oid2), oid3, "t", "land", serde_json::json!({}))
            .unwrap();
        assert_eq!(ro.refresh().unwrap(), 1);
        assert_eq!(ro.main_oid(), Some(oid3));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_recovery_truncates_torn_utf8_preserves_deleted_default_ref_and_gc_skips_closed_drafts() {
        use crate::store::EntryKind;
        let dir = std::env::temp_dir().join(format!("giv-meta-hardening-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let obj_dir = dir.join("objects");
        let meta_dir = dir.join("meta");
        fs::create_dir_all(&obj_dir).unwrap();
        let store = crate::store::ObjectStore::open(&obj_dir, None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let b1 = store.write_blob(b"rev1-draft\n").unwrap();
        let b2 = store.write_blob(b"rev2-landed\n").unwrap();
        let t1 = store
            .patch_tree(empty, &[crate::store::TreePatch::Set { path: b"f1".to_vec(), kind: EntryKind::File, oid: b1, size: 11 }])
            .unwrap();
        let t2 = store
            .patch_tree(empty, &[crate::store::TreePatch::Set { path: b"f2".to_vec(), kind: EntryKind::File, oid: b2, size: 12 }])
            .unwrap();
        let c1 = store
            .write_commit(&crate::store::CommitObj {
                tree: t1,
                parents: vec![],
                author: "a <a@b> 1700000000 +0000".into(),
                committer: "a <a@b> 1700000000 +0000".into(),
                message: "draft\n".into(),
                extra_headers: vec![],
            })
            .unwrap();
        let c2 = store
            .write_commit(&crate::store::CommitObj {
                tree: t2,
                parents: vec![],
                author: "a <a@b> 1700000001 +0000".into(),
                committer: "a <a@b> 1700000001 +0000".into(),
                message: "landed\n".into(),
                extra_headers: vec![],
            })
            .unwrap();

        let meta = MetaStore::init(&dir, RepoConfig::default()).unwrap();
        meta.set_ref_cas("refs/heads/main", None, c2, "t", "init", serde_json::json!({})).unwrap();
        // Record a Landed change whose draft revision c1 should NOT be pinned by GC.
        meta.upsert_change(Change {
            id: "chg_landed".into(),
            status: ChangeStatus::Landed,
            workspace: Some("w1".into()),
            parent_change_id: None,
            landed_oid: Some(c2),
            landed_rev: Some(1),
            revisions: vec![ChangeRevision {
                rev: 1,
                base_commit: c1,
                commit_oid: c1,
                tree_oid: t1,
                snapshot_id: None,
                changed_paths: vec![],
                message: "draft".into(),
                author: "a".into(),
                created_at: 100,
            }],
        })
        .unwrap();
        let reach = meta.reachable_slab_oids_with_extras(&store, &[], &[]).unwrap();
        assert!(reach.contains(&c2) && reach.contains(&b2));
        assert!(!reach.contains(&c1) && !reach.contains(&b1), "Landed change draft revisions must not pin unreachable blobs");

        // Delete default_ref, compact meta, append torn invalid UTF-8 tail, and reopen:
        // torn tail must be truncated and deleted default_ref must NOT resurrect!
        assert!(meta.delete_ref("refs/heads/main", "t").unwrap());
        meta.compact_meta(None, None).unwrap();
        drop(meta);
        {
            let mut f = OpenOptions::new().append(true).open(meta_dir.join("events.jsonl")).unwrap();
            f.write_all(b"\xff\xfe{\"torn_json").unwrap();
            let mut fo = OpenOptions::new().append(true).open(meta_dir.join("ops.jsonl")).unwrap();
            fo.write_all(b"\xff{\"torn_op").unwrap();
        }
        let reopened = MetaStore::open(&dir).unwrap();
        assert!(reopened.main_oid().is_none(), "deleted default_ref must not resurrect after compact_meta + reopen");

        // Verify millisecond tie-breaking when two observations share the same `recorded_at` second.
        let obs_early = Observation {
            id: "obs_early".into(),
            tree_oid: t2,
            input_digest: None,
            input_paths: Vec::new(),
            snapshot_id: None,
            change_id: None,
            target: "ci".into(),
            status: "fail".into(),
            duration_ms: 10,
            recorded_at: 2000,
            recorded_at_ms: 2_000_100,
            meta: serde_json::json!({}),
        };
        let obs_late = Observation {
            id: "obs_late".into(),
            tree_oid: t2,
            input_digest: None,
            input_paths: Vec::new(),
            snapshot_id: None,
            change_id: None,
            target: "ci".into(),
            status: "pass".into(),
            duration_ms: 10,
            recorded_at: 2000,
            recorded_at_ms: 2_000_900,
            meta: serde_json::json!({}),
        };
        reopened.record_observation(obs_early).unwrap();
        reopened.record_observation(obs_late).unwrap();
        let found = reopened.query_observations(&t2, Some("ci"));
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, "obs_early");
        assert_eq!(found.last().unwrap().id, "obs_late");
        assert_eq!(found.last().unwrap().status, "pass");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stash_persistence_pins_snapshot_and_survives_checkpoint() {
        let dir = std::env::temp_dir().join(format!("giv-meta-stash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let obj_dir = dir.join("objects");
        let store = crate::store::ObjectStore::open(&obj_dir, None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let b_stash = store.write_blob(b"stashed work\n").unwrap();
        let t_stash = store
            .patch_tree(
                empty,
                &[crate::store::TreePatch::Set {
                    path: b"wip.txt".to_vec(),
                    kind: crate::store::EntryKind::File,
                    oid: b_stash,
                    size: 13,
                }],
            )
            .unwrap();
        let base_c = store
            .write_commit(&crate::store::CommitObj {
                tree: empty,
                parents: vec![],
                author: "a <a@b> 1700000000 +0000".into(),
                committer: "a <a@b> 1700000000 +0000".into(),
                message: "base\n".into(),
                extra_headers: vec![],
            })
            .unwrap();

        let meta = MetaStore::init(&dir, RepoConfig::default()).unwrap();
        meta.set_ref_cas("refs/heads/main", None, base_c, "t", "init", serde_json::json!({}))
            .unwrap();
        let snap = meta
            .put_snapshot(Snapshot {
                id: String::new(),
                base_commit: base_c,
                base_tree: empty,
                tree_oid: Some(t_stash),
                changes: vec![SnapshotDelta::Set {
                    path: "wip.txt".into(),
                    executable: false,
                    symlink: false,
                    oid: b_stash,
                    size: 13,
                }],
                workspace: "main".into(),
                label: Some("stash: wip".into()),
                created_at: 10, // very old timestamp so TTL prune would drop it unless pinned by stash!
            })
            .unwrap();
        let stash = meta
            .push_stash(StashEntry {
                id: String::new(),
                workspace: "main".into(),
                base_commit: base_c,
                base_tree: empty,
                snapshot_id: snap.id.clone(),
                index_snapshot_id: None,
                message: "wip".into(),
                created_at: 10,
            })
            .unwrap();

        // Meta compaction with 1s TTL must keep the snapshot because stash pins it!
        meta.compact_meta(Some(1), Some(0)).unwrap();
        assert!(meta.get_snapshot(&snap.id).is_some(), "stash must pin its snapshot during meta compact");
        let reach = meta.reachable_slab_oids_with_extras(&store, &[], &[]).unwrap();
        assert!(reach.contains(&b_stash), "stash must pin its slab blobs during GC");

        // Reopen and verify stash survives checkpoint and drops cleanly.
        drop(meta);
        let reopened = MetaStore::open(&dir).unwrap();
        let resolved = reopened.resolve_stash(Some("stash@{0}"), Some("main")).expect("stash present");
        assert_eq!(resolved.id, stash.id);
        assert!(reopened.drop_stash(&stash.id).unwrap());
        assert!(reopened.list_stashes(None).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn input_subset_obs_hits_across_unrelated_edits_and_misses_on_input_edit() {
        use crate::store::{EntryKind, ObjectStore, TreePatch};
        let dir = std::env::temp_dir().join(format!("giv-meta-obs-inputs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("objects")).unwrap();

        let store = ObjectStore::open(&dir.join("objects"), None).unwrap();
        let meta = MetaStore::init(&dir, RepoConfig::default()).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        let b_lib = store.write_blob(b"pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
        let b_doc1 = store.write_blob(b"readme v1\n").unwrap();
        let b_doc2 = store.write_blob(b"readme v2 edited\n").unwrap();
        let b_lib2 = store.write_blob(b"pub fn add(a: i32, b: i32) -> i32 { a + b + 1 }\n").unwrap();

        let t1 = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b"pkg/lib.rs".to_vec(), kind: EntryKind::File, oid: b_lib, size: 44 },
                    TreePatch::Set { path: b"docs/readme.md".to_vec(), kind: EntryKind::File, oid: b_doc1, size: 10 },
                ],
            )
            .unwrap();
        // t2 changes ONLY docs/readme.md (unrelated to `pkg/`).
        let t2 = store
            .patch_tree(
                t1,
                &[TreePatch::Set { path: b"docs/readme.md".to_vec(), kind: EntryKind::File, oid: b_doc2, size: 17 }],
            )
            .unwrap();
        // t3 changes `pkg/lib.rs`.
        let t3 = store
            .patch_tree(
                t2,
                &[TreePatch::Set { path: b"pkg/lib.rs".to_vec(), kind: EntryKind::File, oid: b_lib2, size: 48 }],
            )
            .unwrap();

        let inputs = vec!["pkg".to_string()];
        let (d1, norm1) = compute_inputs_digest(&store, &t1, &inputs).unwrap();
        let (d2, _) = compute_inputs_digest(&store, &t2, &inputs).unwrap();
        let (d3, _) = compute_inputs_digest(&store, &t3, &inputs).unwrap();
        assert_ne!(t1, t2);
        assert_eq!(d1, d2, "unrelated edit outside `pkg` must yield identical input_digest");
        assert_ne!(d2, d3, "edit inside `pkg` must change input_digest");

        meta.record_observation(Observation {
            id: make_obs_id(&t1, "pkg-unit"),
            tree_oid: t1,
            input_digest: Some(d1),
            input_paths: norm1,
            snapshot_id: None,
            change_id: None,
            target: "pkg-unit".into(),
            status: "pass".into(),
            duration_ms: 42,
            recorded_at: 1000,
            recorded_at_ms: 1_000_000,
            meta: serde_json::json!({}),
        })
        .unwrap();

        assert_eq!(meta.query_observations_by_inputs(&d2, Some("pkg-unit")).len(), 1);
        assert!(meta.query_observations_by_inputs(&d3, Some("pkg-unit")).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn constructive_trace_cache_handles_siblings_new_files_negative_deps_and_extra_fp() {
        use crate::store::{EntryKind, ObjectStore, TreePatch};
        let dir = std::env::temp_dir().join(format!("giv-meta-ctrace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("objects")).unwrap();

        let store = ObjectStore::open(&dir.join("objects"), None).unwrap();
        let meta = MetaStore::init(&dir, RepoConfig::default()).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        let a1 = store.write_blob(b"def a(): return 1\n").unwrap();
        let a2 = store.write_blob(b"def a(): return 2\n").unwrap();
        let b1 = store.write_blob(b"def b(): return 10\n").unwrap();
        let b2 = store.write_blob(b"def b(): return 999\n").unwrap();
        let c1 = store.write_blob(b"new file\n").unwrap();

        let t1 = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b"src/a.py".to_vec(), kind: EntryKind::File, oid: a1, size: 18 },
                    TreePatch::Set { path: b"src/b.py".to_vec(), kind: EntryKind::File, oid: b1, size: 19 },
                ],
            )
            .unwrap();
        // t_sib edits sibling `src/b.py` inside a `listed_dirs` directory -> MUST HIT!
        let t_sib = store
            .patch_tree(
                t1,
                &[TreePatch::Set { path: b"src/b.py".to_vec(), kind: EntryKind::File, oid: b2, size: 20 }],
            )
            .unwrap();
        // t_read edits `src/a.py` (in `read_files`) -> MUST MISS!
        let t_read = store
            .patch_tree(
                t1,
                &[TreePatch::Set { path: b"src/a.py".to_vec(), kind: EntryKind::File, oid: a2, size: 18 }],
            )
            .unwrap();
        // t_new adds `src/c.py` inside listed dir `src` -> MUST MISS!
        let t_new = store
            .patch_tree(
                t1,
                &[TreePatch::Set { path: b"src/c.py".to_vec(), kind: EntryKind::File, oid: c1, size: 9 }],
            )
            .unwrap();
        // t_neg creates previously ENOENT `override.cfg` -> MUST MISS!
        let t_neg = store
            .patch_tree(
                t1,
                &[TreePatch::Set { path: b"override.cfg".to_vec(), kind: EntryKind::File, oid: c1, size: 9 }],
            )
            .unwrap();

        let read_files = vec!["src/a.py".to_string()];
        let listed_dirs = vec!["".to_string(), "src".to_string()];
        let missing_paths = vec!["override.cfg".to_string()];
        let fp = Some("bin-sha=abc123");

        let digest = compute_trace_digest(&store, &t1, "pytest:a", fp, &[], &read_files, &listed_dirs, &missing_paths)
            .unwrap();
        let tmpl = TraceTemplate {
            target: "pytest:a".into(),
            extra_fingerprint: fp.map(str::to_string),
            static_inputs: vec![],
            read_files,
            listed_dirs,
            missing_paths,
            trace_digest: digest,
            recorded_at: 1000,
        };
        meta.record_trace_template(&tmpl).unwrap();
        meta.record_observation(Observation {
            id: make_obs_id(&t1, "pytest:a"),
            tree_oid: t1,
            input_digest: Some(digest),
            input_paths: vec![],
            snapshot_id: None,
            change_id: None,
            target: "pytest:a".into(),
            status: "pass".into(),
            duration_ms: 15,
            recorded_at: 1000,
            recorded_at_ms: 1_000_000,
            meta: serde_json::json!({}),
        })
        .unwrap();

        assert!(
            meta.lookup_constructive_cache(&store, &t_sib, "pytest:a", fp, false).unwrap().is_some(),
            "editing untouched sibling inside readdir'd dir must STILL hit constructive trace cache"
        );
        assert!(
            meta.lookup_constructive_cache(&store, &t_read, "pytest:a", fp, false).unwrap().is_none(),
            "editing read file must invalidate cache"
        );
        assert!(
            meta.lookup_constructive_cache(&store, &t_new, "pytest:a", fp, false).unwrap().is_none(),
            "adding new file inside readdir'd dir must invalidate cache"
        );
        assert!(
            meta.lookup_constructive_cache(&store, &t_neg, "pytest:a", fp, false).unwrap().is_none(),
            "creating previously ENOENT path must invalidate cache"
        );
        assert!(
            meta.lookup_constructive_cache(&store, &t_sib, "pytest:a", Some("bin-sha=CHANGED"), false)
                .unwrap()
                .is_none(),
            "changing extra_fingerprint must invalidate cache"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_snapshots_preserves_same_second_creation_order() {
        let dir = std::env::temp_dir().join(format!("giv-snap-order-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let meta = MetaStore::init(&dir, RepoConfig::default()).unwrap();
        let oid = Oid::from_hex("1111111111111111111111111111111111111111").unwrap();
        let ts = 1_700_000_000i64;
        for id in ["snap_zzz", "snap_aaa", "snap_mmm"] {
            meta.put_snapshot(Snapshot {
                id: id.into(),
                base_commit: oid,
                base_tree: oid,
                tree_oid: Some(oid),
                changes: vec![],
                workspace: "w1".into(),
                label: None,
                created_at: ts,
            })
            .unwrap();
        }
        let ids: Vec<String> = meta.list_snapshots().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["snap_mmm", "snap_aaa", "snap_zzz"]);
        // Order must survive checkpoint compaction and fresh reopen.
        meta.compact_meta(None, Some(10)).unwrap();
        let reopened = MetaStore::open_readonly(&dir).unwrap();
        let ids2: Vec<String> = reopened.list_snapshots().into_iter().map(|s| s.id).collect();
        assert_eq!(ids2, vec!["snap_mmm", "snap_aaa", "snap_zzz"]);
        let _ = fs::remove_dir_all(&dir);
    }
}
