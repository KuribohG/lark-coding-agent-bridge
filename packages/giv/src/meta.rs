//! Repository metadata: refs, monotonic main revision counter, stable ChangeIds, immutable
//! Delta Snapshots, Operation Log (audit/undo), and content-addressed Observation/Test Cache.
//!
//! All mutations are appended to crash-safe JSONL logs under `<repo>/meta/` and kept indexed in memory.

use crate::oid::{make_id, Oid};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

static META_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn tmp_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}.{}.{:x}", std::process::id(), seq, nanos)
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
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
        oid: Oid,
        size: u64,
    },
    Delete {
        path: String,
    },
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
    pub snapshot_id: Option<String>,
    pub change_id: Option<String>,
    pub target: String,
    pub status: String,
    pub duration_ms: u64,
    pub recorded_at: i64,
    pub meta: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum MetaEvent {
    SetRef { name: String, oid: Oid, main_rev: Option<u64> },
    DeleteRef { name: String },
    PutSnapshot { snapshot: Snapshot },
    SetSnapshotTree { id: String, tree_oid: Oid },
    UpsertChange { change: Change },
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
    changes: BTreeMap<String, Change>,
    ops: Vec<OpRecord>,
    /// Keyed by `(tree_oid, target)` -> latest observations.
    obs_by_tree: HashMap<Oid, Vec<Observation>>,
    events_offset: u64,
    events_ino: u64,
    ops_offset: u64,
}

pub struct MetaStore {
    repo_dir: PathBuf,
    meta_dir: PathBuf,
    state: RwLock<State>,
}

fn append_jsonl<T: Serialize>(path: &Path, value: &T) -> io::Result<u64> {
    let mut line = serde_json::to_string(value).map_err(io::Error::other)?;
    line.push('\n');
    let bytes = line.as_bytes();
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(bytes)?;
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
    fs::rename(&tmp, path)?;
    Ok(())
}

impl MetaStore {
    pub fn init(repo_dir: &Path, config: RepoConfig) -> io::Result<MetaStore> {
        let meta_dir = repo_dir.join("meta");
        fs::create_dir_all(&meta_dir)?;
        write_atomic_json(&repo_dir.join("config.json"), &config)?;
        MetaStore::open(repo_dir)
    }

