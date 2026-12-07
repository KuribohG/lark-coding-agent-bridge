//! Persistent, incremental path-inverted commit history index (`meta/path_index.jsonl`).
//!
//! Piper-style O(1)-per-commit path filtering and rename-following for `log -- <path>` and `blame`:
//! - Records the exact changed paths and detected renames for each commit once.
//! - Indexes both exact file paths and ancestor directory prefixes in memory so history queries
//!   skip untouched commits without opening a single Git tree object.
//! - Crash-safe append-only JSONL with torn-tail recovery, atomic compaction, and `--readonly`
//!   incremental tail refresh for cross-node readers.

#![cfg_attr(not(unix), allow(dead_code))]

use crate::merge::{detect_renames, diff_trees};
use crate::oid::Oid;
use crate::store::{sync_dir, ObjectStore};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitPaths {
    pub oid: Oid,
    pub first_parent: Option<Oid>,
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renames: Vec<(String, String)>,
}

#[derive(Default)]
struct IndexState {
    commits: HashMap<Oid, Arc<CommitPaths>>,
    by_path: HashMap<String, HashSet<Oid>>,
    by_dir: HashMap<String, HashSet<Oid>>,
    log_offset: u64,
    log_ino: u64,
}

impl IndexState {
    fn insert(&mut self, rec: CommitPaths) {
        let oid = rec.oid;
        if self.commits.contains_key(&oid) {
            return;
        }
        for p in &rec.paths {
            self.by_path.entry(p.clone()).or_default().insert(oid);
            // Index every strict ancestor directory prefix for O(1) subtree `log dir/` filtering.
            let mut cur = p.as_str();
            while let Some((dir, _)) = cur.rsplit_once('/') {
                self.by_dir.entry(dir.to_string()).or_default().insert(oid);
                cur = dir;
            }
        }
        for (old_p, _) in &rec.renames {
            self.by_path.entry(old_p.clone()).or_default().insert(oid);
            let mut cur = old_p.as_str();
            while let Some((dir, _)) = cur.rsplit_once('/') {
                self.by_dir.entry(dir.to_string()).or_default().insert(oid);
                cur = dir;
            }
        }
        self.commits.insert(oid, Arc::new(rec));
    }
}

pub struct PathIndex {
    log_path: PathBuf,
    readonly: bool,
    state: RwLock<IndexState>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PathIndexStats {
    pub indexed_commits: usize,
    pub distinct_paths: usize,
    pub distinct_dirs: usize,
    pub log_bytes: u64,
}

impl PathIndex {
    pub fn open(repo_dir: &Path, readonly: bool) -> io::Result<PathIndex> {
        let meta_dir = repo_dir.join("meta");
        if !readonly && !meta_dir.exists() {
            fs::create_dir_all(&meta_dir)?;
        }
        let log_path = meta_dir.join("path_index.jsonl");
        let mut st = IndexState::default();

        if log_path.exists() {
            let file = fs::File::open(&log_path)?;
            let md = file.metadata()?;
            st.log_ino = crate::sys::file_identity_of(&file).map_or_else(|_| crate::sys::file_identity(&md).1, |(_, i)| i);
            let file_len = md.len();
            let mut reader = BufReader::new(file);
            let mut pos = 0u64;
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let n = reader.read_until(b'\n', &mut buf)?;
                if n == 0 || !buf.ends_with(b"\n") {
                    break;
                }
                let trimmed = trim_ws(&buf);
                if !trimmed.is_empty() {
                    let Ok(rec) = serde_json::from_slice::<CommitPaths>(trimmed) else {
                        log::warn!("ignoring torn tail in meta/path_index.jsonl at offset {pos}");
                        break;
                    };
                    st.insert(rec);
                }
                pos += n as u64;
            }
            if !readonly && pos < file_len {
                let f = OpenOptions::new().write(true).open(&log_path)?;
                f.set_len(pos)?;
                f.sync_all()?;
            }
            st.log_offset = pos;
        }

