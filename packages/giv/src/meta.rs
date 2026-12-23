//! Repository metadata: refs, monotonic main revision counter, stable ChangeIds, immutable
//! Delta Snapshots, Operation Log (audit/undo), and content-addressed Observation/Test Cache.
//!
//! All mutations are appended to crash-safe JSONL logs under `<repo>/meta/` and kept indexed in memory.

#![cfg_attr(not(unix), allow(dead_code))]

use crate::oid::{make_id, ObjKind, Oid};
use crate::store::{sync_dir, ObjectStore};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

mod change_id;
mod journal;

pub(crate) use change_id::with_change_id;

// Distinguish an aborted publication from an uncertain one so callers retain any
// recovery journal needed to reconcile the result after restart.
#[derive(Debug)]
pub(crate) struct UncertainPublication(String);

impl std::fmt::Display for UncertainPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UncertainPublication {}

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

pub(crate) fn unique_suffix() -> String {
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
    /// Excluded staged files shadowed by selected untracked descendants.
    /// Their worktree versions are retained in the saved index snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub index_worktree_parents: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_untracked: bool,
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

/// A commit actually rewritten during a validated non-fast-forward Git export.
pub(crate) struct ExportRewrite {
    pub base_commit: Oid,
    pub commit_oid: Oid,
    pub tree_oid: Oid,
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

// Revisions are append-only. Compare their tip and all mutable attributes
// under the same lock as publication, without copying the revision history.
#[derive(PartialEq, Eq)]
struct ChangeVersion {
    tip: Option<(u32, Oid)>,
    status: ChangeStatus,
    workspace: Option<String>,
    parent: Option<String>,
    landed_oid: Option<Oid>,
    landed_rev: Option<u64>,
}

impl Change {
    fn version(&self) -> ChangeVersion {
        ChangeVersion {
            tip: self.latest().map(|r| (r.rev, r.commit_oid)),
            status: self.status,
            workspace: self.workspace.clone(),
            parent: self.parent_change_id.clone(),
            landed_oid: self.landed_oid,
            landed_rev: self.landed_rev,
        }
    }
}

pub(crate) struct ChangeEdit {
    expected: Option<ChangeVersion>,
    pub change: Change,
}

impl ChangeEdit {
    #[cfg(test)]
    pub(crate) fn new(change: Change) -> Self {
        Self { expected: None, change }
    }

    pub(crate) fn existing(change: Change) -> Self {
        Self {
            expected: Some(change.version()),
            change,
        }
    }

    fn checked(self, st: &State) -> io::Result<Change> {
        st.check_change(
            &self.change.id,
            self.expected.as_ref(),
            self.change.parent_change_id.as_ref(),
        )?;
        Ok(self.change)
    }
}

// Preparing a commit needs the current tip and mutable attributes only.
// Never copy the full history into a pending workspace operation.
pub(crate) struct RevisionEdit {
    pub id: String,
    pub parent_change_id: Option<String>,
    workspace: Option<String>,
    expected: Option<ChangeVersion>,
}

impl RevisionEdit {
    pub fn new(id: String, workspace: String) -> Self {
        Self {
            id,
            workspace: Some(workspace),
            parent_change_id: None,
            expected: None,
        }
    }

    pub fn existing(change: &Change) -> Self {
        Self {
            id: change.id.clone(),
            workspace: change.workspace.clone(),
            parent_change_id: change.parent_change_id.clone(),
            expected: Some(change.version()),
        }
    }

    pub fn next_number(&self) -> io::Result<u32> {
        next_revision(self.expected.as_ref().and_then(|v| v.tip))
    }
}

fn next_revision(tip: Option<(u32, Oid)>) -> io::Result<u32> {
    tip.map_or(0, |(n, _)| n)
        .checked_add(1)
        .ok_or_else(|| io::Error::other("revision number overflow"))
}

impl State {
    fn check_change(&self, id: &str, expected: Option<&ChangeVersion>, parent: Option<&String>) -> io::Result<()> {
        let current = self.changes.get(id);
        if current.map(Change::version).as_ref() != expected {
            return Err(io::Error::other(format!("change {id} moved during publication, retry")));
        }
        self.check_parent(id, parent)
    }

    fn check_parent(&self, id: &str, parent: Option<&String>) -> io::Result<()> {
        if let Some(parent) = parent {
            if self.changes.get(id).and_then(|c| c.parent_change_id.as_ref()) != Some(parent) {
                if !self.changes.contains_key(parent) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("parent change `{parent}` not found"),
                    ));
                }
                if self.has_change_ancestor(parent, id) {
                    return Err(io::Error::other(format!(
                        "reparenting `{id}` onto `{parent}` would create a cycle"
                    )));
                }
            }
        }
        Ok(())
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
        match store.lookup_path_shallow(root_tree, p.as_bytes())? {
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
        match store.lookup_path_shallow(root_tree, norm.as_bytes())? {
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
        match store.lookup_path_shallow(root_tree, p.as_bytes())? {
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
                .lookup_path_shallow(root_tree, d.as_bytes())?
                .filter(|e| e.kind.is_dir())
                .map(|e| e.oid)
        };
        match dir_oid {
            Some(oid) => {
                buf.extend_from_slice(b"D\0");
                buf.extend_from_slice(d.as_bytes());
                buf.push(0);
                let tree = store.tree_shallow(&oid)?;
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
            let present = store.lookup_path_shallow(root_tree, m.as_bytes())?.is_some();
        buf.extend_from_slice(if present { b"N1\0" } else { b"N0\0" });
        buf.extend_from_slice(m.as_bytes());
        buf.push(b'\n');
    }

    Ok(Oid::hash_git_object(ObjKind::Blob, &buf))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum MetaEvent {
    SetRef {
        name: String,
        oid: Oid,
        main_rev: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        make_default: bool,
    },
    DeleteRef { name: String },
    PutSnapshot { snapshot: Snapshot },
    SetSnapshotTree { id: String, tree_oid: Oid },
    UpsertChange { change: Change },
    AppendRevision {
        id: String,
        previous: Option<Oid>,
        parent_change_id: Option<String>,
        revision: ChangeRevision,
    },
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RevisionKind {
    Commit,
    Amend,
    StackSync,
}

impl RevisionKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Amend => "amend",
            Self::StackSync => "stack_sync",
        }
    }
}

enum ExpectedRef {
    Any,
    Absent,
    At(Oid),
}

pub(crate) struct RefUpdate<'a> {
    pub branch: &'a str,
    expected: ExpectedRef,
    kind: &'a str,
    details: serde_json::Value,
}

impl<'a> RefUpdate<'a> {
    pub(crate) fn cas(branch: &'a str, expected: Oid, kind: &'a str, details: serde_json::Value) -> Self {
        Self {
            branch,
            expected: ExpectedRef::At(expected),
            kind,
            details,
        }
    }

    fn check(&self, st: &State) -> io::Result<Option<Oid>> {
        let name = self.branch;
        let current = st.refs.get(name).copied();
        let expected = match self.expected {
            ExpectedRef::Any => return Ok(current),
            ExpectedRef::Absent => None,
            ExpectedRef::At(oid) => Some(oid),
        };
        if current != expected {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists,
                format!("ref {name} CAS mismatch: expected {expected:?}, actual {current:?}. Inspect the ref before retrying")));
        }
        Ok(current)
    }
}

