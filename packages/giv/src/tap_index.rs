//! Aggregated Constructive Trace index, inverted `path -> targets/builds` dependency index,
//! `[[build]]` change-gating stamps, and Trace-based suspect pruning for `giv tap`.
//!
//! Design goals:
//! 1. **Single-file O(1) load**: `<repo>/meta/tap-index.json` aggregates recent Constructive Trace
//!    templates (with embedded passing `Observation`s), `[[build]]` gates, and `[[discover]]` caches
//!    using string interning (`path_pool`) so 2,500+ targets load in milliseconds with 0 `read_dir` calls.
//! 2. **Sound inverted `path -> targets` index**: maps `read_files`, shallow `listed_dirs`,
//!    `missing_paths` (negative deps), `static_inputs` (Merkle subtree prefixes), and `build -> targets`
//!    so `O(changed_paths)` diff queries guarantee **0 false negatives**.
//! 3. **Delta fast-hit**: for targets whose latest verified template matches a recent base tree and
//!    is unaffected by `diff_trees(base_tree, cur_tree)` (with identical `extra_fingerprint`), skip
//!    even in-memory tree walks (`mode = "index_cache"`).
//! 4. **Trace dependency pruning**: narrows culprit search (`giv tap bisect`, `giv tap watch`, and
//!    `workflow-engine` landing trains) to only commits whose diffs intersect the failing target's
//!    recorded dependencies (union of passing + failing traces + build inputs/traces + TAP config),
//!    with automatic fallback to standard binary search on incomplete coverage or untracked deps.

use crate::merge::{self, TreeDiffEntry};
use crate::meta::{self, DiscoverCacheEntry, MetaStore, Observation, TraceTemplate};
use crate::oid::Oid;
use crate::store::{sync_dir, ObjectStore};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const TAP_INDEX_VERSION: u32 = 1;
pub const MAX_TEMPLATES_PER_TARGET: usize = 16;
pub const MAX_TEMPLATES_PER_BUILD: usize = 8;
pub const MAX_DISCOVERS_PER_SPEC: usize = 8;
pub const MAX_DELTA_BASE_TREES: usize = 4;
pub const MAX_UNION_TRACE_PATHS: usize = 65_536;

static INDEX_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn normalize_path(raw: &str) -> String {
    let t = raw.trim().trim_matches('/');
    if t == "." {
        String::new()
    } else {
        t.to_string()
    }
}

/// Yields `path` itself followed by all strict ancestor directories down to `""` (repo root).
/// Example: `"a/b/c.rs"` -> `["a/b/c.rs", "a/b", "a", ""]`; `""` -> `[""]`.
fn for_each_prefix(path: &str, mut f: impl FnMut(&str)) {
    f(path);
    let mut cur = path;
    while !cur.is_empty() {
        match cur.rfind('/') {
            Some(pos) => {
                cur = &cur[..pos];
                f(cur);
            }
            None => {
                f("");
                break;
            }
        }
    }
}

/// Yields strict ancestor directories of `path` down to `""` (repo root).
/// Example: `"a/b/c.rs"` -> `["a/b", "a", ""]`; `"foo.rs"` -> `[""]`; `""` -> `[]`.
fn for_each_ancestor_dir(path: &str, mut f: impl FnMut(&str)) {
    if path.is_empty() {
        return;
    }
    let mut cur = path;
    loop {
        match cur.rfind('/') {
            Some(pos) => {
                cur = &cur[..pos];
                f(cur);
            }
            None => {
                f("");
                break;
            }
        }
    }
}

// ============================================================================
// In-memory index records
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedTargetTemplate {
    pub target: String,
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
    pub trace_digest: Oid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_tree_oid: Option<Oid>,
    #[serde(default)]
    pub last_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass: Option<Observation>,
    #[serde(default)]
    pub last_duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_name: Option<String>,
    pub recorded_at: i64,
    #[serde(default)]
    pub recorded_at_ms: i64,
}

impl IndexedTargetTemplate {
    pub fn to_trace_template(&self) -> TraceTemplate {
        TraceTemplate {
            target: self.target.clone(),
            extra_fingerprint: self.extra_fingerprint.clone(),
            static_inputs: self.static_inputs.clone(),
            read_files: self.read_files.clone(),
            listed_dirs: self.listed_dirs.clone(),
            missing_paths: self.missing_paths.clone(),
            trace_digest: self.trace_digest,
            recorded_at: self.recorded_at,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedBuildEntry {
    pub name: String,
    pub build_digest: Oid,
    pub extra_fingerprint: String,
    #[serde(default)]
    pub static_inputs: Vec<String>,
    #[serde(default)]
    pub read_files: Vec<String>,
    #[serde(default)]
    pub listed_dirs: Vec<String>,
    #[serde(default)]
    pub missing_paths: Vec<String>,
    pub verified_tree_oid: Oid,
    #[serde(default)]
    pub output_digests: BTreeMap<String, String>,
    #[serde(default)]
    pub duration_ms: u64,
    pub recorded_at: i64,
    #[serde(default)]
    pub recorded_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedDiscoverEntry {
    pub entry: DiscoverCacheEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_tree_oid: Option<Oid>,
}

#[derive(Clone, Debug, Default)]
pub struct TapIndex {
    pub targets: BTreeMap<String, Vec<IndexedTargetTemplate>>,
    pub builds: BTreeMap<String, Vec<IndexedBuildEntry>>,
    pub discovers: BTreeMap<String, Vec<IndexedDiscoverEntry>>,
}

#[derive(Clone, Debug, Default)]
pub struct TapIndexUpdates {
    pub targets: Vec<IndexedTargetTemplate>,
    pub builds: Vec<IndexedBuildEntry>,
    pub discovers: Vec<IndexedDiscoverEntry>,
}

impl TapIndexUpdates {
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty() && self.builds.is_empty() && self.discovers.is_empty()
    }
}

// ============================================================================
// Compact string-interned disk representation (`<repo>/meta/tap-index.json`)
// ============================================================================

#[derive(Serialize, Deserialize)]
struct DiskTargetTemplate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ef: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    si: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rf: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ld: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mp: Vec<u32>,
    td: Oid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vt: Option<Oid>,
    #[serde(default)]
    st: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lp: Option<Observation>,
    #[serde(default)]
    dm: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bn: Option<String>,
    ts: i64,
    #[serde(default)]
    tm: i64,
}

#[derive(Serialize, Deserialize)]
struct DiskBuildEntry {
    bd: Oid,
    ef: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    si: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rf: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ld: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mp: Vec<u32>,
    vt: Oid,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    od: BTreeMap<String, String>,
    #[serde(default)]
    dm: u64,
    ts: i64,
    #[serde(default)]
    tm: i64,
}

#[derive(Serialize, Deserialize)]
struct DiskDiscoverEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ef: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    si: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rf: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ld: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mp: Vec<u32>,
    td: Oid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vt: Option<Oid>,
    tj: serde_json::Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ed: BTreeMap<String, String>,
    tm: i64,
}

#[derive(Serialize, Deserialize)]
struct TapIndexDisk {
    version: u32,
    path_pool: Vec<String>,
    #[serde(default)]
    targets: BTreeMap<String, Vec<DiskTargetTemplate>>,
    #[serde(default)]
    builds: BTreeMap<String, Vec<DiskBuildEntry>>,
    #[serde(default)]
    discovers: BTreeMap<String, Vec<DiskDiscoverEntry>>,
}

struct PathInterner {
    pool: Vec<String>,
    map: HashMap<String, u32>,
}

impl PathInterner {
    fn new() -> Self {
        Self {
            pool: Vec::new(),
            map: HashMap::new(),
        }
    }

    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.map.get(s) {
            return id;
        }
        let id = self.pool.len() as u32;
        self.pool.push(s.to_string());
        self.map.insert(s.to_string(), id);
        id
    }

    fn intern_vec(&mut self, items: &[String]) -> Vec<u32> {
        items.iter().map(|s| self.intern(s)).collect()
    }
}