    pub fn open(repo_dir: &Path) -> io::Result<MetaStore> {
        let meta_dir = repo_dir.join("meta");
        if !meta_dir.exists() {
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
            st.events_ino = file.metadata().map_or(0, |m| m.ino());
            let mut reader = BufReader::new(file);
            let mut pos = 0u64;
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line)?;
                if n == 0 {
                    break;
                }
                if !line.ends_with('\n') {
                    break;
                }
                if !line.trim().is_empty() {
                    let Ok(ev) = serde_json::from_str::<MetaEvent>(&line) else {
                        log::warn!("ignoring torn tail line in meta/events.jsonl");
                        break;
                    };
                    apply_event(&mut st, ev);
                }
                pos += n as u64;
            }
            st.events_offset = pos;
        }

        let ops_path = meta_dir.join("ops.jsonl");
        if ops_path.exists() {
            let file = fs::File::open(&ops_path)?;
            let mut reader = BufReader::new(file);
            let mut pos = 0u64;
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line)?;
                if n == 0 {
                    break;
                }
                if !line.ends_with('\n') {
                    break;
                }
                if !line.trim().is_empty() {
                    if let Ok(op) = serde_json::from_str::<OpRecord>(&line) {
                        st.ops.push(op);
                    }
                }
                pos += n as u64;
            }
            st.ops_offset = pos;
        }

        Ok(MetaStore {
            repo_dir: repo_dir.to_path_buf(),
            meta_dir,
            state: RwLock::new(st),
        })
    }

    /// Incrementally loads newly appended events/ops written by the primary givd on shared storage.
    /// Automatically detects checkpoint-compacted `events.jsonl` (inode change or file shrink) and reloads cleanly.
    pub fn refresh(&self) -> io::Result<usize> {
        use std::io::Seek;
        let mut st = self.state.write().unwrap();
        let mut loaded = 0usize;
        let events_path = self.meta_dir.join("events.jsonl");
        if events_path.exists() {
            let mut file = fs::File::open(&events_path)?;
            let md = file.metadata()?;
            let cur_ino = md.ino();
            let len = md.len();
            let replaced = (st.events_ino != 0 && cur_ino != st.events_ino) || len < st.events_offset;
            if replaced {
                st.refs.clear();
                st.main_rev = 0;
                st.rev_to_oid.clear();
                st.snapshots.clear();
                st.changes.clear();
                st.obs_by_tree.clear();
                st.events_offset = 0;
                st.events_ino = cur_ino;
            } else if st.events_ino == 0 {
                st.events_ino = cur_ino;
            }
            if len > st.events_offset {
                file.seek(io::SeekFrom::Start(st.events_offset))?;
                let mut reader = BufReader::new(file);
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = reader.read_line(&mut line)?;
                    if n == 0 || !line.ends_with('\n') {
                        break;
                    }
                    if !line.trim().is_empty() {
                        if let Ok(ev) = serde_json::from_str::<MetaEvent>(&line) {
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
            let len = file.metadata()?.len();
            if len > st.ops_offset {
                file.seek(io::SeekFrom::Start(st.ops_offset))?;
                let mut reader = BufReader::new(file);
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = reader.read_line(&mut line)?;
                    if n == 0 || !line.ends_with('\n') {
                        break;
                    }
                    if !line.trim().is_empty() {
                        if let Ok(op) = serde_json::from_str::<OpRecord>(&line) {
                            st.ops.push(op);
                        }
                    }
                    st.ops_offset += n as u64;
                }
            }
        }
        Ok(loaded)
    }

    /// Collects all root commit/tree/blob OIDs referenced by refs, changes, snapshots, and optional extra live roots (for compaction GC).
    pub fn reachable_slab_oids(
        &self,
        store: &crate::store::ObjectStore,
    ) -> io::Result<std::collections::HashSet<Oid>> {
        self.reachable_slab_oids_with_extras(store, &[], &[])
    }

    pub fn reachable_slab_oids_with_extras(
        &self,
        store: &crate::store::ObjectStore,
        extra_commits: &[Oid],
        extra_trees: &[Oid],
    ) -> io::Result<std::collections::HashSet<Oid>> {
        use std::collections::{HashSet, VecDeque};
        let mut keep = HashSet::new();
        let mut commit_q = VecDeque::new();
        let mut tree_q = VecDeque::new();
        for &cid in extra_commits {
            if store.has_in_slab(&cid) {
                commit_q.push_back(cid);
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
                    commit_q.push_back(oid);
                }
            }
            for ch in st.changes.values() {
                if let Some(oid) = ch.landed_oid {
                    if store.has_in_slab(&oid) {
                        commit_q.push_back(oid);
                    }
                }
                for r in &ch.revisions {
                    if store.has_in_slab(&r.commit_oid) {
                        commit_q.push_back(r.commit_oid);
                    }
                    if store.has_in_slab(&r.tree_oid) {
                        tree_q.push_back(r.tree_oid);
                    }
                }
            }
            for s in st.snapshots.values() {
                if store.has_in_slab(&s.base_commit) {
                    commit_q.push_back(s.base_commit);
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
        while let Some(cid) = commit_q.pop_front() {
            if !keep.insert(cid) {
                continue;
            }
            if let Ok(c) = store.read_commit(&cid) {
                if store.has_in_slab(&c.tree) {
                    tree_q.push_back(c.tree);
                }
                for p in c.parents {
                    if store.has_in_slab(&p) && !keep.contains(&p) {
                        commit_q.push_back(p);
                    }
                }
            }
        }
        while let Some(tid) = tree_q.pop_front() {
            if !keep.insert(tid) {
                continue;
            }
            if let Ok(t) = store.tree(&tid) {
                for e in &t.entries {
                    if e.kind == crate::store::EntryKind::Dir {
                        if store.has_in_slab(&e.oid) && !keep.contains(&e.oid) {
                            tree_q.push_back(e.oid);
                        }
                    } else if store.has_in_slab(&e.oid) {
                        keep.insert(e.oid);
                    }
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
        if let Some(ch) = st.changes.get(spec) {
            return ch.landed_oid.or_else(|| ch.latest().map(|r| r.commit_oid));
        }
        None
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
        let mut st = self.state.write().unwrap();
        let current = st.refs.get(name).copied();
        if let Some(exp) = expected {
            if current != Some(exp) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("ref {name} CAS mismatch: expected {exp}, actual {current:?}"),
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
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);

        let op_id = st.ops.last().map_or(1, |o| o.op_id + 1);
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
        st.ops_offset += append_jsonl(&self.meta_dir.join("ops.jsonl"), &op)?;
        st.ops.push(op);
        Ok((op_id, st.main_rev))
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
        let mut st = self.state.write().unwrap();
        let op_id = st.ops.last().map_or(1, |o| o.op_id + 1);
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
        st.ops.push(op);
        Ok(op_id)
    }

    pub fn put_snapshot(&self, mut snap: Snapshot) -> io::Result<Snapshot> {
        if snap.id.is_empty() {
            let mut seeds: Vec<Vec<u8>> = vec![
                snap.base_commit.as_bytes().to_vec(),
                snap.workspace.as_bytes().to_vec(),
                snap.created_at.to_le_bytes().to_vec(),
            ];
            for ch in &snap.changes {
                seeds.push(serde_json::to_vec(ch).unwrap_or_default());
            }
            let refs: Vec<&[u8]> = seeds.iter().map(Vec::as_slice).collect();
            snap.id = make_id("snap", &refs);
        }
        let mut st = self.state.write().unwrap();
        let ev = MetaEvent::PutSnapshot { snapshot: snap.clone() };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        Ok(snap)
    }

    pub fn set_snapshot_tree(&self, id: &str, tree_oid: Oid) -> io::Result<()> {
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
        let mut v: Vec<Snapshot> = self.state.read().unwrap().snapshots.values().cloned().collect();
        v.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        v
    }

    pub fn upsert_change(&self, change: Change) -> io::Result<Change> {
        let mut st = self.state.write().unwrap();
        let ev = MetaEvent::UpsertChange {
            change: change.clone(),
        };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        Ok(change)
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

    pub fn obs_dir_for_tree(&self, tree_oid: &Oid) -> PathBuf {
        let hex = tree_oid.to_hex();
        self.meta_dir.join("obs").join(&hex[..2]).join(&hex)
    }

    /// Writes an observation atomically as a per-record JSON file under `meta/obs/<aa>/<tree_oid>/<obs_id>.json`.
    /// Safe for lock-free concurrent writes from multiple remote nodes (HFAI / DSec) over 3FS/Weka without
    /// touching `events.jsonl`.
    pub fn record_observation(&self, obs: Observation) -> io::Result<Observation> {
        let dir = self.obs_dir_for_tree(&obs.tree_oid);
        fs::create_dir_all(&dir)?;
        let final_path = dir.join(format!("{}.json", obs.id));
        let tmp_path = dir.join(format!("{}.tmp.{}", obs.id, tmp_suffix()));
        let data = serde_json::to_vec_pretty(&obs).map_err(io::Error::other)?;
        {
            let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp_path)?;
            f.write_all(&data)?;
            f.sync_all()?;
        }
        fs::rename(&tmp_path, &final_path)?;

        let mut st = self.state.write().unwrap();
        let entry = st.obs_by_tree.entry(obs.tree_oid).or_default();
        if !entry.iter().any(|existing| existing.id == obs.id) {
            entry.push(obs.clone());
        }
        Ok(obs)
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
        out.sort_by(|a, b| a.recorded_at.cmp(&b.recorded_at).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub fn set_last_exported(&self, oid: Oid) -> io::Result<()> {
        let mut st = self.state.write().unwrap();
        let ev = MetaEvent::SetExported { oid };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        write_atomic_json(&self.repo_dir.join("config.json"), &st.config)?;
        Ok(())
    }

    pub fn op_log(&self, limit: usize) -> Vec<OpRecord> {
        let st = self.state.read().unwrap();
        st.ops.iter().rev().take(limit).cloned().collect()
    }

    pub fn undo_op(&self, op_id: Option<u64>, actor: &str) -> io::Result<OpRecord> {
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
        self.set_ref_cas(
            ref_name,
            None,
            before,
            actor,
            "undo",
            serde_json::json!({ "undone_op_id": target.op_id }),
        )?;
        Ok(target)
    }

    /// Prunes expired snapshots (while pinning snapshots referenced by open changes and the newest
    /// `keep_recent_snapshots`) and atomically rewrites `meta/events.jsonl` as a deduplicated checkpoint.
    pub fn compact_meta(
        &self,
        max_snapshot_age_secs: Option<u64>,
        keep_recent_snapshots: Option<usize>,
    ) -> io::Result<MetaCompactReport> {
        use std::collections::HashSet;
        let mut st = self.state.write().unwrap();
        let events_path = self.meta_dir.join("events.jsonl");
        let before_bytes = fs::metadata(&events_path).map_or(0, |m| m.len());
        let before_snapshots = st.snapshots.len();

        let mut pruned_snapshots = 0usize;
        if max_snapshot_age_secs.is_some() || keep_recent_snapshots.is_some() {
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
            let to_remove: Vec<String> = ranked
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
                        None => Some(sid), // keep_recent_snapshots only: prune everything past keep_top
                    }
                })
                .collect();

            for sid in to_remove {
                if st.snapshots.remove(&sid).is_some() {
                    pruned_snapshots += 1;
                }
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
        snaps.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        for snap in snaps {
            push_ev(&MetaEvent::PutSnapshot { snapshot: snap.clone() })?;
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
        fs::rename(&tmp, &events_path)?;
        let md = fs::metadata(&events_path)?;
        st.events_offset = md.len();
        st.events_ino = md.ino();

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
        let mut st = self.state.write().unwrap();
        let Some(prev) = st.refs.get(name).copied() else {
            return Ok(false);
        };
        let ev = MetaEvent::DeleteRef {
            name: name.to_string(),
        };
        st.events_offset += append_jsonl(&self.meta_dir.join("events.jsonl"), &ev)?;
        apply_event(&mut st, ev);
        let op_id = st.ops.last().map_or(1, |o| o.op_id + 1);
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
        st.ops_offset += append_jsonl(&self.meta_dir.join("ops.jsonl"), &op)?;
        st.ops.push(op);
        Ok(true)
    }

    pub fn events_file_bytes(&self) -> u64 {
        fs::metadata(self.meta_dir.join("events.jsonl")).map_or(0, |m| m.len())
    }

    pub fn snapshot_count(&self) -> usize {
        self.state.read().unwrap().snapshots.len()
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let st = self.state.read().unwrap();
        (st.refs.len(), st.changes.len(), st.snapshots.len(), st.ops.len())
    }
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
            snapshot_id: Some("snap_test123".into()),
            change_id: None,
            target: "unit-tests".into(),
            status: "pass".into(),
            duration_ms: 321,
            recorded_at: 1234,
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
}