        Ok(PathIndex {
            log_path,
            readonly,
            state: RwLock::new(st),
        })
    }

    /// Incrementally reads newly appended records (for `--readonly` peers on shared FS).
    pub fn refresh(&self) -> io::Result<usize> {
        if !self.log_path.exists() {
            return Ok(0);
        }
        let mut st = self.state.write().unwrap();
        let mut file = fs::File::open(&self.log_path)?;
        let md = file.metadata()?;
        let ino = crate::sys::file_identity_of(&file).map_or_else(|_| crate::sys::file_identity(&md).1, |(_, i)| i);
        let len = md.len();
        if ino != st.log_ino || len < st.log_offset {
            *st = IndexState {
                log_ino: ino,
                ..Default::default()
            };
        } else if len == st.log_offset {
            return Ok(0);
        }
        file.seek(SeekFrom::Start(st.log_offset))?;
        let mut reader = BufReader::new(file);
        let mut pos = st.log_offset;
        let mut added = 0usize;
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 || !buf.ends_with(b"\n") {
                break;
            }
            let trimmed = trim_ws(&buf);
            if !trimmed.is_empty() {
                let Ok(rec) = serde_json::from_slice::<CommitPaths>(trimmed) else {
                    break;
                };
                if !st.commits.contains_key(&rec.oid) {
                    added += 1;
                }
                st.insert(rec);
            }
            pos += n as u64;
        }
        st.log_offset = pos;
        Ok(added)
    }

    pub fn get(&self, oid: &Oid) -> Option<Arc<CommitPaths>> {
        self.state.read().unwrap().commits.get(oid).cloned()
    }

    pub fn stats(&self) -> PathIndexStats {
        let st = self.state.read().unwrap();
        PathIndexStats {
            indexed_commits: st.commits.len(),
            distinct_paths: st.by_path.len(),
            distinct_dirs: st.by_dir.len(),
            log_bytes: st.log_offset,
        }
    }

    /// Indexes a single commit if not yet indexed (no-op if already present).
    pub fn index_commit(&self, store: &ObjectStore, oid: &Oid) -> io::Result<Arc<CommitPaths>> {
        if let Some(existing) = self.get(oid) {
            return Ok(existing);
        }
        let rec = compute_commit_paths(store, oid)?;
        let arc = Arc::new(rec.clone());
        let mut st = self.state.write().unwrap();
        if let Some(existing) = st.commits.get(oid) {
            return Ok(existing.clone());
        }
        if !self.readonly {
            if let Ok(written) = append_records(&self.log_path, std::slice::from_ref(&rec)) {
                st.log_offset += written;
            }
        }
        st.insert(rec);
        Ok(st.commits.get(oid).cloned().unwrap_or(arc))
    }

    /// Walks first-parent ancestry from `tip` indexing up to `max_new` unindexed commits in one
    /// batched append. Already-indexed commits are traversed in O(1) via their cached `first_parent`
    /// pointer so historical gaps behind an already-indexed tip are backfilled cleanly.
    pub fn ensure_indexed(&self, store: &ObjectStore, tip: &Oid, max_new: usize) -> io::Result<usize> {
        if max_new == 0 {
            return Ok(0);
        }
        let mut to_index = Vec::new();
        let mut cur = *tip;
        let scan_budget = max_new.saturating_mul(8).max(4096);
        {
            let st = self.state.read().unwrap();
            let mut visited = HashSet::new();
            for _ in 0..scan_budget {
                if to_index.len() >= max_new || !visited.insert(cur) {
                    break;
                }
                if let Some(existing) = st.commits.get(&cur) {
                    match existing.first_parent {
                        Some(p) => {
                            cur = p;
                            continue;
                        }
                        None => break,
                    }
                }
                to_index.push(cur);
                let Ok(c) = store.read_commit(&cur) else {
                    break;
                };
                match c.parents.first() {
                    Some(&p) => cur = p,
                    None => break,
                }
            }
        }
        if to_index.is_empty() {
            return Ok(0);
        }
        // Index oldest-first so ancestor continuity holds even after interruption.
        to_index.reverse();
        let mut records = Vec::with_capacity(to_index.len());
        for oid in &to_index {
            if let Ok(rec) = compute_commit_paths(store, oid) {
                records.push(rec);
            }
        }
        if records.is_empty() {
            return Ok(0);
        }
        let mut st = self.state.write().unwrap();
        let fresh: Vec<CommitPaths> = records
            .into_iter()
            .filter(|r| !st.commits.contains_key(&r.oid))
            .collect();
        if fresh.is_empty() {
            return Ok(0);
        }
        if !self.readonly {
            if let Ok(written) = append_records(&self.log_path, &fresh) {
                st.log_offset += written;
            }
        }
        let count = fresh.len();
        for rec in fresh {
            st.insert(rec);
        }
        Ok(count)
    }

    /// Returns true if commit `oid` (already indexed) touched any path matching `filters`
    /// (exact file path or directory prefix). O(filters.len()), zero tree reads!
    pub fn commit_matches_paths(&self, oid: &Oid, filters: &[String]) -> Option<bool> {
        let st = self.state.read().unwrap();
        if !st.commits.contains_key(oid) {
            return None;
        }
        for pf in filters {
            let clean = pf.trim_matches('/');
            if clean.is_empty() {
                return Some(true);
            }
            if st.by_path.get(clean).is_some_and(|set| set.contains(oid))
                || st.by_dir.get(clean).is_some_and(|set| set.contains(oid))
            {
                return Some(true);
            }
        }
        Some(false)
    }

    /// Walks first-parent history from `tip` returning up to `limit` commits that touched
    /// `path_filters` (exact path or directory prefix). When `follow == true` with a single
    /// file path, tracks renames across commits using the recorded rename edges.
    pub fn query_commits_for_paths(
        &self,
        store: &ObjectStore,
        tip: &Oid,
        stop: Option<&Oid>,
        path_filters: &[String],
        follow: bool,
        limit: usize,
        max_walk: usize,
    ) -> io::Result<Vec<(Oid, String)>> {
        if path_filters.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let _ = self.ensure_indexed(store, tip, max_walk);

        let clean_filters: Vec<String> = path_filters
            .iter()
            .map(|p| p.trim_matches('/').to_string())
            .collect();
        let mut active_path = if follow && clean_filters.len() == 1 {
            Some(clean_filters[0].clone())
        } else {
            None
        };

        let mut results = Vec::new();
        let mut cur = *tip;
        let st = self.state.read().unwrap();

        for _ in 0..max_walk {
            if stop.is_some_and(|s| *s == cur) {
                break;
            }
            let Some(rec) = st.commits.get(&cur) else {
                break;
            };
            if let Some(ref tracked) = active_path {
                let touched = st.by_path.get(tracked).is_some_and(|set| set.contains(&cur))
                    || st.by_dir.get(tracked).is_some_and(|set| set.contains(&cur));
                if touched {
                    results.push((cur, tracked.clone()));
                    if results.len() >= limit {
                        break;
                    }
                    // Follow rename backward into parent (`old_path -> tracked`).
                    if let Some((old_p, _)) = rec.renames.iter().find(|(_, new_p)| new_p == tracked) {
                        active_path = Some(old_p.clone());
                    }
                }
            } else {
                let matched = clean_filters.iter().find(|pf| {
                    pf.is_empty()
                        || st.by_path.get(*pf).is_some_and(|set| set.contains(&cur))
                        || st.by_dir.get(*pf).is_some_and(|set| set.contains(&cur))
                });
                if let Some(m) = matched {
                    results.push((cur, m.clone()));
                    if results.len() >= limit {
                        break;
                    }
                }
            }
            match rec.first_parent {
                Some(p) => cur = p,
                None => break,
            }
        }
        Ok(results)
    }

    /// Rewrites `meta/path_index.jsonl` atomically to remove duplicate entries.
    #[allow(dead_code)]
    pub fn compact(&self) -> io::Result<usize> {
        if self.readonly {
            return Ok(0);
        }
        let st = self.state.write().unwrap();
        let tmp = self
            .log_path
            .with_extension(format!("jsonl.tmp.{}", std::process::id()));
        let mut bytes = 0u64;
        {
            let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp)?;
            for rec in st.commits.values() {
                let mut line = serde_json::to_string(rec.as_ref()).map_err(io::Error::other)?;
                line.push('\n');
                f.write_all(line.as_bytes())?;
                bytes += line.len() as u64;
            }
            f.sync_all()?;
        }
        crate::sys::atomic_replace(&tmp, &self.log_path)?;
        if let Some(parent) = self.log_path.parent() {
            sync_dir(parent);
        }
        let count = st.commits.len();
        drop(st);
        let mut st = self.state.write().unwrap();
        st.log_offset = bytes;
        if let Ok(md) = fs::metadata(&self.log_path) {
            st.log_ino = fs::File::open(&self.log_path)
                .and_then(|f| crate::sys::file_identity_of(&f))
                .map_or_else(|_| crate::sys::file_identity(&md).1, |(_, i)| i);
        }
        Ok(count)
    }
}