fn resolve_pool(pool: &[String], ids: &[u32]) -> Vec<String> {
    ids.iter()
        .filter_map(|&id| pool.get(id as usize).cloned())
        .collect()
}

pub fn index_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("meta").join("tap-index.json")
}

impl TapIndex {
    /// Loads `<repo>/meta/tap-index.json` in a single file read. Returns an empty index if absent or unreadable.
    pub fn load(repo_dir: &Path) -> Self {
        let p = index_path(repo_dir);
        let Ok(bytes) = fs::read(&p) else {
            return Self::default();
        };
        let Ok(disk) = serde_json::from_slice::<TapIndexDisk>(&bytes) else {
            return Self::default();
        };
        if disk.version != TAP_INDEX_VERSION {
            return Self::default();
        }
        let pool = &disk.path_pool;
        let mut idx = Self::default();
        for (tname, list) in disk.targets {
            let mut out = Vec::with_capacity(list.len());
            for d in list {
                out.push(IndexedTargetTemplate {
                    target: tname.clone(),
                    extra_fingerprint: d.ef,
                    static_inputs: resolve_pool(pool, &d.si),
                    read_files: resolve_pool(pool, &d.rf),
                    listed_dirs: resolve_pool(pool, &d.ld),
                    missing_paths: resolve_pool(pool, &d.mp),
                    trace_digest: d.td,
                    verified_tree_oid: d.vt,
                    last_status: d.st,
                    last_pass: d.lp,
                    last_duration_ms: d.dm,
                    build_name: d.bn,
                    recorded_at: d.ts,
                    recorded_at_ms: d.tm,
                });
            }
            idx.targets.insert(tname, out);
        }
        for (bname, list) in disk.builds {
            let mut out = Vec::with_capacity(list.len());
            for d in list {
                out.push(IndexedBuildEntry {
                    name: bname.clone(),
                    build_digest: d.bd,
                    extra_fingerprint: d.ef,
                    static_inputs: resolve_pool(pool, &d.si),
                    read_files: resolve_pool(pool, &d.rf),
                    listed_dirs: resolve_pool(pool, &d.ld),
                    missing_paths: resolve_pool(pool, &d.mp),
                    verified_tree_oid: d.vt,
                    output_digests: d.od,
                    duration_ms: d.dm,
                    recorded_at: d.ts,
                    recorded_at_ms: d.tm,
                });
            }
            idx.builds.insert(bname, out);
        }
        for (dname, list) in disk.discovers {
            let mut out = Vec::with_capacity(list.len());
            for d in list {
                out.push(IndexedDiscoverEntry {
                    entry: DiscoverCacheEntry {
                        discover_name: dname.clone(),
                        trace_digest: d.td,
                        extra_fingerprint: d.ef,
                        static_inputs: resolve_pool(pool, &d.si),
                        read_files: resolve_pool(pool, &d.rf),
                        listed_dirs: resolve_pool(pool, &d.ld),
                        missing_paths: resolve_pool(pool, &d.mp),
                        targets_json: d.tj,
                        external_digests: d.ed,
                        recorded_at_ms: d.tm,
                    },
                    verified_tree_oid: d.vt,
                });
            }
            idx.discovers.insert(dname, out);
        }
        idx
    }

    pub fn apply_updates(&mut self, updates: TapIndexUpdates) {
        for item in updates.targets {
            let list = self.targets.entry(item.target.clone()).or_default();
            if let Some(pos) = list.iter().position(|e| {
                e.trace_digest == item.trace_digest && e.extra_fingerprint == item.extra_fingerprint
            }) {
                let prev = &list[pos];
                let merged_pass = item.last_pass.or_else(|| prev.last_pass.clone());
                let merged_build = item.build_name.or_else(|| prev.build_name.clone());
                let merged_dur = if item.last_duration_ms > 0 {
                    item.last_duration_ms
                } else {
                    prev.last_duration_ms
                };
                let merged_vt = item.verified_tree_oid.or(prev.verified_tree_oid);
                let keep_ts = item.recorded_at.max(prev.recorded_at);
                let keep_tms = item.recorded_at_ms.max(prev.recorded_at_ms);
                let merged_status = if item.recorded_at_ms >= prev.recorded_at_ms {
                    item.last_status
                } else {
                    prev.last_status.clone()
                };
                list[pos] = IndexedTargetTemplate {
                    target: item.target,
                    extra_fingerprint: item.extra_fingerprint,
                    static_inputs: item.static_inputs,
                    read_files: item.read_files,
                    listed_dirs: item.listed_dirs,
                    missing_paths: item.missing_paths,
                    trace_digest: item.trace_digest,
                    verified_tree_oid: merged_vt,
                    last_status: merged_status,
                    last_pass: merged_pass,
                    last_duration_ms: merged_dur,
                    build_name: merged_build,
                    recorded_at: keep_ts,
                    recorded_at_ms: keep_tms,
                };
            } else {
                list.push(item);
            }
            list.sort_by(|a, b| {
                b.recorded_at_ms
                    .cmp(&a.recorded_at_ms)
                    .then_with(|| b.recorded_at.cmp(&a.recorded_at))
            });
            list.truncate(MAX_TEMPLATES_PER_TARGET);
        }

        for item in updates.builds {
            let list = self.builds.entry(item.name.clone()).or_default();
            if let Some(pos) = list.iter().position(|e| {
                e.build_digest == item.build_digest && e.extra_fingerprint == item.extra_fingerprint
            }) {
                if item.recorded_at_ms >= list[pos].recorded_at_ms {
                    list[pos] = item;
                }
            } else {
                list.push(item);
            }
            list.sort_by(|a, b| {
                b.recorded_at_ms
                    .cmp(&a.recorded_at_ms)
                    .then_with(|| b.recorded_at.cmp(&a.recorded_at))
            });
            list.truncate(MAX_TEMPLATES_PER_BUILD);
        }

        for item in updates.discovers {
            let dname = item.entry.discover_name.clone();
            let list = self.discovers.entry(dname).or_default();
            if let Some(pos) = list.iter().position(|e| {
                e.entry.trace_digest == item.entry.trace_digest
                    && e.entry.extra_fingerprint == item.entry.extra_fingerprint
            }) {
                if item.entry.recorded_at_ms >= list[pos].entry.recorded_at_ms {
                    list[pos] = item;
                }
            } else {
                list.push(item);
            }
            list.sort_by(|a, b| b.entry.recorded_at_ms.cmp(&a.entry.recorded_at_ms));
            list.truncate(MAX_DISCOVERS_PER_SPEC);
        }
    }

    /// Merges `updates` into the latest on-disk `<repo>/meta/tap-index.json` and writes atomically.
    pub fn merge_and_save(repo_dir: &Path, updates: TapIndexUpdates) -> io::Result<()> {
        if updates.is_empty() && index_path(repo_dir).is_file() {
            return Ok(());
        }
        let mut merged = Self::load(repo_dir);
        merged.apply_updates(updates);
        merged.save_atomic(repo_dir)
    }