// A workspace has at most one unfinished publication. None is reserved
// for the repository-wide branch rename, serialized by the publication gate.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub workspace: Option<String>,
    pub id: String,
    pub digest: Oid,
}

#[derive(Default)]
struct State {
    receipts: BTreeMap<Option<String>, Receipt>,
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
    events: journal::Cursor,
    ops_log: journal::Cursor,
    publication_uncertain: bool,
    view_unavailable: bool,
}

impl State {
    fn check_checkpoint(&self) -> io::Result<()> {
        if self.publication_uncertain {
            return Err(io::Error::other(
                "metadata publication durability uncertain, restart the writer before publishing or collecting objects",
            ));
        }
        Ok(())
    }

    fn has_change_ancestor(&self, start_id: &str, ancestor_id: &str) -> bool {
        let mut cur = Some(start_id.to_string());
        let mut seen = HashSet::new();
        while let Some(id) = cur {
            if id == ancestor_id {
                return true;
            }
            if !seen.insert(id.clone()) {
                break;
            }
            cur = self.changes.get(&id).and_then(|c| c.parent_change_id.clone());
        }
        false
    }

    fn record_receipt(&mut self, receipt: Receipt) {
        self.receipts.insert(receipt.workspace.clone(), receipt);
    }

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

fn write_atomic_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let tmp = path.with_extension(format!("tmp.{}", unique_suffix()));
    {
        let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    crate::sys::atomic_replace(&tmp, path)?;
    if let Some(parent) = path.parent() {
        crate::transaction::sync_dir(parent)?;
    }
    Ok(())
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
    // Opening metadata for writing can truncate an incomplete append. Own the
    // repository writer lock before recovery or replacement of config.json.
    pub fn open_writer(repo_dir: &Path) -> io::Result<(ObjectStore, Self)> {
        let base = Self::read_config(repo_dir)?.base_git_dir;
        let store = ObjectStore::open(&repo_dir.join("objects"), base.as_deref().map(Path::new))?;
        let meta = Self::open(repo_dir)?;
        if meta.config().base_git_dir != base {
            return Err(io::Error::other("repository configuration changed during open, retry"));
        }
        store.sync_slab()?;
        crate::transaction::ensure_dir(repo_dir)?;
        match fs::File::open(repo_dir.join("config.json")) {
            Ok(file) => file.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok((store, meta))
    }

    pub fn init_writer(repo_dir: &Path, config: RepoConfig) -> io::Result<(ObjectStore, Self)> {
        // Persist the repository name and newly created ancestors before
        // publishing a baseline that can depend on an external Git store.
        crate::transaction::ensure_dir(&std::path::absolute(repo_dir)?)?;
        let store = ObjectStore::open_new(repo_dir, config.base_git_dir.as_deref().map(Path::new))?;
        Ok((store, Self::init(repo_dir, config)?))
    }

    fn read_config(repo_dir: &Path) -> io::Result<RepoConfig> {
        match fs::read(repo_dir.join("config.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(RepoConfig::default()),
            Err(e) => Err(e),
        }
    }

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
        if !readonly {
            // Every writer, including a short-lived share peer, must sync the
            // visible checkpoint name before appending to the recovered log.
            crate::transaction::ensure_dir(&meta_dir)?;
        }
        let mut st = State {
            config: Self::read_config(repo_dir)?,
            ..Default::default()
        };

        journal::load(&meta_dir, &mut st, !readonly)?;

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
        let mut st = self.state.write().unwrap();
        st.check_checkpoint()?;
        journal::load(&self.meta_dir, &mut st, false)
    }

    pub(crate) fn check_checkpoint(&self) -> io::Result<()> {
        self.state.read().unwrap().check_checkpoint()
    }

    pub(crate) fn check_view(&self) -> io::Result<()> {
        if self.state.read().unwrap().view_unavailable {
            return Err(io::Error::other(
                "metadata visibility uncertain, restart the writer before reading",
            ));
        }
        Ok(())
    }

    /// Capture refs and workspaces under the same publication gate. An object
    /// may move from a branch to a detached workspace during online GC.
    pub(crate) fn gc_roots(&self, mut roots: crate::gc::Roots) -> io::Result<crate::gc::Roots> {
        let st = self.state.read().unwrap();
        st.check_checkpoint()?;
        roots
            .commits
            .extend(st.refs.values().chain(st.rev_to_oid.values()).copied());
        for change in st.changes.values() {
            roots.commits.extend(change.landed_oid);
            // Closed draft revisions are eligible for collection.
            if change.status == ChangeStatus::Open {
                for rev in &change.revisions {
                    roots.commits.push(rev.commit_oid);
                    roots.trees.push(rev.tree_oid);
                }
            }
        }
        for snap in st.snapshots.values() {
            roots.commits.push(snap.base_commit);
            roots.trees.push(snap.base_tree);
            roots.trees.extend(snap.tree_oid);
            for delta in &snap.changes {
                if let SnapshotDelta::Set { oid, .. } = delta {
                    roots.blobs.insert(*oid);
                }
            }
        }
        Ok(roots)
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

    pub(crate) fn receipt(&self, workspace: &Option<String>) -> Option<Receipt> {
        self.state.read().unwrap().receipts.get(workspace).cloned()
    }

    // This only bounds the next checkpoint. Older log entries are harmless
    // because every preparation carries a fresh ID, including identical retries.
    pub(crate) fn installed(&self, receipt: &Receipt) {
        let mut st = self.state.write().unwrap();
        if st.receipts.get(&receipt.workspace) == Some(receipt) {
            st.receipts.remove(&receipt.workspace);
        }
    }

    // Only the writable daemon can establish this, after opening the entire
    // state directory and finishing every installation, before accepting RPCs.
    // Offline checkpoints have no such evidence and must retain receipts.
    #[cfg(unix)]
    pub(crate) fn finish_workspace_recovery(&self) {
        self.state.write().unwrap().receipts.clear();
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
        let update = RefUpdate {
            branch: name,
            expected: expected.map_or(ExpectedRef::Any, ExpectedRef::At),
            kind,
            details,
        };
        self.publish_ref_locked(
            &mut self.state.write().unwrap(),
            update,
            new_oid,
            actor,
            Vec::new(),
            None,
        )
    }

    /// Publish the source CAS and the changes it rewrote in one recoverable
    /// event batch. Match authoritative landed OIDs, never message trailers.
    pub(crate) fn publish_export_rebase(
        &self,
        source: &str,
        expected: Oid,
        tip: Oid,
        remote: Oid,
        rewrites: &HashMap<Oid, ExportRewrite>,
    ) -> io::Result<()> {
        let mut st = self.state.write().unwrap();
        let mut events = Vec::new();
        for change in st.changes.values().filter(|ch| ch.status == ChangeStatus::Landed) {
            let Some(old) = change.landed_oid.or_else(|| change.latest().map(|r| r.commit_oid)) else {
                continue;
            };
            let Some(rewrite) = rewrites.get(&old) else {
                continue;
            };
            let mut updated = change.clone();
            updated.landed_oid = Some(rewrite.commit_oid);
            // Keep the original landing revision and @N history. A no-op
            // landing may name someone else's commit, not a revision of this CL.
            if let Some(last) = change.latest().filter(|r| r.commit_oid == old) {
                updated.revisions.push(ChangeRevision {
                    rev: next_revision(Some((last.rev, old)))?,
                    base_commit: rewrite.base_commit,
                    commit_oid: rewrite.commit_oid,
                    tree_oid: rewrite.tree_oid,
                    created_at: now_unix(),
                    ..last.clone()
                });
            }
            events.push(MetaEvent::UpsertChange { change: updated });
        }
        let details = serde_json::json!({ "remote_tip": remote, "old_tip": expected });
        let update = RefUpdate::cas(source, expected, "export_rebase", details);
        self.publish_ref_locked(&mut st, update, tip, "git-bridge", events, None)?;
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn publish_move(
        &self,
        movement: RefUpdate<'_>,
        new_oid: Oid,
        actor: &str,
        receipt: &Receipt,
    ) -> io::Result<()> {
        self.publish_ref_locked(
            &mut self.state.write().unwrap(),
            movement,
            new_oid,
            actor,
            Vec::new(),
            Some(receipt),
        )?;
        Ok(())
    }

    pub fn create_ref(&self, name: &str, oid: Oid, actor: &str, details: serde_json::Value) -> io::Result<(u64, u64)> {
        let update = RefUpdate {
            branch: name,
            expected: ExpectedRef::Absent,
            kind: "ref_create",
            details,
        };
        self.publish_ref_locked(&mut self.state.write().unwrap(), update, oid, actor, Vec::new(), None)
    }

    fn publish_ref_locked(
        &self,
        st: &mut State,
        update: RefUpdate<'_>,
        new_oid: Oid,
        actor: &str,
        mut events: Vec<MetaEvent>,
        receipt: Option<&Receipt>,
    ) -> io::Result<(u64, u64)> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let current = update.check(st)?;
        let RefUpdate {
            branch: name,
            kind,
            details,
            ..
        } = update;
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
            make_default: false,
        };
        // The ref must never become visible before its change and snapshot.
        events.push(ev);
        self.append_publication(st, events, receipt)?;
        Ok(self.log_ref_update(st, name, current, new_oid, actor, kind, details))
    }

    pub fn rename_ref(
        &self,
        old: &str,
        new: &str,
        force: bool,
        actor: &str,
        receipt: Option<&Receipt>,
    ) -> io::Result<Oid> {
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
        let make_default = old == st.config.default_ref;
        let main_rev = (new == st.config.default_ref).then(|| st.main_rev + 1);
        self.append_publication(
            &mut st,
            vec![
                MetaEvent::SetRef {
                    name: new.to_owned(),
                    oid,
                    main_rev,
                    make_default,
                },
                MetaEvent::DeleteRef { name: old.to_owned() },
            ],
            receipt,
        )?;
        // The complete event batch is authoritative even if the config copy
        // cannot be replaced or a peer already has the previous config open.
        if make_default {
            if let Err(e) = write_atomic_json(&self.repo_dir.join("config.json"), &st.config) {
                log::warn!("default branch rename committed but failed to update config.json: {e}");
            }
        }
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
        match st.ops_log.append_op(&self.meta_dir, &op) {
            Ok(()) => st.push_op(op),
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
        let mut applied = Vec::new();
        for (name, oid) in refs {
            if st.refs.get(name) != Some(oid) {
                applied.push(MetaEvent::SetRef {
                    name: name.clone(),
                    oid: *oid,
                    main_rev: None,
                    make_default: false,
                });
            }
        }
        let count = applied.len();
        self.append_events_batch_locked(&mut st, applied)?;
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
        st.check_checkpoint()?;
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
        st.ops_log.append_op(&self.meta_dir, &op)?;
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
        self.append_publication(st, events, None)
    }

    fn append_publication(&self, st: &mut State, events: Vec<MetaEvent>, receipt: Option<&Receipt>) -> io::Result<()> {
        st.check_checkpoint()?;
        if events.is_empty() {
            return Ok(());
        }
        if let Err(error) = st.events.append_events(&self.meta_dir, &events, receipt) {
            if crate::transaction::uncertain(&error) {
                // A complete batch may already be visible to peers. Replay the
                // visible prefix for readers, but retain both possible root sets
                // by forbidding publication and GC until the writer reopens.
                let unavailable = journal::load(&self.meta_dir, st, false).is_err();
                st.view_unavailable = unavailable;
                st.publication_uncertain = true;
            }
            return Err(error);
        }
        if let Some(receipt) = receipt {
            st.record_receipt(receipt.clone());
        }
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
        self.append_events_batch_locked(&mut st, vec![ev])?;
        Ok(snap)
    }

    /// Atomically persists an optional commit `Snapshot` and `Change` revision in a single
    /// `events.jsonl` write + single `sync_data()`, avoiding back-to-back fsyncs on commit.
    pub fn commit_snapshot_and_change(
        &self,
        snap: Option<Snapshot>,
        update: RevisionEdit,
        revision: ChangeRevision,
        target: Option<(&str, Oid)>,
        kind: RevisionKind,
        receipt: Option<&Receipt>,
    ) -> io::Result<()> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut events = Vec::with_capacity(3);
        if let Some(mut snapshot) = snap {
            Self::assign_snapshot_id(&mut snapshot);
            events.push(MetaEvent::PutSnapshot { snapshot });
        }
        let mut st = self.state.write().unwrap();
        if revision.rev != update.next_number()? {
            return Err(io::Error::other("unexpected change revision number"));
        }
        let RevisionEdit {
            id,
            workspace,
            parent_change_id,
            expected,
        } = update;
        st.check_change(&id, expected.as_ref(), parent_change_id.as_ref())?;
        let oid = revision.commit_oid;
        let reference = target.map(|(name, base)| {
            let actor = workspace.clone().unwrap_or_default();
            let details = serde_json::json!({ "change_id": id, "workspace": actor });
            (RefUpdate::cas(name, base, kind.as_str(), details), actor)
        });
        let event = if let Some(version) = expected {
            if version.status != ChangeStatus::Open {
                return Err(io::Error::other(format!("change {id} is closed")));
            }
            MetaEvent::AppendRevision {
                id,
                previous: version.tip.map(|(_, oid)| oid),
                parent_change_id,
                revision,
            }
        } else {
            MetaEvent::UpsertChange {
                change: Change {
                    id,
                    status: ChangeStatus::Open,
                    workspace,
                    parent_change_id,
                    landed_oid: None,
                    landed_rev: None,
                    revisions: vec![revision],
                },
            }
        };
        events.push(event);
        if let Some((update, actor)) = reference {
            self.publish_ref_locked(&mut st, update, oid, &actor, events, receipt)?;
            Ok(())
        } else {
            self.append_publication(&mut st, events, receipt)
        }
    }

    pub fn set_snapshot_tree(&self, id: &str, tree_oid: Oid) -> io::Result<()> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        if !st.snapshots.contains_key(id) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("snapshot `{id}` not found"),
            ));
        }
        let ev = MetaEvent::SetSnapshotTree {
            id: id.to_string(),
            tree_oid,
        };
        self.append_events_batch_locked(&mut st, vec![ev])?;
        Ok(())
    }

    #[cfg(unix)]
    pub fn has_snapshot(&self, id: &str) -> bool {
        self.state.read().unwrap().snapshots.contains_key(id)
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

    pub fn upsert_change(&self, update: ChangeEdit) -> io::Result<Change> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let change = update.checked(&st)?;
        let ev = MetaEvent::UpsertChange { change: change.clone() };
        self.append_events_batch_locked(&mut st, vec![ev])?;
        Ok(change)
    }

    /// A landing and the Change records it closes share a single commit point.
    /// Even a no-op merge is conditional on the target still containing the work.
    pub(crate) fn land(
        &self,
        target: &str,
        expected: Oid,
        tip: Oid,
        updates: Vec<ChangeEdit>,
        details: serde_json::Value,
    ) -> io::Result<u64> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        let rev = st.main_rev + u64::from(target == st.config.default_ref && tip != expected);
        let mut events = Vec::with_capacity(updates.len() + 1);
        for update in updates {
            let mut change = update.checked(&st)?;
            change.landed_rev = Some(rev);
            events.push(MetaEvent::UpsertChange { change });
        }
        let update = RefUpdate::cas(target, expected, "land", details);
        if tip == expected {
            update.check(&st)?;
            self.append_events_batch_locked(&mut st, events)?;
        } else {
            self.publish_ref_locked(&mut st, update, tip, "land", events, None)?;
        }
        Ok(rev)
    }

    /// Marks any Open changes belonging to `workspace` as `status` (e.g. `Abandoned` when a workspace
    /// is removed after landing/abandonment so its draft revisions and snapshots become GC-eligible).
    pub fn close_workspace_changes(&self, workspace: &str, status: ChangeStatus) -> io::Result<usize> {
        self.close_changes_locked(workspace, None, status)
    }

    pub fn open_change_ids(&self, workspace: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .state
            .read()
            .unwrap()
            .changes
            .values()
            .filter(|c| c.status == ChangeStatus::Open && c.workspace.as_deref() == Some(workspace))
            .map(|c| c.id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Close only the exact changes captured for a workspace removal. Matching
    /// both the stable ChangeId and the old workspace name makes recovery
    /// idempotent without touching a later workspace that reuses the name.
    pub fn close_changes_by_ids(&self, workspace: &str, ids: &[String], status: ChangeStatus) -> io::Result<usize> {
        let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
        self.close_changes_locked(workspace, Some(&ids), status)
    }

    fn close_changes_locked(
        &self,
        workspace: &str,
        ids: Option<&HashSet<&str>>,
        status: ChangeStatus,
    ) -> io::Result<usize> {
        if self.readonly {
            return Ok(0);
        }
        let mut st = self.state.write().unwrap();
        let to_close: Vec<Change> = st
            .changes
            .values()
            .filter(|c| {
                c.status == ChangeStatus::Open
                    && c.workspace.as_deref() == Some(workspace)
                    && ids.is_none_or(|ids| ids.contains(c.id.as_str()))
            })
            .cloned()
            .collect();
        let closed = to_close.len();
        let events = to_close
            .into_iter()
            .map(|mut change| {
                change.status = status;
                MetaEvent::UpsertChange { change }
            })
            .collect();
        self.append_events_batch_locked(&mut st, events)?;
        Ok(closed)
    }

    pub(crate) fn open_revision(&self, id: &str) -> Option<RevisionEdit> {
        self.state
            .read()
            .unwrap()
            .changes
            .get(id)
            .filter(|change| change.status == ChangeStatus::Open)
            .map(RevisionEdit::existing)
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
        let tmp_path = dir.join(format!("{}.tmp.{}", tmpl.trace_digest.to_hex(), unique_suffix()));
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
        let tmp_path = dir.join(format!("{}.tmp.{}", entry.trace_digest.to_hex(), unique_suffix()));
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
            let tmp_path = dir.join(format!("{}.tmp.{}", obs.id, unique_suffix()));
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
        self.append_events_batch_locked(&mut st, vec![ev])?;
        if let Err(e) = write_atomic_json(&self.repo_dir.join("config.json"), &st.config) {
            log::warn!("set_last_exported committed to events.jsonl but failed to update config.json: {e}");
        }
        Ok(())
    }

    // Publish both captured trees, the user-visible stash and the cleanup
    // receipt together. A short append cannot leave detached snapshots.
    pub fn push_stash(
        &self,
        mut stash: StashEntry,
        snapshots: Vec<Snapshot>,
        receipt: Option<&Receipt>,
    ) -> io::Result<StashEntry> {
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
        let mut events: Vec<_> = snapshots
            .into_iter()
            .map(|snapshot| MetaEvent::PutSnapshot { snapshot })
            .collect();
        events.push(MetaEvent::PushStash { stash: stash.clone() });
        self.append_publication(&mut st, events, receipt)?;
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

    /// Explicit IDs name a stash directly. Positions always refer to the
    /// same list the caller can see, even if that list is empty.
    pub fn resolve_stash(&self, spec: Option<&str>, workspace: Option<&str>) -> Option<StashEntry> {
        let state = self.state.read().unwrap();
        let mut newest = state.stashes.iter().rev();
        let raw = spec.unwrap_or("0");
        if raw.starts_with("stash_") {
            return newest.find(|entry| entry.id == raw).cloned();
        }
        let idx_str = raw
            .strip_prefix("stash@{")
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(raw);
        let idx = idx_str.parse::<usize>().ok()?;
        newest
            .filter(|s| workspace.is_none_or(|w| s.workspace == w))
            .nth(idx)
            .cloned()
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
        self.append_events_batch_locked(&mut st, vec![ev])?;
        Ok(true)
    }

    pub fn op_log(&self, limit: usize) -> Vec<OpRecord> {
        let st = self.state.read().unwrap();
        st.ops.iter().rev().take(limit).cloned().collect()
    }

    pub fn undo_op(&self, store: &ObjectStore, op_id: Option<u64>, actor: &str) -> io::Result<OpRecord> {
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
        // Operation history is not a GC root. Recheck under the caller's
        // publication gate before installing a historical tip.
        store.object_header(&before)?;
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
        workspace_pins: &HashSet<String>,
    ) -> usize {
        if max_snapshot_age_secs.is_none() && keep_recent_snapshots.is_none() {
            return 0;
        }
        let st = self.state.read().unwrap();
        select_pruneable_snapshots(&st, max_snapshot_age_secs, keep_recent_snapshots, workspace_pins).len()
    }

    /// Prunes expired snapshots (while pinning snapshots referenced by open changes and the newest
    /// `keep_recent_snapshots`) and atomically rewrites `meta/events.jsonl` as a deduplicated checkpoint.
    /// Also compacts `meta/ops.jsonl` if it has grown past `OPS_COMPACT_BYTES`.
    /// A directory sync failure after replacement leaves the installed checkpoint visible
    /// and blocks publication until the writer reopens and syncs the repository.
    pub fn compact_meta(
        &self,
        max_snapshot_age_secs: Option<u64>,
        keep_recent_snapshots: Option<usize>,
        workspace_pins: &HashSet<String>,
    ) -> io::Result<MetaCompactReport> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta store is read-only"));
        }
        let mut st = self.state.write().unwrap();
        st.check_checkpoint()?;
        let events_path = self.meta_dir.join("events.jsonl");
        let before_bytes = fs::metadata(&events_path).map_or(0, |m| m.len());
        let before_snapshots = st.snapshots.len();

        // The previous checkpoint remains authoritative until atomic replacement.
        let mut prune = HashSet::new();
        if max_snapshot_age_secs.is_some() || keep_recent_snapshots.is_some() {
            prune.extend(select_pruneable_snapshots(
                &st,
                max_snapshot_age_secs,
                keep_recent_snapshots,
                workspace_pins,
            ));
        }
        let mut prune_changes = HashSet::new();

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
                prune_changes.insert(cid);
            }
        }

        // Build canonical checkpoint events representing full live state.
        let mut out = String::new();
        // An offline checkpoint may run before the affected daemon restarts.
        // Carry receipts on the first canonical event, independent of ref tips.
        let mut receipts: Vec<_> = st.receipts.values().cloned().collect();
        let mut push_ev = |ev: &MetaEvent| -> io::Result<()> {
            let line = journal::checkpoint_line(ev, std::mem::take(&mut receipts))?;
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
                make_default: last_default_oid.is_none(),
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
                make_default: name == &default_ref && last_default_oid.is_none(),
            })?;
        }
        for ch in st.changes.values().filter(|ch| !prune_changes.contains(&ch.id)) {
            push_ev(&MetaEvent::UpsertChange { change: ch.clone() })?;
        }
        let mut snaps: Vec<&Snapshot> = st.snapshots.values().filter(|s| !prune.contains(&s.id)).collect();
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

        if !receipts.is_empty() {
            // Empty repository after deleting the last ref. Its absence is
            // also a valid checkpoint event on which to carry the receipts.
            out.push_str(&journal::checkpoint_line(
                &MetaEvent::DeleteRef { name: default_ref },
                receipts,
            )?);
            out.push('\n');
        }
        let mut late_error = st
            .events
            .install_checkpoint(&events_path, out.as_bytes())
            .inspect_err(|e| {
                if crate::transaction::uncertain(e) {
                    st.view_unavailable = true;
                    st.publication_uncertain = true;
                }
            })?;
        let pruned_snapshots = prune.len();
        for id in prune {
            st.snapshots.remove(&id);
            st.snapshot_seq.remove(&id);
        }
        for id in prune_changes {
            st.changes.remove(&id);
        }

        // Compact `ops.jsonl` if it has grown past `OPS_COMPACT_BYTES`, keeping the recent in-memory ring.
        let ops_path = self.meta_dir.join("ops.jsonl");
        let ops_len = fs::metadata(&ops_path).map_or(0, |m| m.len());
        if late_error.is_none() && ops_len >= OPS_COMPACT_BYTES {
            let mut ops_out = String::new();
            for op in &st.ops {
                if let Ok(line) = serde_json::to_string(op) {
                    ops_out.push_str(&line);
                    ops_out.push('\n');
                }
            }
            match st.ops_log.install_checkpoint(&ops_path, ops_out.as_bytes()) {
                Ok(error) => late_error = error,
                Err(e) if crate::transaction::uncertain(&e) => {
                    st.view_unavailable = true;
                    late_error = Some(e);
                }
                Err(e) => log::warn!("unable to compact ops.jsonl: {e}"),
            }
        }

        // Both journals share this directory. After rename, readers already see
        // the checkpoint, but a crash could still restore the old names. Keep
        // the visible state and fence further writes and GC until writer reopen.
        let sync = crate::transaction::sync_dir(&self.meta_dir);
        if let Err(e) = late_error.map_or(sync, Err) {
            st.publication_uncertain = true;
            return Err(io::Error::other(UncertainPublication(format!(
                "metadata checkpoint durability uncertain: {e}. Restart the writer before retrying"
            ))));
        }

        let after_snapshots = st.snapshots.len();
        Ok(MetaCompactReport {
            before_bytes,
            after_bytes: out.len() as u64,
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
        match st.ops_log.append_op(&self.meta_dir, &op) {
            Ok(()) => st.push_op(op),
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
    workspace_pins: &HashSet<String>,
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
            if pinned.contains(&sid) || workspace_pins.contains(&sid) {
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
        MetaEvent::SetRef {
            name,
            oid,
            main_rev,
            make_default,
        } => {
            if make_default {
                st.config.default_ref = name.clone();
            }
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
        MetaEvent::AppendRevision {
            id,
            parent_change_id,
            revision,
            ..
        } => {
            // The writer checks the version under the publication lock. Replay
            // validates the entire batch before applying any of its members.
            let change = st.changes.get_mut(&id).expect("validated revision base");
            change.parent_change_id = parent_change_id;
            change.revisions.push(revision);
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
mod recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{EntryKind, Tree, TreeEntry};

    #[test]
    fn input_and_trace_digests_do_not_resolve_blob_sizes() {
        let tmp = std::env::temp_dir().join(format!("giv-digest-shallow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();
        let missing_blob = Oid::from_bytes(&[0x61; 20]).unwrap();
        let tree = Tree::from_entries(vec![TreeEntry {
            name: b"file.txt".to_vec().into_boxed_slice(),
            kind: EntryKind::File,
            oid: missing_blob,
            size: 0,
        }]);
        let tree_oid = store.put_object(ObjKind::Tree, &tree.encode_git()).unwrap();

        let (digest, inputs) = compute_inputs_digest(&store, &tree_oid, &["file.txt".into()]).unwrap();
        assert_eq!(inputs, vec!["file.txt"]);
        assert_ne!(digest, Oid::ZERO);
        let trace = compute_trace_digest(
            &store,
            &tree_oid,
            "test-target",
            None,
            &[],
            &["file.txt".into()],
            &["".into()],
            &["missing.txt".into()],
        )
        .unwrap();
        assert_ne!(trace, Oid::ZERO);
        assert!(store.tree(&tree_oid).is_err());

        drop(store);
        fs::remove_dir_all(tmp).unwrap();
    }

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
            meta.commit_snapshot_and_change(
                None,
                RevisionEdit::new(id.to_owned(), "writer".into()),
                ChangeRevision {
                    rev: 1,
                    base_commit: base,
                    commit_oid: new,
                    tree_oid: new,
                    snapshot_id: None,
                    changed_paths: vec![],
                    message: "test".into(),
                    author: "tester".into(),
                    created_at: now_unix(),
                },
                Some((tr, base)),
                RevisionKind::Commit,
                None,
            )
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
        let ch = Change {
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
        primary.upsert_change(ChangeEdit::new(ch.clone())).unwrap();
        let mut edit = ChangeEdit::existing(ch);
        edit.change.revisions[0].message = "v2".into();
        primary.upsert_change(edit).unwrap();

        // Sync readonly peer BEFORE compaction.
        ro.refresh().unwrap();
        assert_eq!(ro.list_snapshots().len(), 3);

        // Compact meta: prune snapshots older than 3600s, keeping at least 1 newest + pinned.
        let rep = primary.compact_meta(Some(3600), Some(1), &Default::default()).unwrap();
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
        meta.upsert_change(ChangeEdit::new(Change {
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
        }))
        .unwrap();
        let reach = meta.gc_roots(Default::default()).unwrap().reachable(&store).unwrap();
        assert!(reach.contains(&c2) && reach.contains(&b2));
        assert!(!reach.contains(&c1) && !reach.contains(&b1), "Landed change draft revisions must not pin unreachable blobs");

        // Delete default_ref, compact meta, append torn invalid UTF-8 tail, and reopen:
        // torn tail must be truncated and deleted default_ref must NOT resurrect!
        assert!(meta.delete_ref("refs/heads/main", "t").unwrap());
        meta.compact_meta(None, None, &Default::default()).unwrap();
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
            .push_stash(
                StashEntry {
                    id: String::new(),
                    workspace: "main".into(),
                    base_commit: base_c,
                    base_tree: empty,
                    snapshot_id: snap.id.clone(),
                    index_snapshot_id: None,
                    index_worktree_parents: Vec::new(),
                    include_untracked: false,
                    message: "wip".into(),
                    created_at: 10,
                },
                Vec::new(),
                None,
            )
            .unwrap();

        // Meta compaction with 1s TTL must keep the snapshot because stash pins it!
        meta.compact_meta(Some(1), Some(0), &Default::default()).unwrap();
        assert!(meta.get_snapshot(&snap.id).is_some(), "stash must pin its snapshot during meta compact");
        let reach = meta.gc_roots(Default::default()).unwrap().reachable(&store).unwrap();
        assert!(reach.contains(&b_stash), "stash must pin its slab blobs during GC");

        // Reopen and verify stash survives checkpoint and drops cleanly.
        drop(meta);
        let reopened = MetaStore::open(&dir).unwrap();
        let resolved = reopened.resolve_stash(Some("stash@{0}"), Some("main")).expect("stash present");
        assert_eq!(resolved.id, stash.id);
        assert!(reopened.resolve_stash(None, Some("other")).is_none());
        assert!(reopened.resolve_stash(Some("0"), Some("other")).is_none());
        assert_eq!(
            reopened.resolve_stash(Some(&stash.id), Some("other")).unwrap().id,
            stash.id
        );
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
        meta.compact_meta(None, Some(10), &Default::default()).unwrap();
        let reopened = MetaStore::open_readonly(&dir).unwrap();
        let ids2: Vec<String> = reopened.list_snapshots().into_iter().map(|s| s.id).collect();
        assert_eq!(ids2, vec!["snap_mmm", "snap_aaa", "snap_zzz"]);
        let _ = fs::remove_dir_all(&dir);
    }
}