fn compute_commit_paths(store: &ObjectStore, oid: &Oid) -> io::Result<CommitPaths> {
    let commit = store.read_commit(oid)?;
    let first_parent = commit.parents.first().copied();
    let parent_tree = match first_parent {
        Some(p) => Some(store.commit_tree(&p)?),
        None => None,
    };
    let diff = diff_trees(store, parent_tree.as_ref(), Some(&commit.tree))?;
    let mut paths: Vec<String> = diff.iter().map(|d| d.path.clone()).collect();
    paths.sort_unstable();
    paths.dedup();
    // Detect renames on bounded diffs so blame/log --follow traces across file moves.
    let renames = if diff.len() <= 2048 {
        detect_renames(store, &diff, 50)
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.old_path, r.new_path))
            .collect()
    } else {
        Vec::new()
    };
    Ok(CommitPaths {
        oid: *oid,
        first_parent,
        paths,
        renames,
    })
}

fn append_records(path: &Path, recs: &[CommitPaths]) -> io::Result<u64> {
    let mut buf = Vec::with_capacity(recs.len() * 128);
    for rec in recs {
        let line = serde_json::to_string(rec).map_err(io::Error::other)?;
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let orig_len = file.metadata().map_or(0, |m| m.len());
    if let Err(e) = file.write_all(&buf) {
        let _ = file.set_len(orig_len);
        return Err(e);
    }
    // `meta/path_index.jsonl` is a derivable secondary index with torn-tail truncation on open
    // (authoritative durability lives in `ObjectStore` pack slabs + `events.jsonl`), so avoid
    // per-commit `fsync` stalls on the hot commit/land path; `compact()` still calls `sync_all`.
    Ok(buf.len() as u64)
}

fn trim_ws(mut s: &[u8]) -> &[u8] {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{CommitObj, EntryKind, TreePatch};

    #[test]
    fn path_index_filters_commits_and_follows_renames() {
        let tmp = std::env::temp_dir().join(format!("giv-path-idx-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let b1 = store.write_blob(b"line1\nline2\nline3\nline4\n").unwrap();
        let b_other = store.write_blob(b"unrelated content\n").unwrap();

        let t1 = store
            .patch_tree(
                empty,
                &[TreePatch::Set {
                    path: b"src/old.rs".to_vec(),
                    kind: EntryKind::File,
                    oid: b1,
                    size: 24,
                }],
            )
            .unwrap();
        let c1 = store
            .write_commit(&CommitObj {
                tree: t1,
                parents: vec![],
                author: "a <a@x> 100 +0000".into(),
                committer: "a <a@x> 100 +0000".into(),
                message: "add old.rs\n".into(),
                extra_headers: vec![],
            })
            .unwrap();

        // 10 unrelated commits touching `other/`
        let mut prev_c = c1;
        let mut prev_t = t1;
        for i in 0..10u32 {
            let ob = store.write_blob(format!("noise {i}\n").as_bytes()).unwrap();
            let t = store
                .patch_tree(
                    prev_t,
                    &[TreePatch::Set {
                        path: format!("other/f{i}.txt").into_bytes(),
                        kind: EntryKind::File,
                        oid: ob,
                        size: 8,
                    }],
                )
                .unwrap();
            prev_c = store
                .write_commit(&CommitObj {
                    tree: t,
                    parents: vec![prev_c],
                    author: "a <a@x> 101 +0000".into(),
                    committer: "a <a@x> 101 +0000".into(),
                    message: format!("noise {i}\n"),
                    extra_headers: vec![],
                })
                .unwrap();
            prev_t = t;
        }

        // Rename `src/old.rs` -> `src/new.rs` with minor edit.
        let b2 = store.write_blob(b"line1\nline2\nline3\nline4\nline5\n").unwrap();
        let t_ren = store
            .patch_tree(
                prev_t,
                &[
                    TreePatch::Delete {
                        path: b"src/old.rs".to_vec(),
                    },
                    TreePatch::Set {
                        path: b"src/new.rs".to_vec(),
                        kind: EntryKind::File,
                        oid: b2,
                        size: 30,
                    },
                    TreePatch::Set {
                        path: b"docs/readme.md".to_vec(),
                        kind: EntryKind::File,
                        oid: b_other,
                        size: 18,
                    },
                ],
            )
            .unwrap();
        let c_ren = store
            .write_commit(&CommitObj {
                tree: t_ren,
                parents: vec![prev_c],
                author: "b <b@x> 200 +0000".into(),
                committer: "b <b@x> 200 +0000".into(),
                message: "rename old -> new\n".into(),
                extra_headers: vec![],
            })
            .unwrap();

        let idx = PathIndex::open(&tmp, false).unwrap();
        let hits = idx
            .query_commits_for_paths(&store, &c_ren, None, &["src/new.rs".into()], true, 10, 1000)
            .unwrap();
        assert_eq!(hits.len(), 2, "follow must find both rename and origin commit: {hits:?}");
        assert_eq!(hits[0], (c_ren, "src/new.rs".to_string()));
        assert_eq!(hits[1], (c1, "src/old.rs".to_string()));

        // Reopen persisted index from disk & verify directory prefix filtering works.
        let idx2 = PathIndex::open(&tmp, true).unwrap();
        let dir_hits = idx2
            .query_commits_for_paths(&store, &c_ren, None, &["docs".into()], false, 10, 1000)
            .unwrap();
        assert_eq!(dir_hits.len(), 1);
        assert_eq!(dir_hits[0].0, c_ren);

        // Verify backfill: if tip is indexed first, ensure_indexed must still walk past it to index older ancestors.
        let tmp2 = std::env::temp_dir().join(format!("giv-pathidx-bf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp2);
        let idx_bf = PathIndex::open(&tmp2, false).unwrap();
        idx_bf.index_commit(&store, &c_ren).unwrap();
        assert_eq!(idx_bf.stats().indexed_commits, 1);
        let backfilled = idx_bf.ensure_indexed(&store, &c_ren, 100).unwrap();
        assert_eq!(backfilled, 11, "expected 11 older commits backfilled behind indexed tip");
        assert_eq!(idx_bf.stats().indexed_commits, 12);

        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&tmp2);
    }
}