    pub fn save_atomic(&self, repo_dir: &Path) -> io::Result<()> {
        let meta_dir = repo_dir.join("meta");
        fs::create_dir_all(&meta_dir)?;

        let mut interner = PathInterner::new();
        let mut disk_targets = BTreeMap::new();
        for (tname, list) in &self.targets {
            let v: Vec<DiskTargetTemplate> = list
                .iter()
                .map(|t| DiskTargetTemplate {
                    ef: t.extra_fingerprint.clone(),
                    si: interner.intern_vec(&t.static_inputs),
                    rf: interner.intern_vec(&t.read_files),
                    ld: interner.intern_vec(&t.listed_dirs),
                    mp: interner.intern_vec(&t.missing_paths),
                    td: t.trace_digest,
                    vt: t.verified_tree_oid,
                    st: t.last_status.clone(),
                    lp: t.last_pass.clone(),
                    dm: t.last_duration_ms,
                    bn: t.build_name.clone(),
                    ts: t.recorded_at,
                    tm: t.recorded_at_ms,
                })
                .collect();
            disk_targets.insert(tname.clone(), v);
        }

        let mut disk_builds = BTreeMap::new();
        for (bname, list) in &self.builds {
            let v: Vec<DiskBuildEntry> = list
                .iter()
                .map(|b| DiskBuildEntry {
                    bd: b.build_digest,
                    ef: b.extra_fingerprint.clone(),
                    si: interner.intern_vec(&b.static_inputs),
                    rf: interner.intern_vec(&b.read_files),
                    ld: interner.intern_vec(&b.listed_dirs),
                    mp: interner.intern_vec(&b.missing_paths),
                    vt: b.verified_tree_oid,
                    od: b.output_digests.clone(),
                    dm: b.duration_ms,
                    ts: b.recorded_at,
                    tm: b.recorded_at_ms,
                })
                .collect();
            disk_builds.insert(bname.clone(), v);
        }

        let mut disk_discovers = BTreeMap::new();
        for (dname, list) in &self.discovers {
            let v: Vec<DiskDiscoverEntry> = list
                .iter()
                .map(|d| DiskDiscoverEntry {
                    ef: d.entry.extra_fingerprint.clone(),
                    si: interner.intern_vec(&d.entry.static_inputs),
                    rf: interner.intern_vec(&d.entry.read_files),
                    ld: interner.intern_vec(&d.entry.listed_dirs),
                    mp: interner.intern_vec(&d.entry.missing_paths),
                    td: d.entry.trace_digest,
                    vt: d.verified_tree_oid,
                    tj: d.entry.targets_json.clone(),
                    ed: d.entry.external_digests.clone(),
                    tm: d.entry.recorded_at_ms,
                })
                .collect();
            disk_discovers.insert(dname.clone(), v);
        }

        let disk = TapIndexDisk {
            version: TAP_INDEX_VERSION,
            path_pool: interner.pool,
            targets: disk_targets,
            builds: disk_builds,
            discovers: disk_discovers,
        };
        let data = serde_json::to_vec(&disk).map_err(io::Error::other)?;
        let final_path = index_path(repo_dir);
        let seq = INDEX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = meta_dir.join(format!(
            "tap-index.json.tmp.{}.{:x}.{seq}",
            std::process::id(),
            meta::process_nonce()
        ));
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)?;
            f.write_all(&data)?;
            f.sync_all()?;
        }
        crate::sys::atomic_replace(&tmp_path, &final_path)?;
        sync_dir(&meta_dir);
        Ok(())
    }

    /// Evaluates indexed templates for `target` against `tree_oid` and `extra_fp` purely in memory
    /// (with optional O(1) delta fast-hit via `diff_cache`).
    pub fn lookup_target(
        &self,
        store: &ObjectStore,
        tree_oid: &Oid,
        target: &str,
        extra_fp: &str,
        diff_cache: Option<&DiffAffectedCache>,
    ) -> io::Result<Option<(Observation, TraceTemplate, &'static str)>> {
        let Some(entries) = self.targets.get(target) else {
            return Ok(None);
        };
        for entry in entries {
            if entry.extra_fingerprint.as_deref() != Some(extra_fp) {
                continue;
            }
            let Some(ref pass_obs) = entry.last_pass else {
                continue;
            };
            // O(1) inverted-index delta fast path: if verified on `base_tree` and `target` is
            // mathematically unaffected by `diff(base_tree -> tree_oid)`, no tree walk is needed!
            if let (Some(base_tree), Some(dc)) = (&entry.verified_tree_oid, diff_cache) {
                if dc.can_fast_skip_target(base_tree, target) {
                    return Ok(Some((pass_obs.clone(), entry.to_trace_template(), "index_cache")));
                }
            }
            let eval = meta::compute_trace_digest(
                store,
                tree_oid,
                target,
                Some(extra_fp),
                &entry.static_inputs,
                &entry.read_files,
                &entry.listed_dirs,
                &entry.missing_paths,
            )?;
            if eval == entry.trace_digest {
                return Ok(Some((pass_obs.clone(), entry.to_trace_template(), "trace_cache")));
            }
        }
        Ok(None)
    }

    /// Evaluates indexed `[[discover]]` cache entries purely in memory (zero `read_dir`).
    pub fn lookup_discover<F>(
        &self,
        store: &ObjectStore,
        tree_oid: &Oid,
        discover_name: &str,
        extra_fp: &str,
        mut hash_external: F,
    ) -> io::Result<Option<DiscoverCacheEntry>>
    where
        F: FnMut(&Path) -> io::Result<Option<String>>,
    {
        let Some(entries) = self.discovers.get(discover_name) else {
            return Ok(None);
        };
        let key_target = format!("discover:{discover_name}");
        for item in entries {
            let entry = &item.entry;
            if entry.extra_fingerprint.as_deref() != Some(extra_fp) {
                continue;
            }
            let eval = meta::compute_trace_digest(
                store,
                tree_oid,
                &key_target,
                Some(extra_fp),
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
                return Ok(Some(entry.clone()));
            }
        }
        Ok(None)
    }

    /// Evaluates indexed `[[build]]` gating entries against `tree_oid`, `extra_fp`, and the active
    /// `BuildDirStamp` currently materialized on disk in `build_dir`.
    pub fn lookup_build_gate<F>(
        &self,
        store: &ObjectStore,
        tree_oid: &Oid,
        build_name: &str,
        extra_fp: &str,
        stamp: &BuildDirStamp,
        diff_cache: Option<&DiffAffectedCache>,
        mut hash_output: F,
    ) -> io::Result<Option<IndexedBuildEntry>>
    where
        F: FnMut(&Path) -> io::Result<Option<String>>,
    {
        if stamp.name != build_name || stamp.extra_fingerprint != extra_fp {
            return Ok(None);
        }
        let Some(entries) = self.builds.get(build_name) else {
            return Ok(None);
        };
        let key_target = format!("build:{build_name}");
        for entry in entries {
            if entry.build_digest != stamp.build_digest || entry.extra_fingerprint != extra_fp {
                continue;
            }
            let digest_ok = if let Some(dc) = diff_cache {
                if dc.can_fast_skip_build(&entry.verified_tree_oid, build_name) {
                    true
                } else {
                    let eval = meta::compute_trace_digest(
                        store,
                        tree_oid,
                        &key_target,
                        Some(extra_fp),
                        &entry.static_inputs,
                        &entry.read_files,
                        &entry.listed_dirs,
                        &entry.missing_paths,
                    )?;
                    eval == entry.build_digest
                }
            } else {
                let eval = meta::compute_trace_digest(
                    store,
                    tree_oid,
                    &key_target,
                    Some(extra_fp),
                    &entry.static_inputs,
                    &entry.read_files,
                    &entry.listed_dirs,
                    &entry.missing_paths,
                )?;
                eval == entry.build_digest
            };
            if !digest_ok {
                continue;
            }
            // Verify every declared output path still exists on disk with matching hash.
            let mut outputs_ok = true;
            for (out_path, expected_hash) in &stamp.output_digests {
                match hash_output(Path::new(out_path)) {
                    Ok(Some(actual)) if &actual == expected_hash => {}
                    _ => {
                        outputs_ok = false;
                        break;
                    }
                }
            }
            if outputs_ok {
                return Ok(Some(entry.clone()));
            }
        }
        Ok(None)
    }

    /// Returns the most recent passing/recorded build entry for `(build_name, extra_fp)` so
    /// incremental builds in a reused `stable_build_ws` can monotonically union their FUSE traces.
    pub fn latest_build_entry(&self, build_name: &str, extra_fp: &str) -> Option<&IndexedBuildEntry> {
        self.builds
            .get(build_name)?
            .iter()
            .find(|e| e.extra_fingerprint == extra_fp)
    }

    /// Returns best-effort historical duration for `target` (used to pick the fastest cluster representative).
    pub fn target_duration_hint(&self, target: &str) -> u64 {
        self.targets
            .get(target)
            .and_then(|v| v.first())
            .map_or(u64::MAX, |e| e.last_duration_ms)
    }
}

// ============================================================================
// Active build-directory stamp (`$GIV_TAP_BUILD_DIR/.giv-build-stamp-<name>.json`)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildDirStamp {
    pub name: String,
    pub build_digest: Oid,
    pub extra_fingerprint: String,
    pub tree_oid: Oid,
    #[serde(default)]
    pub output_digests: BTreeMap<String, String>,
    pub recorded_at_ms: i64,
}

fn sanitize_stamp_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 10);
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let h = Oid::hash_git_object(crate::oid::ObjKind::Blob, name.as_bytes()).short(8);
    format!("{out}-{h}")
}

pub fn build_stamp_path(build_dir: &Path, build_name: &str) -> PathBuf {
    build_dir.join(format!(".giv-build-stamp-{}.json", sanitize_stamp_name(build_name)))
}

pub fn read_build_stamp(build_dir: &Path, build_name: &str) -> Option<BuildDirStamp> {
    let bytes = fs::read(build_stamp_path(build_dir, build_name)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn remove_build_stamp(build_dir: &Path, build_name: &str) {
    let _ = fs::remove_file(build_stamp_path(build_dir, build_name));
}

pub fn write_build_stamp(build_dir: &Path, stamp: &BuildDirStamp) -> io::Result<()> {
    fs::create_dir_all(build_dir)?;
    let final_path = build_stamp_path(build_dir, &stamp.name);
    let seq = INDEX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = build_dir.join(format!(
        ".giv-build-stamp.tmp.{}.{:x}.{seq}",
        std::process::id(),
        meta::process_nonce()
    ));
    let data = serde_json::to_vec_pretty(stamp).map_err(io::Error::other)?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    crate::sys::atomic_replace(&tmp_path, &final_path)?;
    Ok(())
}

/// Monotonically unions two path lists, returning `(merged, truncated)`.
pub fn union_sorted_paths(a: &[String], b: &[String], cap: usize) -> (Vec<String>, bool) {
    let mut set: BTreeSet<String> = BTreeSet::new();
    for s in a.iter().chain(b.iter()) {
        set.insert(s.clone());
        if set.len() > cap {
            return (Vec::new(), true);
        }
    }
    (set.into_iter().collect(), false)
}

// ============================================================================
// In-memory Inverted `path -> targets/builds` Index
// ============================================================================

#[derive(Default)]
struct DepBuckets {
    exact_file: HashMap<String, Vec<usize>>,
    listed_dir: HashMap<String, Vec<usize>>,
    missing_path: HashMap<String, Vec<usize>>,
    static_prefix: HashMap<String, Vec<usize>>,
    root_wildcard: Vec<usize>,
}

impl DepBuckets {
    fn push_unique(map: &mut HashMap<String, Vec<usize>>, key: String, id: usize) {
        let v = map.entry(key).or_default();
        if v.last() != Some(&id) {
            v.push(id);
        }
    }

    fn add_template(
        &mut self,
        id: usize,
        static_inputs: &[String],
        read_files: &[String],
        listed_dirs: &[String],
        missing_paths: &[String],
    ) {
        for raw in static_inputs {
            let norm = normalize_path(raw);
            if norm.is_empty() {
                if self.root_wildcard.last() != Some(&id) {
                    self.root_wildcard.push(id);
                }
            } else {
                Self::push_unique(&mut self.static_prefix, norm, id);
            }
        }
        for raw in read_files {
            let norm = normalize_path(raw);
            if !norm.is_empty() {
                Self::push_unique(&mut self.exact_file, norm, id);
            }
        }
        for raw in listed_dirs {
            let norm = normalize_path(raw);
            Self::push_unique(&mut self.listed_dir, norm, id);
        }
        for raw in missing_paths {
            let norm = normalize_path(raw);
            if !norm.is_empty() {
                Self::push_unique(&mut self.missing_path, norm, id);
            }
        }
    }

    fn finalize(&mut self) {
        for v in self
            .exact_file
            .values_mut()
            .chain(self.listed_dir.values_mut())
            .chain(self.missing_path.values_mut())
            .chain(self.static_prefix.values_mut())
        {
            v.sort_unstable();
            v.dedup();
        }
        self.root_wildcard.sort_unstable();
        self.root_wildcard.dedup();
    }

    /// Returns all IDs affected by `diff`, guaranteeing 0 false negatives against `compute_trace_digest`.
    /// When `changed_dirs` (from `merge::diff_trees_detailed`) is supplied, `listed_dirs` and directory
    /// `missing_paths` checks are 100% exact — adding a file inside an existing subdir (e.g. `docs/n_1.md`)
    /// will NOT falsely trigger a root `listed_dirs[""]` entry!
    fn query_diff(
        &self,
        diff: &[TreeDiffEntry],
        changed_dirs: Option<&[String]>,
        out: &mut Vec<bool>,
        mut on_match: Option<&mut dyn FnMut(usize, &str)>,
    ) {
        if diff.is_empty() {
            return;
        }
        for &id in &self.root_wildcard {
            out[id] = true;
            if let Some(ref mut cb) = on_match {
                cb(id, &diff[0].path);
            }
        }
        for entry in diff {
            let p = normalize_path(&entry.path);
            if p.is_empty() {
                continue;
            }
            let is_add_del = entry.status == "A" || entry.status == "D";

            // 1. Exact file match (`read_files`), plus ancestor check on A/D (file <-> dir swap).
            if let Some(ids) = self.exact_file.get(&p) {
                for &id in ids {
                    out[id] = true;
                    if let Some(ref mut cb) = on_match {
                        cb(id, &p);
                    }
                }
            }
            if is_add_del {
                for_each_ancestor_dir(&p, |anc| {
                    if !anc.is_empty() {
                        if let Some(ids) = self.exact_file.get(anc) {
                            for &id in ids {
                                out[id] = true;
                                if let Some(ref mut cb) = on_match {
                                    cb(id, &p);
                                }
                            }
                        }
                    }
                });
            }

            // 2. Static inputs (Merkle subtree prefixes): any prefix of `p` matches.
            if !self.static_prefix.is_empty() {
                for_each_prefix(&p, |pref| {
                    if !pref.is_empty() {
                        if let Some(ids) = self.static_prefix.get(pref) {
                            for &id in ids {
                                out[id] = true;
                                if let Some(ref mut cb) = on_match {
                                    cb(id, &p);
                                }
                            }
                        }
                    }
                });
            }

            // 3. Negative deps (`missing_paths`): exact match on `p`; when `changed_dirs` is unavailable,
            //    conservatively check all prefixes on A/D.
            if !self.missing_path.is_empty() {
                if is_add_del && changed_dirs.is_none() {
                    for_each_prefix(&p, |pref| {
                        if !pref.is_empty() {
                            if let Some(ids) = self.missing_path.get(pref) {
                                for &id in ids {
                                    out[id] = true;
                                    if let Some(ref mut cb) = on_match {
                                        cb(id, &p);
                                    }
                                }
                            }
                        }
                    });
                } else if let Some(ids) = self.missing_path.get(&p) {
                    for &id in ids {
                        out[id] = true;
                        if let Some(ref mut cb) = on_match {
                            cb(id, &p);
                        }
                    }
                }
            }

            // 4. Shallow directory listings (`listed_dirs`): conservative ancestor walk when `changed_dirs` is None.
            if is_add_del && changed_dirs.is_none() && !self.listed_dir.is_empty() {
                for_each_ancestor_dir(&p, |anc| {
                    if let Some(ids) = self.listed_dir.get(anc) {
                        for &id in ids {
                            out[id] = true;
                            if let Some(ref mut cb) = on_match {
                                cb(id, &p);
                            }
                        }
                    }
                });
            }
        }

        // Exact shallow-dir and created/deleted-dir negative-dep matching using `changed_dirs`.
        if let Some(dirs) = changed_dirs {
            for raw_d in dirs {
                let d = normalize_path(raw_d);
                if let Some(ids) = self.listed_dir.get(&d) {
                    let label = if d.is_empty() { "." } else { d.as_str() };
                    for &id in ids {
                        out[id] = true;
                        if let Some(ref mut cb) = on_match {
                            cb(id, label);
                        }
                    }
                }
                if !d.is_empty() {
                    if let Some(ids) = self.missing_path.get(&d) {
                        for &id in ids {
                            out[id] = true;
                            if let Some(ref mut cb) = on_match {
                                cb(id, &d);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[derive(Default)]
pub struct InvertedPathIndex {
    target_names: Vec<String>,
    build_names: Vec<String>,
    target_buckets: DepBuckets,
    build_buckets: DepBuckets,
    build_to_targets: HashMap<usize, Vec<usize>>,
}

#[derive(Clone, Debug, Default)]
pub struct AffectedSet {
    pub targets: HashSet<String>,
    pub builds: HashSet<String>,
}

impl InvertedPathIndex {
    pub fn from_index(index: &TapIndex) -> Self {
        let mut inv = Self::default();
        let mut build_id_by_name: HashMap<String, usize> = HashMap::new();

        for (bname, entries) in &index.builds {
            let bid = inv.build_names.len();
            inv.build_names.push(bname.clone());
            build_id_by_name.insert(bname.clone(), bid);
            for e in entries {
                inv.build_buckets.add_template(
                    bid,
                    &e.static_inputs,
                    &e.read_files,
                    &e.listed_dirs,
                    &e.missing_paths,
                );
            }
        }

        for (tname, entries) in &index.targets {
            let tid = inv.target_names.len();
            inv.target_names.push(tname.clone());
            let mut linked_builds = HashSet::new();
            for e in entries {
                inv.target_buckets.add_template(
                    tid,
                    &e.static_inputs,
                    &e.read_files,
                    &e.listed_dirs,
                    &e.missing_paths,
                );
                if let Some(ref b) = e.build_name {
                    linked_builds.insert(b.clone());
                }
            }
            for b in linked_builds {
                if let Some(&bid) = build_id_by_name.get(&b) {
                    inv.build_to_targets.entry(bid).or_default().push(tid);
                }
            }
        }

        inv.target_buckets.finalize();
        inv.build_buckets.finalize();
        inv
    }

    #[allow(dead_code)]
    pub fn affected_for_diff(&self, diff: &[TreeDiffEntry]) -> AffectedSet {
        self.affected_for_detailed_diff(diff, None)
    }

    pub fn affected_for_detailed_diff(
        &self,
        diff: &[TreeDiffEntry],
        changed_dirs: Option<&[String]>,
    ) -> AffectedSet {
        let mut t_hit = vec![false; self.target_names.len()];
        let mut b_hit = vec![false; self.build_names.len()];

        self.target_buckets.query_diff(diff, changed_dirs, &mut t_hit, None);
        self.build_buckets.query_diff(diff, changed_dirs, &mut b_hit, None);

        // Propagate affected builds -> dependent targets.
        for (bid, &hit) in b_hit.iter().enumerate() {
            if hit {
                if let Some(tids) = self.build_to_targets.get(&bid) {
                    for &tid in tids {
                        t_hit[tid] = true;
                    }
                }
            }
        }

        let mut out = AffectedSet::default();
        for (tid, &hit) in t_hit.iter().enumerate() {
            if hit {
                out.targets.insert(self.target_names[tid].clone());
            }
        }
        for (bid, &hit) in b_hit.iter().enumerate() {
            if hit {
                out.builds.insert(self.build_names[bid].clone());
            }
        }
        out
    }

    pub fn indexed_target_count(&self) -> usize {
        self.target_names.len()
    }

    pub fn indexed_build_count(&self) -> usize {
        self.build_names.len()
    }
}

/// Precomputed affected sets for the most common `verified_tree_oid`s in `TapIndex` against
/// the current run's `cur_tree_oid`. Enables O(1) cache hits for all unaffected targets/builds.
pub struct DiffAffectedCache {
    by_base: HashMap<Oid, AffectedSet>,
}

impl DiffAffectedCache {
    pub fn build(
        store: &ObjectStore,
        cur_tree_oid: &Oid,
        index: &TapIndex,
        inverted: &InvertedPathIndex,
    ) -> Self {
        let mut counts: HashMap<Oid, usize> = HashMap::new();
        for entries in index.targets.values() {
            for e in entries {
                if e.last_pass.is_some() {
                    if let Some(vt) = e.verified_tree_oid {
                        *counts.entry(vt).or_insert(0) += 1;
                    }
                }
            }
        }
        for entries in index.builds.values() {
            for e in entries {
                *counts.entry(e.verified_tree_oid).or_insert(0) += 1;
            }
        }
        let mut ranked: Vec<(Oid, usize)> = counts.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1));
        ranked.truncate(MAX_DELTA_BASE_TREES);

        let mut by_base = HashMap::with_capacity(ranked.len());
        for (base_tree, _) in ranked {
            if base_tree == *cur_tree_oid {
                by_base.insert(base_tree, AffectedSet::default());
                continue;
            }
            if let Ok((diff, dirs)) = merge::diff_trees_detailed(store, Some(&base_tree), Some(cur_tree_oid)) {
                let aff = inverted.affected_for_detailed_diff(&diff, Some(&dirs));
                by_base.insert(base_tree, aff);
            }
        }
        Self { by_base }
    }

    pub fn can_fast_skip_target(&self, base_tree: &Oid, target: &str) -> bool {
        self.by_base
            .get(base_tree)
            .is_some_and(|a| !a.targets.contains(target))
    }

    pub fn can_fast_skip_build(&self, base_tree: &Oid, build: &str) -> bool {
        self.by_base
            .get(base_tree)
            .is_some_and(|a| !a.builds.contains(build))
    }
}

// ============================================================================
// Trace Dependency Pruning (`compute_suspects` & `next_pruned_probe`)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SuspectAnalysis {
    pub pruned: bool,
    /// `"trace_pruned"` | `"incomplete_trace_coverage"` | `"no_suspects_matched"`
    pub reason: String,
    pub total_steps: usize,
    /// 1-based step indices `1..=total_steps` into `chain` (`chain[i-1] -> chain[i]`).
    pub suspects: Vec<usize>,
    pub skipped_steps: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub matched_paths: BTreeMap<usize, Vec<String>>,
}

/// Analyzes commit chain `H[0], H[1], ..., H[N]` to prune steps whose tree diffs do not intersect
/// the recorded Constructive Trace dependencies of `target_names` (union of passing & failing traces,
/// associated `[[build]]` inputs/traces, and the TAP config file).
///
/// Falls back conservatively (`pruned = false`, all steps suspect) whenever any failing target or
/// its prerequisite `[[build]]` lacks trace/input coverage.
#[allow(clippy::too_many_arguments)]
pub fn compute_suspects(
    store: &ObjectStore,
    meta: &MetaStore,
    index: &TapIndex,
    config_source: Option<&str>,
    target_names: &[String],
    target_builds: &HashMap<String, Option<String>>,
    build_inputs: &HashMap<String, Vec<String>>,
    chain: &[Oid],
) -> io::Result<SuspectAnalysis> {
    let total_steps = chain.len().saturating_sub(1);
    if total_steps == 0 || target_names.is_empty() {
        return Ok(SuspectAnalysis {
            pruned: false,
            reason: "empty_input".into(),
            total_steps,
            suspects: (1..=total_steps).collect(),
            skipped_steps: 0,
            matched_paths: BTreeMap::new(),
        });
    }

    let mut buckets = DepBuckets::default();
    let mut coverage_complete = true;

    // Any commit modifying the active repo-relative TAP config file is always a suspect.
    if let Some(cfg) = config_source {
        let norm = normalize_path(cfg);
        if !norm.is_empty() && !cfg.starts_with('/') {
            buckets.add_template(0, &[], &[norm], &[], &[]);
        }
    }

    let mut needed_builds: BTreeSet<String> = BTreeSet::new();

    for tname in target_names {
        let mut target_covered = false;

        // Collect recent templates from TapIndex (covering BOTH passing T_good and failing T_bad!).
        if let Some(entries) = index.targets.get(tname) {
            if !entries.is_empty() {
                target_covered = true;
                for e in entries.iter().take(4) {
                    buckets.add_template(
                        0,
                        &e.static_inputs,
                        &e.read_files,
                        &e.listed_dirs,
                        &e.missing_paths,
                    );
                    if let Some(ref b) = e.build_name {
                        needed_builds.insert(b.clone());
                    }
                }
            }
        }

        // Fallback to legacy per-target `meta/tap-traces/` directory if not yet in TapIndex.
        if !target_covered {
            let legacy = load_legacy_target_templates(meta, tname, 4);
            if !legacy.is_empty() {
                target_covered = true;
                for tmpl in &legacy {
                    buckets.add_template(
                        0,
                        &tmpl.static_inputs,
                        &tmpl.read_files,
                        &tmpl.listed_dirs,
                        &tmpl.missing_paths,
                    );
                }
            }
        }

        // Track build dependency from current config (handles `build_failed` targets like `ctest:<discover>` too).
        if let Some(Some(bname)) = target_builds.get(tname) {
            needed_builds.insert(bname.clone());
            if tname.ends_with(":<discover>") {
                // Discover failed because build failed -> build's deps define full coverage!
                target_covered = true;
            }
        }

        if !target_covered {
            coverage_complete = false;
            break;
        }
    }

    // Include prerequisite `[[build]]` dependencies (explicit inputs and/or recorded build traces).
    if coverage_complete {
        for bname in &needed_builds {
            let mut build_covered = false;
            if let Some(inputs) = build_inputs.get(bname) {
                if !inputs.is_empty() {
                    build_covered = true;
                    buckets.add_template(0, inputs, &[], &[], &[]);
                }
            }
            if let Some(entries) = index.builds.get(bname) {
                if !entries.is_empty() {
                    build_covered = true;
                    for e in entries.iter().take(4) {
                        buckets.add_template(
                            0,
                            &e.static_inputs,
                            &e.read_files,
                            &e.listed_dirs,
                            &e.missing_paths,
                        );
                    }
                }
            }
            if !build_covered {
                coverage_complete = false;
                break;
            }
        }
    }

    if !coverage_complete {
        return Ok(SuspectAnalysis {
            pruned: false,
            reason: "incomplete_trace_coverage".into(),
            total_steps,
            suspects: (1..=total_steps).collect(),
            skipped_steps: 0,
            matched_paths: BTreeMap::new(),
        });
    }

    buckets.finalize();

    // Resolve trees once and diff adjacent steps `chain[i-1] -> chain[i]`.
    let mut trees = Vec::with_capacity(chain.len());
    for oid in chain {
        trees.push(store.commit_tree(oid)?);
    }

    let mut suspects = Vec::new();
    let mut matched_paths: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for step in 1..=total_steps {
        let (diff, dirs) = merge::diff_trees_detailed(store, Some(&trees[step - 1]), Some(&trees[step]))?;
        let mut hit = vec![false; 1];
        let mut samples: Vec<String> = Vec::new();
        {
            let mut cb = |_id: usize, p: &str| {
                if samples.len() < 8 && !samples.iter().any(|x| x == p) {
                    samples.push(p.to_string());
                }
            };
            buckets.query_diff(&diff, Some(&dirs), &mut hit, Some(&mut cb));
        }
        if hit[0] {
            suspects.push(step);
            if !samples.is_empty() {
                matched_paths.insert(step, samples);
            }
        }
    }

    if suspects.is_empty() {
        return Ok(SuspectAnalysis {
            pruned: false,
            reason: "no_suspects_matched".into(),
            total_steps,
            suspects: Vec::new(),
            skipped_steps: 0,
            matched_paths,
        });
    }

    let skipped_steps = total_steps.saturating_sub(suspects.len());
    Ok(SuspectAnalysis {
        pruned: true,
        reason: "trace_pruned".into(),
        total_steps,
        suspects,
        skipped_steps,
        matched_paths,
    })
}

fn load_legacy_target_templates(meta: &MetaStore, target: &str, max_files: usize) -> Vec<TraceTemplate> {
    let dir = meta.tap_traces_dir_for_target(target);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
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
    files.truncate(max_files);
    let mut out = Vec::new();
    for (_, p) in files {
        if let Ok(bytes) = fs::read(&p) {
            if let Ok(tmpl) = serde_json::from_slice::<TraceTemplate>(&bytes) {
                if tmpl.target == target {
                    out.push(tmpl);
                }
            }
        }
    }
    out
}

/// Selects the next probe index strictly inside `(lo, hi)` given a sorted ascending list of
/// suspect indices `suspects` (1-based steps where `lo` is known good and `hi` is known bad).
///
/// Guarantees:
/// - Always returns `p` with `lo < p < hi` whenever `hi - lo > 1` (strict convergence).
/// - When `suspects` contains 1 candidate `k`:
///   - If `k == hi`, probes `hi - 1` directly to prove `PASS(hi - 1) && FAIL(hi)`.
///   - If `lo < k < hi`, probes `k` first to narrow straight to `k`.
/// - When `suspects` has >= 2 candidates in `(lo, hi]`, bisects over the suspect list.
/// - When no suspects fall in `(lo, hi]` (e.g. untracked external dependency broke a non-suspect),
///   seamlessly falls back to standard midpoint `lo + (hi - lo) / 2`.
pub fn next_pruned_probe(lo: usize, hi: usize, suspects: &[usize]) -> usize {
    debug_assert!(hi > lo + 1);
    let cand: Vec<usize> = suspects
        .iter()
        .copied()
        .filter(|&i| i > lo && i <= hi)
        .collect();
    if cand.is_empty() {
        return lo + (hi - lo) / 2;
    }
    if cand.len() == 1 {
        let k = cand[0];
        if k == hi {
            return hi - 1;
        }
        return k;
    }
    // `cand` has >= 2 strictly ascending elements <= hi; `(len - 1) / 2 < len - 1`,
    // so `cand[mid_idx] < cand[len - 1] <= hi`, guaranteeing `lo < probe < hi`.
    let mid_idx = (cand.len() - 1) / 2;
    cand[mid_idx]
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn diff_entry(path: &str, status: &str) -> TreeDiffEntry {
        TreeDiffEntry {
            path: path.into(),
            status: status.into(),
            old_oid: None,
            new_oid: None,
            old_mode: None,
            new_mode: None,
        }
    }

    fn mk_target(
        name: &str,
        static_inputs: &[&str],
        read_files: &[&str],
        listed_dirs: &[&str],
        missing_paths: &[&str],
        build_name: Option<&str>,
    ) -> IndexedTargetTemplate {
        IndexedTargetTemplate {
            target: name.into(),
            extra_fingerprint: Some("fp1".into()),
            static_inputs: static_inputs.iter().map(|s| (*s).into()).collect(),
            read_files: read_files.iter().map(|s| (*s).into()).collect(),
            listed_dirs: listed_dirs.iter().map(|s| (*s).into()).collect(),
            missing_paths: missing_paths.iter().map(|s| (*s).into()).collect(),
            trace_digest: Oid::ZERO,
            verified_tree_oid: Some(Oid::ZERO),
            last_status: "pass".into(),
            last_pass: None,
            last_duration_ms: 10,
            build_name: build_name.map(str::to_string),
            recorded_at: 100,
            recorded_at_ms: 100_000,
        }
    }

    #[test]
    fn inverted_index_handles_read_listed_missing_static_and_build_propagation() {
        let mut idx = TapIndex::default();
        idx.apply_updates(TapIndexUpdates {
            targets: vec![
                mk_target("t_alpha", &[], &["lib/alpha.py", "tests/a.py"], &["lib"], &["lib/override.py"], None),
                mk_target("t_beta", &["pkg/beta"], &["tests/b.py"], &[], &["cfg/nested/x.json"], None),
                mk_target("t_cpp", &[], &["fixtures/data.txt"], &[], &[], Some("cmake")),
                mk_target("t_root", &["."], &[], &[], &[], None),
            ],
            builds: vec![IndexedBuildEntry {
                name: "cmake".into(),
                build_digest: Oid::ZERO,
                extra_fingerprint: "bfp".into(),
                static_inputs: vec!["cpp/src".into()],
                read_files: vec!["CMakeLists.txt".into()],
                listed_dirs: vec![],
                missing_paths: vec![],
                verified_tree_oid: Oid::ZERO,
                output_digests: BTreeMap::new(),
                duration_ms: 100,
                recorded_at: 100,
                recorded_at_ms: 100_000,
            }],
            discovers: vec![],
        });

        let inv = InvertedPathIndex::from_index(&idx);

        // 1. Modifying an untouched sibling in `listed_dirs` ("lib/beta.py" status=M) MUST NOT invalidate `t_alpha`.
        let aff = inv.affected_for_diff(&[diff_entry("lib/beta.py", "M")]);
        assert!(!aff.targets.contains("t_alpha"), "shallow listed_dirs must ignore sibling M: {aff:?}");
        assert!(aff.targets.contains("t_root"), "root wildcard must match any non-empty diff");

        // 2. Adding a new file in `listed_dirs` ("lib/gamma.py" status=A) MUST invalidate `t_alpha`.
        let aff = inv.affected_for_diff(&[diff_entry("lib/gamma.py", "A")]);
        assert!(aff.targets.contains("t_alpha"), "adding sibling in listed_dirs must invalidate");
        assert!(!aff.targets.contains("t_beta"));
        assert!(!aff.targets.contains("t_cpp"));

        // 3. Adding a previously missing negative-dep path ("lib/override.py" status=A) invalidates `t_alpha`.
        let aff = inv.affected_for_diff(&[diff_entry("lib/override.py", "A")]);
        assert!(aff.targets.contains("t_alpha"));

        // 4. Adding a file under a nested directory that matches a negative-dep prefix (`cfg/nested/x.json` via `cfg/nested/x.json/sub`).
        let aff = inv.affected_for_diff(&[diff_entry("cfg/nested/x.json/sub", "A")]);
        assert!(aff.targets.contains("t_beta"));

        // 5. Editing inside `static_inputs` directory ("pkg/beta/sub/file.ts" status=M) invalidates `t_beta`.
        let aff = inv.affected_for_diff(&[diff_entry("pkg/beta/sub/file.ts", "M")]);
        assert!(aff.targets.contains("t_beta"));
        assert!(!aff.targets.contains("t_alpha"));

        // 6. Editing a `[[build]]` input ("cpp/src/math.cc" status=M) marks BOTH build `"cmake"` AND dependent target `"t_cpp"`.
        let aff = inv.affected_for_diff(&[diff_entry("cpp/src/math.cc", "M")]);
        assert!(aff.builds.contains("cmake"));
        assert!(aff.targets.contains("t_cpp"));
        assert!(!aff.targets.contains("t_alpha"));
        assert!(!aff.targets.contains("t_beta"));
    }

    #[test]
    fn tap_index_disk_roundtrip_interns_paths_and_merges_concurrent_updates() {
        let tmp = std::env::temp_dir().join(format!(
            "giv-tap-index-test-{}-{}",
            std::process::id(),
            meta::now_unix_ms()
        ));
        fs::create_dir_all(tmp.join("meta")).unwrap();

        let t1 = mk_target("t1", &["src"], &["src/a.rs", "src/shared.rs"], &["src"], &[], None);
        let t2 = mk_target("t2", &["src"], &["src/b.rs", "src/shared.rs"], &["src"], &[], None);

        TapIndex::merge_and_save(
            &tmp,
            TapIndexUpdates {
                targets: vec![t1],
                builds: vec![],
                discovers: vec![],
            },
        )
        .unwrap();
        TapIndex::merge_and_save(
            &tmp,
            TapIndexUpdates {
                targets: vec![t2],
                builds: vec![],
                discovers: vec![],
            },
        )
        .unwrap();

        let reloaded = TapIndex::load(&tmp);
        assert_eq!(reloaded.targets.len(), 2);
        assert_eq!(reloaded.targets["t1"][0].read_files, vec!["src/a.rs", "src/shared.rs"]);
        assert_eq!(reloaded.targets["t2"][0].read_files, vec!["src/b.rs", "src/shared.rs"]);

        // Verify string interning deduplicated `"src"` and `"src/shared.rs"` in path_pool.
        let disk: TapIndexDisk = serde_json::from_slice(&fs::read(index_path(&tmp)).unwrap()).unwrap();
        assert_eq!(disk.path_pool.len(), 4, "expected 4 unique paths, got {:?}", disk.path_pool);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn next_pruned_probe_converges_and_handles_adversarial_untracked_culprit() {
        // Exhaustively test every culprit position `1..=32` under both accurate suspects and adversarial suspects!
        let n = 32usize;
        for true_culprit in 1..=n {
            for suspects in [
                vec![true_culprit],
                vec![1, true_culprit, n].into_iter().collect::<BTreeSet<_>>().into_iter().collect(),
                // Adversarial: suspect list completely misses `true_culprit`!
                vec![if true_culprit == 19 { 7 } else { 19 }],
                vec![],
            ] {
                let mut lo = 0usize;
                let mut hi = n;
                let mut steps = 0usize;
                while lo + 1 < hi {
                    let p = next_pruned_probe(lo, hi, &suspects);
                    assert!(p > lo && p < hi, "probe {p} out of ({lo}, {hi}) for suspects={suspects:?}");
                    steps += 1;
                    assert!(steps <= 12, "too many steps for culprit={true_culprit} suspects={suspects:?}");
                    if p < true_culprit {
                        lo = p;
                    } else {
                        hi = p;
                    }
                }
                assert_eq!(hi, true_culprit, "wrong culprit for suspects={suspects:?}");
                if suspects == vec![true_culprit] {
                    assert!(steps <= 2, "single exact suspect should finish in <=2 probes, took {steps}");
                }
            }
        }
    }

    #[test]
    fn compute_suspects_and_build_gate_soundness_over_real_object_store() {
        use crate::meta::RepoConfig;
        use crate::store::{CommitObj, EntryKind, TreePatch};

        let tmp = std::env::temp_dir().join(format!(
            "giv-tap-suspects-test-{}-{}",
            std::process::id(),
            meta::now_unix_ms()
        ));
        fs::create_dir_all(tmp.join("objects")).unwrap();
        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let meta = MetaStore::init(&tmp, RepoConfig::default()).unwrap();
        let empty_tree = store.empty_tree_oid().unwrap();

        let commit_files = |parent: Option<Oid>, base_tree: Option<Oid>, patches: Vec<(&str, &str)>| -> (Oid, Oid) {
            let mut tree_patches = Vec::new();
            for (path, content) in patches {
                let blob = store.write_blob(content.as_bytes()).unwrap();
                tree_patches.push(TreePatch::Set {
                    path: path.as_bytes().to_vec(),
                    kind: EntryKind::File,
                    oid: blob,
                    size: content.len() as u64,
                });
            }
            let tree = store.patch_tree(base_tree.unwrap_or(empty_tree), &tree_patches).unwrap();
            let cid = store
                .write_commit(&CommitObj {
                    tree,
                    parents: parent.into_iter().collect(),
                    author: "Tester <t@example.com> 1000 +0000".into(),
                    committer: "Tester <t@example.com> 1000 +0000".into(),
                    message: "test commit\n".into(),
                    extra_headers: vec![],
                })
                .unwrap();
            (cid, tree)
        };

        let (c0, t0) = commit_files(
            None,
            None,
            vec![
                ("src/a.py", "A=1\n"),
                ("src/b.py", "B=1\n"),
                ("cpp/lib.cc", "int f(){return 1;}\n"),
                ("docs/readme.md", "hi\n"),
                (".giv-tap.toml", "[defaults]\n"),
            ],
        );
        let (c1, t1) = commit_files(Some(c0), Some(t0), vec![("docs/readme.md", "hi 1\n")]);
        let (c2, t2) = commit_files(Some(c1), Some(t1), vec![("src/a.py", "A=BROKEN\n")]);
        let (c3, t3) = commit_files(Some(c2), Some(t2), vec![("src/b.py", "B=2\n")]);
        let (c4, t4) = commit_files(Some(c3), Some(t3), vec![("cpp/lib.cc", "int f(){return 2;}\n")]);
        let (c5, t5) = commit_files(Some(c4), Some(t4), vec![("docs/new_doc.md", "added inside existing docs/\n")]);
        let (c6, _t6) = commit_files(Some(c5), Some(t5), vec![(".giv-tap.toml", "[defaults]\njobs=2\n")]);
        let chain = vec![c0, c1, c2, c3, c4, c5, c6];

        let pass_obs = Observation {
            id: "obs_1".into(),
            tree_oid: t0,
            input_digest: None,
            input_paths: vec![],
            snapshot_id: None,
            change_id: None,
            target: "test_a".into(),
            status: "pass".into(),
            duration_ms: 10,
            recorded_at: 100,
            recorded_at_ms: 100_000,
            meta: serde_json::json!({}),
        };
        let td_a = meta::compute_trace_digest(
            &store,
            &t0,
            "test_a",
            Some("fp_a"),
            &[],
            &["src/a.py".into()],
            &["".into(), "src".into()],
            &[],
        )
        .unwrap();
        let bd_cpp = meta::compute_trace_digest(
            &store,
            &t0,
            "build:cpp_build",
            Some("bfp_cpp"),
            &["cpp".into()],
            &[],
            &[],
            &[],
        )
        .unwrap();

        let mut idx = TapIndex::default();
        idx.apply_updates(TapIndexUpdates {
            targets: vec![
                IndexedTargetTemplate {
                    target: "test_a".into(),
                    extra_fingerprint: Some("fp_a".into()),
                    static_inputs: vec![],
                    read_files: vec!["src/a.py".into()],
                    listed_dirs: vec!["".into(), "src".into()],
                    missing_paths: vec![],
                    trace_digest: td_a,
                    verified_tree_oid: Some(t0),
                    last_status: "pass".into(),
                    last_pass: Some(pass_obs.clone()),
                    last_duration_ms: 10,
                    build_name: None,
                    recorded_at: 100,
                    recorded_at_ms: 100_000,
                },
                IndexedTargetTemplate {
                    target: "test_cpp".into(),
                    extra_fingerprint: Some("fp_cpp".into()),
                    static_inputs: vec![],
                    read_files: vec!["docs/fixture.txt".into()],
                    listed_dirs: vec![],
                    missing_paths: vec![],
                    trace_digest: Oid::ZERO,
                    verified_tree_oid: Some(t0),
                    last_status: "pass".into(),
                    last_pass: Some(pass_obs),
                    last_duration_ms: 15,
                    build_name: Some("cpp_build".into()),
                    recorded_at: 100,
                    recorded_at_ms: 100_000,
                },
            ],
            builds: vec![IndexedBuildEntry {
                name: "cpp_build".into(),
                build_digest: bd_cpp,
                extra_fingerprint: "bfp_cpp".into(),
                static_inputs: vec!["cpp".into()],
                read_files: vec![],
                listed_dirs: vec![],
                missing_paths: vec![],
                verified_tree_oid: t0,
                output_digests: BTreeMap::new(),
                duration_ms: 50,
                recorded_at: 100,
                recorded_at_ms: 100_000,
            }],
            discovers: vec![],
        });

        // 1. O(1) index_cache fast-hit on t1 (only docs/readme.md changed) for `test_a`!
        let inv = InvertedPathIndex::from_index(&idx);
        let dc_t1 = DiffAffectedCache::build(&store, &t1, &idx, &inv);
        let (_, _, mode) = idx
            .lookup_target(&store, &t1, "test_a", "fp_a", Some(&dc_t1))
            .unwrap()
            .expect("expected cache hit on t1");
        assert_eq!(mode, "index_cache");

        // On t2 (`src/a.py` changed), `test_a` must MISS!
        let dc_t2 = DiffAffectedCache::build(&store, &t2, &idx, &inv);
        assert!(idx.lookup_target(&store, &t2, "test_a", "fp_a", Some(&dc_t2)).unwrap().is_none());

        // 2. Suspect pruning for `test_a` (which lists repo root `""` AND `"src"`):
        //    only step 2 (`src/a.py`) and step 6 (`.giv-tap.toml`) are suspects!
        //    Step 5 (`docs/new_doc.md` added inside existing `docs/`) MUST NOT trigger `listed_dirs[""]`!
        let empty_tb = HashMap::new();
        let empty_bi = HashMap::new();
        let an = compute_suspects(
            &store,
            &meta,
            &idx,
            Some(".giv-tap.toml"),
            &["test_a".into()],
            &empty_tb,
            &empty_bi,
            &chain,
        )
        .unwrap();
        assert!(an.pruned);
        assert_eq!(an.suspects, vec![2, 6]);
        assert_eq!(an.skipped_steps, 4);

        // 3. Suspect pruning for `test_cpp` (depends on `cpp_build`): step 4 (`cpp/lib.cc`) and step 6 (config)!
        let an_cpp = compute_suspects(
            &store,
            &meta,
            &idx,
            Some(".giv-tap.toml"),
            &["test_cpp".into()],
            &empty_tb,
            &empty_bi,
            &chain,
        )
        .unwrap();
        assert!(an_cpp.pruned);
        assert_eq!(an_cpp.suspects, vec![4, 6]);

        // 4. Incomplete coverage fallback for unknown target -> `pruned == false`, all steps suspect.
        let an_unk = compute_suspects(
            &store,
            &meta,
            &idx,
            Some(".giv-tap.toml"),
            &["brand_new_target".into()],
            &empty_tb,
            &empty_bi,
            &chain,
        )
        .unwrap();
        assert!(!an_unk.pruned);
        assert_eq!(an_unk.reason, "incomplete_trace_coverage");
        assert_eq!(an_unk.suspects, vec![1, 2, 3, 4, 5, 6]);

        // 5. Build-dir stamp gate verification:
        //    - Valid stamp on t1 -> HIT (build skipped)
        //    - Stale/switched build-dir stamp (wrong build_digest) -> MISS
        //    - Changed cpp input (t4) -> MISS
        //    - Missing declared output file -> MISS
        let out_file = tmp.join("build_out.bin");
        fs::write(&out_file, b"binary-v1").unwrap();
        let out_hash = Oid::hash_git_object(crate::oid::ObjKind::Blob, b"binary-v1").to_hex();
        let mut out_map = BTreeMap::new();
        out_map.insert(out_file.to_string_lossy().into_owned(), out_hash.clone());
        let valid_stamp = BuildDirStamp {
            name: "cpp_build".into(),
            build_digest: bd_cpp,
            extra_fingerprint: "bfp_cpp".into(),
            tree_oid: t0,
            output_digests: out_map,
            recorded_at_ms: 100_000,
        };
        let hash_out = |p: &Path| -> io::Result<Option<String>> {
            match fs::read(p) {
                Ok(b) => Ok(Some(Oid::hash_git_object(crate::oid::ObjKind::Blob, &b).to_hex())),
                Err(_) => Ok(None),
            }
        };
        assert!(idx
            .lookup_build_gate(&store, &t1, "cpp_build", "bfp_cpp", &valid_stamp, Some(&dc_t1), hash_out)
            .unwrap()
            .is_some());
        let dc_t4 = DiffAffectedCache::build(&store, &t4, &idx, &inv);
        assert!(idx
            .lookup_build_gate(&store, &t4, "cpp_build", "bfp_cpp", &valid_stamp, Some(&dc_t4), hash_out)
            .unwrap()
            .is_none());
        let wrong_stamp = BuildDirStamp {
            build_digest: Oid::ZERO,
            ..valid_stamp.clone()
        };
        assert!(idx
            .lookup_build_gate(&store, &t1, "cpp_build", "bfp_cpp", &wrong_stamp, Some(&dc_t1), hash_out)
            .unwrap()
            .is_none());
        fs::remove_file(&out_file).unwrap();
        assert!(idx
            .lookup_build_gate(&store, &t1, "cpp_build", "bfp_cpp", &valid_stamp, Some(&dc_t1), hash_out)
            .unwrap()
            .is_none());

        let _ = fs::remove_dir_all(&tmp);
    }
}
