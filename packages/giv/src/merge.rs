//! Pure in-process 3-way tree & line-level blob merge, unified diff, and commit DAG queries.
//!
//! Zero working trees, zero `git` subprocess spawns, O(changed subtrees) cost even on 125k-file repos.

#![cfg_attr(not(unix), allow(dead_code))]

use crate::oid::Oid;
use crate::path_index::PathIndex;
use crate::store::{git_tree_cmp, EntryKind, ObjectStore, Tree, TreeEntry, TreePatch};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;

#[derive(Clone, Debug, Serialize)]
pub struct MergeConflict {
    pub path: String,
    pub reason: String,
    pub base: Option<Oid>,
    pub ours: Option<Oid>,
    pub theirs: Option<Oid>,
    #[serde(skip)]
    pub base_kind: Option<EntryKind>,
    #[serde(skip)]
    pub ours_kind: Option<EntryKind>,
    #[serde(skip)]
    pub theirs_kind: Option<EntryKind>,
    #[serde(skip)]
    pub rename_targets: Option<[String; 2]>,
}

#[derive(Clone, Debug)]
pub struct TreeMergeResult {
    pub tree_oid: Oid,
    pub conflicts: Vec<MergeConflict>,
    pub notices: Vec<String>,
}

/// Path-level conflict resolution strategy configured via `.gitattributes` (`merge=<driver>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergePolicy {
    /// Git-native `merge=union`: 3-way line-level text merge keeping both sides (`ours` then
    /// `theirs`) on overlapping hunks without conflict markers; binary files still conflict.
    Union,
    /// Keep target (`ours`) side on conflict.
    Ours,
    /// Take incoming (`theirs`) side on conflict.
    Theirs,
    /// Last-Write-Wins by commit committer timestamp (`theirs_timestamp` vs `ours_timestamp`).
    Lww,
}

/// Options controlling path-level `.gitattributes` merge policy evaluation.
#[derive(Clone, Copy, Debug)]
pub struct MergeOptions {
    pub ours_timestamp: Option<i64>,
    pub theirs_timestamp: Option<i64>,
    /// Tie-breaker for `merge=lww` when timestamps are equal or unavailable:
    /// `true` in commit-replay flows (`graft`/`land`/`cherry-pick`/`rebase`/`stack sync`/`export`),
    /// `false` in branch `merge`.
    pub lww_tie_prefers_theirs: bool,
    /// Whether to evaluate `.gitattributes` merge policies (disabled for virtual merge-base trees).
    pub apply_policies: bool,
}

impl Default for MergeOptions {
    fn default() -> Self {
        Self {
            ours_timestamp: None,
            theirs_timestamp: None,
            lww_tie_prefers_theirs: false,
            apply_policies: true,
        }
    }
}

impl MergeOptions {
    pub fn for_commit_replay(ours_ts: Option<i64>, theirs_ts: Option<i64>) -> Self {
        Self {
            ours_timestamp: ours_ts,
            theirs_timestamp: theirs_ts,
            lww_tie_prefers_theirs: true,
            apply_policies: true,
        }
    }

    pub fn for_branch_merge(ours_ts: Option<i64>, theirs_ts: Option<i64>) -> Self {
        Self {
            ours_timestamp: ours_ts,
            theirs_timestamp: theirs_ts,
            lww_tie_prefers_theirs: false,
            apply_policies: true,
        }
    }

    pub fn without_policies() -> Self {
        Self {
            apply_policies: false,
            ..Self::default()
        }
    }
}

/// Extracts the Unix timestamp (seconds) from a Git identity line (`Name <email> 1700000000 +0800`).
pub fn parse_git_timestamp(ident: &str) -> Option<i64> {
    let mut parts = ident.split_whitespace().rev();
    let last = parts.next()?;
    if (last.starts_with('+') || last.starts_with('-')) && last.len() == 5 {
        parts.next()?.parse::<i64>().ok()
    } else {
        last.parse::<i64>().ok()
    }
}

/// Reads the committer Unix timestamp of a commit object, if present and valid.
pub fn commit_timestamp(store: &ObjectStore, commit_oid: &Oid) -> Option<i64> {
    store
        .read_commit(commit_oid)
        .ok()
        .and_then(|c| parse_git_timestamp(&c.committer))
}

#[derive(Clone, Debug)]
struct PolicyLayer {
    scope_prefix: String,
    entries: Vec<(String, Option<MergePolicy>)>,
}

/// Scoped `.gitattributes` merge policy rules loaded strictly from `ours` (target side).
///
/// Deeper directory `.gitattributes` layers override shallower ones, and later rules within the
/// same file override earlier ones (last-match-wins, matching Git `.gitattributes` semantics).
#[derive(Clone, Debug, Default)]
struct MergePolicyRules {
    layers: Vec<PolicyLayer>,
}

impl MergePolicyRules {
    fn empty() -> Self {
        Self { layers: Vec::new() }
    }

    fn load_root_from_tree(store: &ObjectStore, ours_root: Option<Oid>) -> io::Result<Self> {
        let mut rules = Self::empty();
        let Some(root_oid) = ours_root else {
            return Ok(rules);
        };
        if let Some(entry) = store.lookup_path_shallow(&root_oid, b".gitattributes")? {
            if matches!(entry.kind, EntryKind::File | EntryKind::Exec) {
                let data = store.blob(&entry.oid)?;
                rules.push_layer("", &data);
            }
        }
        Ok(rules)
    }

    fn push_layer(&mut self, scope_prefix: &str, data: &[u8]) -> bool {
        let entries = parse_merge_policy_lines(data);
        if entries.is_empty() {
            return false;
        }
        self.layers.push(PolicyLayer {
            scope_prefix: scope_prefix.to_string(),
            entries,
        });
        true
    }

    fn pop_layer(&mut self) {
        self.layers.pop();
    }

    fn resolve(&self, rel_path: &str) -> Option<MergePolicy> {
        if self.layers.is_empty() {
            return None;
        }
        let mut matched: Option<MergePolicy> = None;
        for layer in &self.layers {
            let scoped_path = if layer.scope_prefix.is_empty() {
                rel_path
            } else if let Some(rest) = rel_path.strip_prefix(&layer.scope_prefix) {
                if let Some(sub) = rest.strip_prefix('/') {
                    sub
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let basename = scoped_path.rsplit('/').next().unwrap_or(scoped_path);
            for (pat, policy) in &layer.entries {
                let (anchored, clean_pat) = match pat.strip_prefix('/') {
                    Some(p) => (true, p),
                    None => (false, pat.as_str()),
                };
                let target = if anchored || clean_pat.contains('/') {
                    scoped_path
                } else {
                    basename
                };
                if attr_glob_match(clean_pat, target) {
                    matched = *policy;
                }
            }
        }
        matched
    }
}

fn parse_merge_policy_lines(data: &[u8]) -> Vec<(String, Option<MergePolicy>)> {
    let mut entries = Vec::new();
    let text = String::from_utf8_lossy(data);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(pat) = parts.next() else { continue };
        let mut rule: Option<Option<MergePolicy>> = None;
        for tok in parts {
            if tok.eq_ignore_ascii_case("merge=union") {
                rule = Some(Some(MergePolicy::Union));
            } else if tok.eq_ignore_ascii_case("merge=ours") {
                rule = Some(Some(MergePolicy::Ours));
            } else if tok.eq_ignore_ascii_case("merge=theirs") {
                rule = Some(Some(MergePolicy::Theirs));
            } else if tok.eq_ignore_ascii_case("merge=lww") {
                rule = Some(Some(MergePolicy::Lww));
            } else if tok.eq_ignore_ascii_case("-merge")
                || tok.eq_ignore_ascii_case("!merge")
                || tok.eq_ignore_ascii_case("merge")
                || tok.eq_ignore_ascii_case("merge=text")
                || tok.eq_ignore_ascii_case("merge=binary")
            {
                rule = Some(None);
            }
        }
        if let Some(policy) = rule {
            entries.push((pat.to_string(), policy));
        }
    }
    entries
}

/// Glob matcher for `.gitattributes` patterns supporting `*`, `?`, and `**` path-segment wildcards.
fn attr_glob_match(pattern: &str, text: &str) -> bool {
    fn rec(p: &[u8], t: &[u8]) -> bool {
        let mut pi = 0;
        let mut ti = 0;
        while pi < p.len() {
            if p[pi] == b'*' {
                if pi + 1 < p.len() && p[pi + 1] == b'*' {
                    let mut next_pi = pi + 2;
                    while next_pi < p.len() && p[next_pi] == b'*' {
                        next_pi += 1;
                    }
                    // `**/` matches zero or more directory prefixes.
                    if next_pi < p.len() && p[next_pi] == b'/' {
                        if rec(&p[next_pi + 1..], &t[ti..]) {
                            return true;
                        }
                        for k in ti..t.len() {
                            if t[k] == b'/' && rec(&p[next_pi + 1..], &t[k + 1..]) {
                                return true;
                            }
                        }
                        return false;
                    }
                    // Trailing or mid-pattern `**` matches across `/`.
                    for k in ti..=t.len() {
                        if rec(&p[next_pi..], &t[k..]) {
                            return true;
                        }
                    }
                    return false;
                }
                // Single `*` matches zero or more non-`/` characters.
                for k in ti..=t.len() {
                    if rec(&p[pi + 1..], &t[k..]) {
                        return true;
                    }
                    if k < t.len() && t[k] == b'/' {
                        break;
                    }
                }
                return false;
            } else if p[pi] == b'?' {
                if ti >= t.len() || t[ti] == b'/' {
                    return false;
                }
                pi += 1;
                ti += 1;
            } else {
                if ti >= t.len() || p[pi] != t[ti] {
                    return false;
                }
                pi += 1;
                ti += 1;
            }
        }
        ti == t.len()
    }
    rec(pattern.as_bytes(), text.as_bytes())
}

fn pick_lww_theirs(opts: &MergeOptions) -> bool {
    match (opts.ours_timestamp, opts.theirs_timestamp) {
        (Some(o), Some(t)) if t > o => true,
        (Some(o), Some(t)) if o > t => false,
        _ => opts.lww_tie_prefers_theirs,
    }
}

/// Resolves the effective policy for `rel_path` using root `rules` plus any nested `.gitattributes`
/// along `rel_path`'s ancestor directories in `ours_root`. Used only on rename-conflict paths.
fn resolve_policy_with_ancestors(
    store: &ObjectStore,
    ours_root: Option<Oid>,
    root_rules: &MergePolicyRules,
    opts: &MergeOptions,
    rel_path: &str,
) -> io::Result<Option<MergePolicy>> {
    if !opts.apply_policies {
        return Ok(None);
    }
    let Some(root_oid) = ours_root else {
        return Ok(root_rules.resolve(rel_path));
    };
    if !rel_path.contains('/') {
        return Ok(root_rules.resolve(rel_path));
    }
    let mut scoped = root_rules.clone();
    let mut prefix = String::new();
    let mut parts = rel_path.split('/').peekable();
    while let Some(seg) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        let attr_path = format!("{prefix}/.gitattributes");
        if let Some(entry) = store.lookup_path_shallow(&root_oid, attr_path.as_bytes())? {
            if matches!(entry.kind, EntryKind::File | EntryKind::Exec) {
                let data = store.blob(&entry.oid)?;
                scoped.push_layer(&prefix, &data);
            }
        }
    }
    Ok(scoped.resolve(rel_path))
}

#[derive(Clone, Debug, Serialize)]
pub struct TreeDiffEntry {
    pub path: String,
    /// `"A"`, `"M"`, `"D"`
    pub status: String,
    pub old_oid: Option<Oid>,
    pub new_oid: Option<Oid>,
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
}

/// Incoming leaves, including removals. A file and a child of that file
/// overlap, but two leaves in the same directory do not.
#[derive(Default)]
pub(crate) struct Incoming(BTreeSet<Vec<u8>>);

impl Incoming {
    pub fn overlaps(&self, path: &[u8], directory: bool) -> bool {
        if self.0.is_empty() {
            return false;
        }
        if self.0.contains(path)
            || path
                .iter()
                .enumerate()
                .any(|(i, b)| *b == b'/' && self.0.contains(&path[..i]))
        {
            return true;
        }
        if directory {
            return false;
        }
        let mut prefix = path.to_vec();
        prefix.push(b'/');
        self.0
            .range(prefix.clone()..)
            .next()
            .is_some_and(|p| p.starts_with(&prefix))
    }
}

/// Replay only independent paths. No rename heuristics, text conflict
/// resolution or policy-driven choice of a winner on a shared branch.
pub(crate) fn merge_disjoint(store: &ObjectStore, base: Oid, local: Oid, tip: Oid) -> io::Result<(Oid, Incoming)> {
    let mut incoming = Incoming::default();
    let check = |path: &str| -> io::Result<()> {
        if path.contains('\u{fffd}') || matches!(path.rsplit('/').next(), Some(".gitattributes" | ".gitmodules")) {
            return Err(io::Error::other(format!(
                "automatic merge requires manual review of {path:?}"
            )));
        }
        Ok(())
    };
    for entry in diff_trees(store, Some(&base), Some(&tip))? {
        check(&entry.path)?;
        incoming.0.insert(entry.path.into_bytes());
    }
    let mut patches = Vec::new();
    for entry in diff_trees(store, Some(&base), Some(&local))? {
        check(&entry.path)?;
        if incoming.overlaps(entry.path.as_bytes(), false) {
            return Err(io::Error::other(format!(
                "automatic merge conflict at {:?}",
                entry.path
            )));
        }
        let path = entry.path.into_bytes();
        patches.push(if entry.new_oid.is_some() {
            let file = store
                .lookup_path(&local, &path)?
                .ok_or_else(|| io::Error::other("missing merge input"))?;
            TreePatch::Set {
                path,
                kind: file.kind,
                oid: file.oid,
                size: file.size,
            }
        } else {
            TreePatch::Delete { path }
        });
    }
    if store.patch_tree(base, &patches)? != local {
        return Err(io::Error::other("automatic merge cannot reproduce the local tree"));
    }
    Ok((store.patch_tree(tip, &patches)?, incoming))
}

/// Computes diff entries between two trees (`old_root` -> `new_root`), skipping identical subtrees in O(1).
pub fn diff_trees(
    store: &ObjectStore,
    old_root: Option<&Oid>,
    new_root: Option<&Oid>,
) -> io::Result<Vec<TreeDiffEntry>> {
    let mut out = Vec::new();
    diff_trees_rec(store, old_root, new_root, b"", &mut out, None)?;
    Ok(out)
}

/// Computes diff entries AND the exact set of directory paths (`""` for repo root) whose shallow
/// immediate children `(name, is_dir)` changed (or which were created/deleted as directories).
/// Zero extra object reads compared to `diff_trees`.
pub fn diff_trees_detailed(
    store: &ObjectStore,
    old_root: Option<&Oid>,
    new_root: Option<&Oid>,
) -> io::Result<(Vec<TreeDiffEntry>, Vec<String>)> {
    let mut out = Vec::new();
    let mut changed_dirs = Vec::new();
    diff_trees_rec(store, old_root, new_root, b"", &mut out, Some(&mut changed_dirs))?;
    Ok((out, changed_dirs))
}

fn diff_trees_rec(
    store: &ObjectStore,
    old_oid: Option<&Oid>,
    new_oid: Option<&Oid>,
    prefix: &[u8],
    out: &mut Vec<TreeDiffEntry>,
    mut changed_dirs: Option<&mut Vec<String>>,
) -> io::Result<()> {
    if old_oid == new_oid {
        return Ok(());
    }
    let mut dir_shallow_changed = old_oid.is_none() || new_oid.is_none();
    let old_entries: Vec<TreeEntry> = match old_oid {
        Some(o) => store.tree_shallow(o)?.entries.clone(),
        None => Vec::new(),
    };
    let new_entries: Vec<TreeEntry> = match new_oid {
        Some(n) => store.tree_shallow(n)?.entries.clone(),
        None => Vec::new(),
    };
    let (mut i, mut j) = (0, 0);
    while i < old_entries.len() || j < new_entries.len() {
        let cmp = match (old_entries.get(i), new_entries.get(j)) {
            (Some(a), Some(b)) => git_tree_cmp(&a.name, a.kind == EntryKind::Dir, &b.name, b.kind == EntryKind::Dir),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => break,
        };
        match cmp {
            std::cmp::Ordering::Equal => {
                let a = &old_entries[i];
                let b = &new_entries[j];
                if a.oid != b.oid || a.kind != b.kind {
                    let p = join_path(prefix, &a.name);
                    if a.kind == EntryKind::Dir && b.kind == EntryKind::Dir {
                        diff_trees_rec(store, Some(&a.oid), Some(&b.oid), &p, out, changed_dirs.as_deref_mut())?;
                    } else if a.kind == EntryKind::Dir {
                        dir_shallow_changed = true;
                        diff_trees_rec(store, Some(&a.oid), None, &p, out, changed_dirs.as_deref_mut())?;
                        out.push(TreeDiffEntry {
                            path: String::from_utf8_lossy(&p).into_owned(),
                            status: "A".into(),
                            old_oid: None,
                            new_oid: Some(b.oid),
                            old_mode: None,
                            new_mode: Some(b.kind.git_mode()),
                        });
                    } else if b.kind == EntryKind::Dir {
                        dir_shallow_changed = true;
                        out.push(TreeDiffEntry {
                            path: String::from_utf8_lossy(&p).into_owned(),
                            status: "D".into(),
                            old_oid: Some(a.oid),
                            new_oid: None,
                            old_mode: Some(a.kind.git_mode()),
                            new_mode: None,
                        });
                        diff_trees_rec(store, None, Some(&b.oid), &p, out, changed_dirs.as_deref_mut())?;
                    } else {
                        out.push(TreeDiffEntry {
                            path: String::from_utf8_lossy(&p).into_owned(),
                            status: "M".into(),
                            old_oid: Some(a.oid),
                            new_oid: Some(b.oid),
                            old_mode: Some(a.kind.git_mode()),
                            new_mode: Some(b.kind.git_mode()),
                        });
                    }
                }
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => {
                dir_shallow_changed = true;
                let a = &old_entries[i];
                let p = join_path(prefix, &a.name);
                if a.kind == EntryKind::Dir {
                    diff_trees_rec(store, Some(&a.oid), None, &p, out, changed_dirs.as_deref_mut())?;
                } else {
                    out.push(TreeDiffEntry {
                        path: String::from_utf8_lossy(&p).into_owned(),
                        status: "D".into(),
                        old_oid: Some(a.oid),
                        new_oid: None,
                        old_mode: Some(a.kind.git_mode()),
                        new_mode: None,
                    });
                }
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                dir_shallow_changed = true;
                let b = &new_entries[j];
                let p = join_path(prefix, &b.name);
                if b.kind == EntryKind::Dir {
                    diff_trees_rec(store, None, Some(&b.oid), &p, out, changed_dirs.as_deref_mut())?;
                } else {
                    out.push(TreeDiffEntry {
                        path: String::from_utf8_lossy(&p).into_owned(),
                        status: "A".into(),
                        old_oid: None,
                        new_oid: Some(b.oid),
                        old_mode: None,
                        new_mode: Some(b.kind.git_mode()),
                    });
                }
                j += 1;
            }
        }
    }
    if dir_shallow_changed {
        if let Some(dirs) = changed_dirs {
            dirs.push(String::from_utf8_lossy(prefix).into_owned());
        }
    }
    Ok(())
}

fn join_path(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(prefix.len() + 1 + name.len());
    if !prefix.is_empty() {
        p.extend_from_slice(prefix);
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

#[derive(Clone, Debug, Serialize)]
pub struct DetectedRename {
    pub old_path: String,
    pub new_path: String,
    pub old_oid: Oid,
    pub new_oid: Oid,
    pub old_mode: u32,
    pub new_mode: u32,
    pub score: u8,
}

fn is_regular_mode(mode: Option<u32>) -> bool {
    matches!(mode, Some(0o100644) | Some(0o100755))
}

fn entry_kind_from_mode(mode: u32) -> EntryKind {
    if mode == 0o100755 {
        EntryKind::Exec
    } else if mode == 0o120000 {
        EntryKind::Link
    } else if mode == 0o160000 {
        EntryKind::Module
    } else {
        EntryKind::File
    }
}

fn path_basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn path_dirname(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |(d, _)| d)
}

/// Builds a compact line/chunk frequency fingerprint for fast Git-style similarity scoring.
fn build_similarity_fingerprint(data: &[u8]) -> HashMap<u64, u32> {
    let mut freq: HashMap<u64, u32> = HashMap::new();
    if data.is_empty() {
        return freq;
    }
    let mut start = 0usize;
    let mut chunks = 0usize;
    while start < data.len() && chunks < 4096 {
        let max_end = (start + 64).min(data.len());
        let end = data[start..max_end]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(max_end, |i| start + i + 1);
        let slice = &data[start..end];
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &b in slice {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        *freq.entry(h).or_insert(0) += slice.len() as u32;
        start = end;
        chunks += 1;
    }
    freq
}

fn similarity_score(a: &HashMap<u64, u32>, a_len: usize, b: &HashMap<u64, u32>, b_len: usize) -> u8 {
    let denom = a_len.max(b_len);
    if denom == 0 {
        return 100;
    }
    let mut shared = 0u64;
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    for (k, &w_s) in small {
        if let Some(&w_l) = large.get(k) {
            shared += u64::from(w_s.min(w_l));
        }
    }
    ((shared.saturating_mul(100)) / (denom as u64)).min(99) as u8
}

/// Detects exact and content-similar file renames from a tree diff (`D` + `A` pairs).
pub fn detect_renames(
    store: &ObjectStore,
    entries: &[TreeDiffEntry],
    min_score: u8,
) -> io::Result<Vec<DetectedRename>> {
    let mut deletes: Vec<&TreeDiffEntry> = Vec::new();
    let mut adds: Vec<&TreeDiffEntry> = Vec::new();
    for e in entries {
        if e.status == "D" && e.old_mode.is_some() && e.old_oid.is_some() {
            deletes.push(e);
        } else if e.status == "A" && e.new_mode.is_some() && e.new_oid.is_some() {
            adds.push(e);
        }
    }
    if deletes.is_empty() || adds.is_empty() {
        return Ok(Vec::new());
    }

    let mut used_del = vec![false; deletes.len()];
    let mut used_add = vec![false; adds.len()];
    let mut out = Vec::new();

    // Pass 1: O(N) exact OID matches (zero blob reads), preferring matching basename first.
    let mut del_by_oid: HashMap<(Oid, u32), Vec<usize>> = HashMap::new();
    for (i, d) in deletes.iter().enumerate() {
        del_by_oid
            .entry((d.old_oid.unwrap(), d.old_mode.unwrap() & 0o170000))
            .or_default()
            .push(i);
    }
    for (j, a) in adds.iter().enumerate() {
        let a_oid = a.new_oid.unwrap();
        let Some(cands) = del_by_oid.get(&(a_oid, a.new_mode.unwrap() & 0o170000)) else {
            continue;
        };
        let a_base = path_basename(&a.path);
        let picked = cands
            .iter()
            .copied()
            .find(|&i| !used_del[i] && path_basename(&deletes[i].path) == a_base)
            .or_else(|| cands.iter().copied().find(|&i| !used_del[i]));
        if let Some(i) = picked {
            used_del[i] = true;
            used_add[j] = true;
            out.push(DetectedRename {
                old_path: deletes[i].path.clone(),
                new_path: a.path.clone(),
                old_oid: deletes[i].old_oid.unwrap(),
                new_oid: a_oid,
                old_mode: deletes[i].old_mode.unwrap_or(0o100644),
                new_mode: a.new_mode.unwrap_or(0o100644),
                score: 100,
            });
        }
    }

    if min_score >= 100 {
        return Ok(out);
    }

    // Pass 2: bounded content similarity matching for modified renames.
    const SIM_LIMIT: usize = 256;
    const MAX_SIM_BLOB: usize = 1 << 20;
    // Git only scores regular-file content. Links and gitlinks can be exact
    // renames, but similar target bytes do not imply a rename.
    let rem_dels: Vec<usize> = (0..deletes.len())
        .filter(|&i| !used_del[i] && is_regular_mode(deletes[i].old_mode))
        .take(SIM_LIMIT)
        .collect();
    let rem_adds: Vec<usize> = (0..adds.len())
        .filter(|&j| !used_add[j] && is_regular_mode(adds[j].new_mode))
        .take(SIM_LIMIT)
        .collect();
    if rem_dels.is_empty() || rem_adds.is_empty() {
        return Ok(out);
    }

    let mut del_fp: Vec<(usize, HashMap<u64, u32>, usize)> = Vec::new();
    for i in rem_dels {
        let oid = deletes[i].old_oid.unwrap();
        if store.object_header(&oid).is_ok_and(|(_, sz)| sz as usize <= MAX_SIM_BLOB) {
            if let Ok(blob) = store.blob(&oid) {
                if !blob.is_empty() {
                    del_fp.push((i, build_similarity_fingerprint(&blob), blob.len()));
                }
            }
        }
    }
    let mut add_fp: Vec<(usize, HashMap<u64, u32>, usize)> = Vec::new();
    for j in rem_adds {
        let oid = adds[j].new_oid.unwrap();
        if store.object_header(&oid).is_ok_and(|(_, sz)| sz as usize <= MAX_SIM_BLOB) {
            if let Ok(blob) = store.blob(&oid) {
                if !blob.is_empty() {
                    add_fp.push((j, build_similarity_fingerprint(&blob), blob.len()));
                }
            }
        }
    }

    let mut pairs: Vec<(u8, bool, usize, usize)> = Vec::new();
    for (di, dfp, dlen) in &del_fp {
        for (aj, afp, alen) in &add_fp {
            // Fast size ratio pruning: cannot reach min_score if smaller/larger < min_score/100.
            let lo = (*dlen).min(*alen);
            let hi = (*dlen).max(*alen);
            if lo.saturating_mul(100) < hi.saturating_mul(usize::from(min_score)) {
                continue;
            }
            let sc = similarity_score(dfp, *dlen, afp, *alen);
            if sc >= min_score {
                let same_base = path_basename(&deletes[*di].path) == path_basename(&adds[*aj].path);
                pairs.push((sc, same_base, *di, *aj));
            }
        }
    }
    pairs.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    for (sc, _, di, aj) in pairs {
        if used_del[di] || used_add[aj] {
            continue;
        }
        used_del[di] = true;
        used_add[aj] = true;
        out.push(DetectedRename {
            old_path: deletes[di].path.clone(),
            new_path: adds[aj].path.clone(),
            old_oid: deletes[di].old_oid.unwrap(),
            new_oid: adds[aj].new_oid.unwrap(),
            old_mode: deletes[di].old_mode.unwrap_or(0o100644),
            new_mode: adds[aj].new_mode.unwrap_or(0o100644),
            score: sc,
        });
    }
    Ok(out)
}

/// Infers directory renames `old_dir -> new_dir` when `old_dir` was completely vacated on
/// `side_root` (no entries remain at `old_dir`) and at least 2 files (and >= 60% of files moved
/// out of `old_dir`) landed in `new_dir`.
fn infer_dir_renames(
    store: &ObjectStore,
    side_root: &Oid,
    renames: &[DetectedRename],
) -> io::Result<HashMap<String, String>> {
    let mut counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for r in renames {
        let od = path_dirname(&r.old_path);
        let nd = path_dirname(&r.new_path);
        if !od.is_empty() && od != nd {
            *counts
                .entry(od.to_string())
                .or_default()
                .entry(nd.to_string())
                .or_insert(0) += 1;
        }
    }
    let mut out = HashMap::new();
    for (od, dests) in counts {
        let total: usize = dests.values().sum();
        if total < 2 {
            continue;
        }
        // Only treat `od` as a renamed directory if it no longer exists on the renaming side
        // (matching Git merge-ort: partial refactors that leave files in `od` must not hijack
        // new files added to `od` on the other branch).
        if store.lookup_path_shallow(side_root, od.as_bytes())?.is_some() {
            continue;
        }
        if let Some((best_nd, &best_cnt)) = dests.iter().max_by_key(|(_, &c)| c) {
            if best_cnt * 100 >= total * 60 {
                out.insert(od, best_nd.clone());
            }
        }
    }
    Ok(out)
}

/// Finds the longest directory prefix of `path` present in `dir_map` and rewrites `path` into the
/// destination directory while preserving any nested relative subpath.
fn lookup_dir_rename(dir_map: &HashMap<String, String>, path: &str) -> Option<String> {
    let mut dir = path_dirname(path);
    while !dir.is_empty() {
        if let Some(new_dir) = dir_map.get(dir) {
            let rest = &path[dir.len() + 1..];
            return Some(if new_dir.is_empty() {
                rest.to_string()
            } else {
                format!("{new_dir}/{rest}")
            });
        }
        dir = path_dirname(dir);
    }
    None
}

/// Returns true if any strict parent prefix of `path` exists in `tree_oid` as a non-directory.
pub(crate) fn has_non_dir_ancestor(store: &ObjectStore, tree_oid: &Oid, path: &str) -> io::Result<bool> {
    let mut dir = path_dirname(path);
    while !dir.is_empty() {
        if let Some(e) = store.lookup_path_shallow(tree_oid, dir.as_bytes())? {
            if !e.kind.is_dir() {
                return Ok(true);
            }
        }
        dir = path_dirname(dir);
    }
    Ok(false)
}

/// Pure in-process rename-aware 3-way tree merge:
/// - Skips untouched subtrees in O(1) by comparing tree OIDs.
/// - Detects exact & similarity renames + directory renames on both sides, cleanly resolving
///   modify+rename, rename+modify, identical rename+rename, and reporting explicit rename conflicts.
#[allow(dead_code)]
pub fn merge_trees(
    store: &ObjectStore,
    base: Option<Oid>,
    ours: Option<Oid>,
    theirs: Option<Oid>,
) -> io::Result<TreeMergeResult> {
    merge_trees_inner(store, base, ours, theirs, true, MergeOptions::default())
}

/// Same as `merge_trees`, with explicit `MergeOptions` (e.g. commit timestamps and LWW tie-breaker).
pub fn merge_trees_with_options(
    store: &ObjectStore,
    base: Option<Oid>,
    ours: Option<Oid>,
    theirs: Option<Oid>,
    opts: MergeOptions,
) -> io::Result<TreeMergeResult> {
    merge_trees_inner(store, base, ours, theirs, true, opts)
}

fn merge_trees_inner(
    store: &ObjectStore,
    base: Option<Oid>,
    ours: Option<Oid>,
    theirs: Option<Oid>,
    detect_dir_renames: bool,
    opts: MergeOptions,
) -> io::Result<TreeMergeResult> {
    if ours == theirs {
        return Ok(TreeMergeResult {
            tree_oid: match ours {
                Some(o) => o,
                None => store.empty_tree_oid()?,
            },
            conflicts: Vec::new(),
            notices: Vec::new(),
        });
    }
    if ours == base {
        return Ok(TreeMergeResult {
            tree_oid: match theirs {
                Some(o) => o,
                None => store.empty_tree_oid()?,
            },
            conflicts: Vec::new(),
            notices: Vec::new(),
        });
    }
    if theirs == base {
        return Ok(TreeMergeResult {
            tree_oid: match ours {
                Some(o) => o,
                None => store.empty_tree_oid()?,
            },
            conflicts: Vec::new(),
            notices: Vec::new(),
        });
    }

    let mut rules = if opts.apply_policies {
        MergePolicyRules::load_root_from_tree(store, ours)?
    } else {
        MergePolicyRules::empty()
    };
    let mut conflicts = Vec::new();
    let mut policy_notices = Vec::new();
    let merged = merge_trees_rec(
        store,
        base,
        ours,
        theirs,
        b"",
        &mut rules,
        &opts,
        &mut conflicts,
        &mut policy_notices,
    )?;
    let mut tree_oid = match merged {
        Some(oid) => oid,
        None => store.empty_tree_oid()?,
    };

    // Only run rename detection when base/ours/theirs are all present and at least one side has both D and A.
    let (Some(b_root), Some(o_root), Some(t_root)) = (base, ours, theirs) else {
        return Ok(TreeMergeResult { tree_oid, conflicts, notices: policy_notices });
    };
    let o_diff = diff_trees(store, Some(&b_root), Some(&o_root))?;
    let t_diff = diff_trees(store, Some(&b_root), Some(&t_root))?;
    let has_da = |d: &[TreeDiffEntry]| {
        d.iter().any(|e| e.status == "D") && d.iter().any(|e| e.status == "A")
    };
    if !has_da(&o_diff) && !has_da(&t_diff) {
        return Ok(TreeMergeResult { tree_oid, conflicts, notices: policy_notices });
    }

    let o_renames = detect_renames(store, &o_diff, 50)?;
    let t_renames = detect_renames(store, &t_diff, 50)?;
    if o_renames.is_empty() && t_renames.is_empty() {
        return Ok(TreeMergeResult { tree_oid, conflicts, notices: policy_notices });
    }

    let o_by_path: HashMap<&str, &TreeDiffEntry> = o_diff.iter().map(|e| (e.path.as_str(), e)).collect();
    let t_by_path: HashMap<&str, &TreeDiffEntry> = t_diff.iter().map(|e| (e.path.as_str(), e)).collect();
    let o_ren_by_old: HashMap<&str, &DetectedRename> =
        o_renames.iter().map(|r| (r.old_path.as_str(), r)).collect();
    let t_ren_by_old: HashMap<&str, &DetectedRename> =
        t_renames.iter().map(|r| (r.old_path.as_str(), r)).collect();

    let mut all_sources: Vec<&str> = o_ren_by_old
        .keys()
        .chain(t_ren_by_old.keys())
        .copied()
        .collect();
    all_sources.sort_unstable();
    all_sources.dedup();

    let mut patches: Vec<TreePatch> = Vec::new();
    let mut suppress_conflicts: HashSet<String> = HashSet::new();
    let mut extra_conflicts: Vec<MergeConflict> = Vec::new();

    for src in all_sources {
        let or = o_ren_by_old.get(src).copied();
        let tr = t_ren_by_old.get(src).copied();
        match (or, tr) {
            // Both sides renamed the same file.
            (Some(r1), Some(r2)) if r1.new_path == r2.new_path => {
                suppress_conflicts.insert(src.to_string());
                suppress_conflicts.insert(r1.new_path.clone());
                let b_bytes = store.blob(&r1.old_oid)?;
                let o_bytes = store.blob(&r1.new_oid)?;
                let t_bytes = store.blob(&r2.new_oid)?;
                let kind = merge_entry_mode(
                    entry_kind_from_mode(r1.old_mode),
                    entry_kind_from_mode(r1.new_mode),
                    entry_kind_from_mode(r2.new_mode),
                );
                match merge_blobs_3way(&b_bytes, &o_bytes, &t_bytes) {
                    BlobMerge::Clean(bytes) => {
                        let new_oid = store.write_blob(&bytes)?;
                        patches.push(TreePatch::Delete { path: src.as_bytes().to_vec() });
                        patches.push(TreePatch::Set {
                            path: r1.new_path.as_bytes().to_vec(),
                            kind,
                            oid: new_oid,
                            size: bytes.len() as u64,
                        });
                    }
                    BlobMerge::Conflict => {
                        let resolved = resolve_blob_conflict_with_policy(
                            store,
                            &r1.new_path,
                            resolve_policy_with_ancestors(store, Some(o_root), &rules, &opts, &r1.new_path)?,
                            &opts,
                            &b_bytes,
                            &o_bytes,
                            &t_bytes,
                            r1.new_oid,
                            entry_kind_from_mode(r1.new_mode),
                            r2.new_oid,
                            entry_kind_from_mode(r2.new_mode),
                            kind,
                            &mut policy_notices,
                        )?;
                        if let Some((res_kind, res_oid, res_size)) = resolved {
                            patches.push(TreePatch::Delete { path: src.as_bytes().to_vec() });
                            patches.push(TreePatch::Set {
                                path: r1.new_path.as_bytes().to_vec(),
                                kind: res_kind,
                                oid: res_oid,
                                size: res_size,
                            });
                        } else {
                            extra_conflicts.push(MergeConflict {
                                rename_targets: None,
                                path: r1.new_path.clone(),
                                reason: "rename/rename content conflict".into(),
                                base: Some(r1.old_oid),
                                ours: Some(r1.new_oid),
                                theirs: Some(r2.new_oid),
                                base_kind: Some(entry_kind_from_mode(r1.old_mode)),
                                ours_kind: Some(entry_kind_from_mode(r1.new_mode)),
                                theirs_kind: Some(entry_kind_from_mode(r2.new_mode)),
                            });
                        }
                    }
                }
            }
            (Some(r1), Some(r2)) => {
                let ours = &r1.new_path;
                let theirs = &r2.new_path;
                suppress_conflicts.insert(src.to_string());
                let reason = format!("rename/rename conflict: {src} -> {ours} vs {theirs}");
                // Stage 1 belongs to the deleted source. Stages 2 and 3
                // belong only to the respective destinations.
                extra_conflicts.push(MergeConflict {
                    path: src.to_string(),
                    reason: reason.clone(),
                    base: Some(r1.old_oid),
                    ours: None,
                    theirs: None,
                    base_kind: Some(entry_kind_from_mode(r1.old_mode)),
                    ours_kind: None,
                    theirs_kind: None,
                    rename_targets: Some([ours.clone(), theirs.clone()]),
                });
                for (r, local) in [(r1, true), (r2, false)] {
                    let kind = entry_kind_from_mode(r.new_mode);
                    extra_conflicts.push(MergeConflict {
                        path: r.new_path.clone(),
                        reason: reason.clone(),
                        base: None,
                        ours: local.then_some(r.new_oid),
                        theirs: (!local).then_some(r.new_oid),
                        base_kind: None,
                        ours_kind: local.then_some(kind),
                        theirs_kind: (!local).then_some(kind),
                        rename_targets: None,
                    });
                }
            }
            // Ours renamed `src -> dst`.
            (Some(r), None) => {
                let dst = r.new_path.as_str();
                if let Some(te_dst) = t_by_path.get(dst) {
                    if te_dst.status == "A" {
                        suppress_conflicts.insert(dst.to_string());
                        extra_conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: dst.to_string(),
                            reason: format!("rename/add conflict: ours renamed {src} -> {dst}"),
                            base: None,
                            ours: Some(r.new_oid),
                            theirs: te_dst.new_oid,
                            base_kind: None,
                            ours_kind: Some(entry_kind_from_mode(r.new_mode)),
                            theirs_kind: te_dst.new_mode.map(entry_kind_from_mode),
                        });
                        continue;
                    }
                }
                match t_by_path.get(src) {
                    Some(te) if te.status == "M" => {
                        // Ours renamed `src -> dst`, theirs modified `src`!
                        suppress_conflicts.insert(src.to_string());
                        let t_oid = te.new_oid.unwrap();
                        let b_bytes = store.blob(&r.old_oid)?;
                        let o_bytes = store.blob(&r.new_oid)?;
                        let t_bytes = store.blob(&t_oid)?;
                        let t_kind = entry_kind_from_mode(te.new_mode.unwrap_or(r.old_mode));
                        let kind = merge_entry_mode(
                            entry_kind_from_mode(r.old_mode),
                            entry_kind_from_mode(r.new_mode),
                            t_kind,
                        );
                        patches.push(TreePatch::Delete { path: src.as_bytes().to_vec() });
                        match merge_blobs_3way(&b_bytes, &o_bytes, &t_bytes) {
                            BlobMerge::Clean(bytes) => {
                                let new_oid = store.write_blob(&bytes)?;
                                patches.push(TreePatch::Set {
                                    path: dst.as_bytes().to_vec(),
                                    kind,
                                    oid: new_oid,
                                    size: bytes.len() as u64,
                                });
                            }
                            BlobMerge::Conflict => {
                                let resolved = resolve_blob_conflict_with_policy(
                                    store,
                                    dst,
                                    resolve_policy_with_ancestors(store, Some(o_root), &rules, &opts, dst)?,
                                    &opts,
                                    &b_bytes,
                                    &o_bytes,
                                    &t_bytes,
                                    r.new_oid,
                                    entry_kind_from_mode(r.new_mode),
                                    t_oid,
                                    t_kind,
                                    kind,
                                    &mut policy_notices,
                                )?;
                                if let Some((res_kind, res_oid, res_size)) = resolved {
                                    patches.push(TreePatch::Set {
                                        path: dst.as_bytes().to_vec(),
                                        kind: res_kind,
                                        oid: res_oid,
                                        size: res_size,
                                    });
                                } else {
                                    extra_conflicts.push(MergeConflict {
                                        rename_targets: None,
                                        path: dst.to_string(),
                                        reason: format!("rename/modify content conflict ({src} -> {dst})"),
                                        base: Some(r.old_oid),
                                        ours: Some(r.new_oid),
                                        theirs: Some(t_oid),
                                        base_kind: Some(entry_kind_from_mode(r.old_mode)),
                                        ours_kind: Some(entry_kind_from_mode(r.new_mode)),
                                        theirs_kind: Some(t_kind),
                                    });
                                }
                            }
                        }
                    }
                    Some(te) if te.status == "D" => {
                        suppress_conflicts.insert(src.to_string());
                        extra_conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: dst.to_string(),
                            reason: format!("rename/delete conflict: ours renamed {src} -> {dst}, theirs deleted {src}"),
                            base: Some(r.old_oid),
                            ours: Some(r.new_oid),
                            theirs: None,
                            base_kind: Some(entry_kind_from_mode(r.old_mode)),
                            ours_kind: Some(entry_kind_from_mode(r.new_mode)),
                            theirs_kind: None,
                        });
                    }
                    _ => {}
                }
            }
            // Theirs renamed `src -> dst`.
            (None, Some(r)) => {
                let dst = r.new_path.as_str();
                if let Some(oe_dst) = o_by_path.get(dst) {
                    if oe_dst.status == "A" {
                        suppress_conflicts.insert(dst.to_string());
                        extra_conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: dst.to_string(),
                            reason: format!("rename/add conflict: theirs renamed {src} -> {dst}"),
                            base: None,
                            ours: oe_dst.new_oid,
                            theirs: Some(r.new_oid),
                            base_kind: None,
                            ours_kind: oe_dst.new_mode.map(entry_kind_from_mode),
                            theirs_kind: Some(entry_kind_from_mode(r.new_mode)),
                        });
                        continue;
                    }
                }
                match o_by_path.get(src) {
                    Some(oe) if oe.status == "M" => {
                        // Theirs renamed `src -> dst`, ours modified `src`!
                        suppress_conflicts.insert(src.to_string());
                        let o_oid = oe.new_oid.unwrap();
                        let b_bytes = store.blob(&r.old_oid)?;
                        let o_bytes = store.blob(&o_oid)?;
                        let t_bytes = store.blob(&r.new_oid)?;
                        let o_kind = entry_kind_from_mode(oe.new_mode.unwrap_or(r.old_mode));
                        let kind = merge_entry_mode(
                            entry_kind_from_mode(r.old_mode),
                            o_kind,
                            entry_kind_from_mode(r.new_mode),
                        );
                        patches.push(TreePatch::Delete { path: src.as_bytes().to_vec() });
                        match merge_blobs_3way(&b_bytes, &o_bytes, &t_bytes) {
                            BlobMerge::Clean(bytes) => {
                                let new_oid = store.write_blob(&bytes)?;
                                patches.push(TreePatch::Set {
                                    path: dst.as_bytes().to_vec(),
                                    kind,
                                    oid: new_oid,
                                    size: bytes.len() as u64,
                                });
                            }
                            BlobMerge::Conflict => {
                                let resolved = resolve_blob_conflict_with_policy(
                                    store,
                                    dst,
                                    resolve_policy_with_ancestors(store, Some(o_root), &rules, &opts, dst)?,
                                    &opts,
                                    &b_bytes,
                                    &o_bytes,
                                    &t_bytes,
                                    o_oid,
                                    o_kind,
                                    r.new_oid,
                                    entry_kind_from_mode(r.new_mode),
                                    kind,
                                    &mut policy_notices,
                                )?;
                                if let Some((res_kind, res_oid, res_size)) = resolved {
                                    patches.push(TreePatch::Set {
                                        path: dst.as_bytes().to_vec(),
                                        kind: res_kind,
                                        oid: res_oid,
                                        size: res_size,
                                    });
                                } else {
                                    extra_conflicts.push(MergeConflict {
                                        rename_targets: None,
                                        path: dst.to_string(),
                                        reason: format!("rename/modify content conflict ({src} -> {dst})"),
                                        base: Some(r.old_oid),
                                        ours: Some(o_oid),
                                        theirs: Some(r.new_oid),
                                        base_kind: Some(entry_kind_from_mode(r.old_mode)),
                                        ours_kind: Some(o_kind),
                                        theirs_kind: Some(entry_kind_from_mode(r.new_mode)),
                                    });
                                }
                            }
                        }
                    }
                    Some(oe) if oe.status == "D" => {
                        suppress_conflicts.insert(src.to_string());
                        extra_conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: dst.to_string(),
                            reason: format!("rename/delete conflict: theirs renamed {src} -> {dst}, ours deleted {src}"),
                            base: Some(r.old_oid),
                            ours: None,
                            theirs: Some(r.new_oid),
                            base_kind: Some(entry_kind_from_mode(r.old_mode)),
                            ours_kind: None,
                            theirs_kind: Some(entry_kind_from_mode(r.new_mode)),
                        });
                    }
                    _ => {}
                }
            }
            (None, None) => {}
        }
    }

    // Apply file-rename patches before directory-rename collision checks so `tree_oid` reflects
    // all file renames accurately.
    if !patches.is_empty() {
        tree_oid = store.patch_tree(tree_oid, &patches)?;
    }

    let mut notice_slots: Vec<Option<String>> = Vec::new();
    if detect_dir_renames {
        // Directory rename redirection: if one side completely vacated `D1 -> D2` and the other
        // added `D1/...`, redirect `D1/...` -> `D2/...` cleanly when unobstructed, and surface an
        // explicit conflict on target file/dir or cross-side redirect collisions.
        let o_dir_renames = infer_dir_renames(store, &o_root, &o_renames)?;
        let t_dir_renames = infer_dir_renames(store, &t_root, &t_renames)?;
        struct PendingRedirect {
            added_by_ours: bool,
            orig_path: String,
            kind: EntryKind,
            oid: Oid,
            notice_idx: usize,
        }
        let mut pending_redirects: HashMap<String, PendingRedirect> = HashMap::new();
        let mut dir_patches: Vec<TreePatch> = Vec::new();

        let mut redirect_adds = |adds_diff: &[TreeDiffEntry],
                                 dir_map: &HashMap<String, String>,
                                 side_renames: &[DetectedRename],
                                 added_by_ours: bool|
         -> io::Result<()> {
            if dir_map.is_empty() {
                return Ok(());
            }
            let (added_side, renamed_side) = if added_by_ours {
                ("ours", "theirs")
            } else {
                ("theirs", "ours")
            };
            let ren_dests: HashSet<&str> = side_renames.iter().map(|r| r.new_path.as_str()).collect();
            for e in adds_diff {
                if e.status != "A" || ren_dests.contains(e.path.as_str()) || e.new_mode == Some(0o160000) {
                    continue;
                }
                let Some(new_path) = lookup_dir_rename(dir_map, &e.path) else {
                    continue;
                };
                let Some(e_oid) = e.new_oid else {
                    continue;
                };
                let e_kind = entry_kind_from_mode(e.new_mode.unwrap_or(0o100644));
                let (_, sz) = store.object_header(&e_oid)?;

                // Check collision against an earlier redirect in this merge.
                if let Some(prev) = pending_redirects.get(&new_path) {
                    if prev.kind == e_kind && prev.oid == e_oid {
                        dir_patches.push(TreePatch::Delete { path: e.path.as_bytes().to_vec() });
                    } else if prev.added_by_ours != added_by_ours {
                        notice_slots[prev.notice_idx] = None;
                        dir_patches.push(TreePatch::Delete { path: e.path.as_bytes().to_vec() });
                        let (ours_kind, ours_oid, theirs_kind, theirs_oid) = if added_by_ours {
                            dir_patches.push(TreePatch::Set {
                                path: new_path.as_bytes().to_vec(),
                                kind: e_kind,
                                oid: e_oid,
                                size: sz,
                            });
                            (e_kind, e_oid, prev.kind, prev.oid)
                        } else {
                            (prev.kind, prev.oid, e_kind, e_oid)
                        };
                        extra_conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: new_path.clone(),
                            reason: format!(
                                "directory rename/rename conflict: {} and {} both redirected to {}",
                                prev.orig_path, e.path, new_path
                            ),
                            base: None,
                            ours: Some(ours_oid),
                            theirs: Some(theirs_oid),
                            base_kind: None,
                            ours_kind: Some(ours_kind),
                            theirs_kind: Some(theirs_kind),
                        });
                    } else {
                        extra_conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: e.path.clone(),
                            reason: format!(
                                "directory rename collision: both {} and {} redirect to {}",
                                prev.orig_path, e.path, new_path
                            ),
                            base: None,
                            ours: if added_by_ours { Some(e_oid) } else { None },
                            theirs: if added_by_ours { None } else { Some(e_oid) },
                            base_kind: None,
                            ours_kind: if added_by_ours { Some(e_kind) } else { None },
                            theirs_kind: if added_by_ours { None } else { Some(e_kind) },
                        });
                    }
                    continue;
                }

                // Guard against file/directory ancestor clashes with other pending redirects or existing tree.
                let pending_df_clash = pending_redirects.keys().any(|k| {
                    (k.len() > new_path.len() && k.starts_with(&new_path) && k.as_bytes()[new_path.len()] == b'/')
                        || (new_path.len() > k.len() && new_path.starts_with(k) && new_path.as_bytes()[k.len()] == b'/')
                });
                if pending_df_clash || has_non_dir_ancestor(store, &tree_oid, &new_path)? {
                    extra_conflicts.push(MergeConflict {
                        rename_targets: None,
                        path: e.path.clone(),
                        reason: format!(
                            "directory rename/file-directory conflict: {} could not be moved to {}",
                            e.path, new_path
                        ),
                        base: None,
                        ours: if added_by_ours { Some(e_oid) } else { None },
                        theirs: if added_by_ours { None } else { Some(e_oid) },
                        base_kind: None,
                        ours_kind: if added_by_ours { Some(e_kind) } else { None },
                        theirs_kind: if added_by_ours { None } else { Some(e_kind) },
                    });
                    continue;
                }

                match store.lookup_path_shallow(&tree_oid, new_path.as_bytes())? {
                    None => {
                        dir_patches.push(TreePatch::Delete { path: e.path.as_bytes().to_vec() });
                        dir_patches.push(TreePatch::Set {
                            path: new_path.as_bytes().to_vec(),
                            kind: e_kind,
                            oid: e_oid,
                            size: sz,
                        });
                        let notice_idx = notice_slots.len();
                        notice_slots.push(Some(format!(
                            "Path updated: {} added in {} inside a directory that was renamed in {}; moving it to {}.",
                            e.path, added_side, renamed_side, new_path
                        )));
                        pending_redirects.insert(
                            new_path,
                            PendingRedirect {
                                added_by_ours,
                                orig_path: e.path.clone(),
                                kind: e_kind,
                                oid: e_oid,
                                notice_idx,
                            },
                        );
                    }
                    Some(existing) if existing.kind.is_dir() => {
                        extra_conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: e.path.clone(),
                            reason: format!(
                                "directory rename/file-directory conflict: {} could not be moved to {} (directory exists)",
                                e.path, new_path
                            ),
                            base: None,
                            ours: if added_by_ours { Some(e_oid) } else { None },
                            theirs: if added_by_ours { None } else { Some(e_oid) },
                            base_kind: None,
                            ours_kind: if added_by_ours { Some(e_kind) } else { None },
                            theirs_kind: if added_by_ours { None } else { Some(e_kind) },
                        });
                    }
                    Some(existing) if existing.kind == e_kind && existing.oid == e_oid => {
                        dir_patches.push(TreePatch::Delete { path: e.path.as_bytes().to_vec() });
                        notice_slots.push(Some(format!(
                            "Path updated: {} added in {} inside a directory that was renamed in {}; matches existing {}.",
                            e.path, added_side, renamed_side, new_path
                        )));
                    }
                    Some(existing) => {
                        dir_patches.push(TreePatch::Delete { path: e.path.as_bytes().to_vec() });
                        let (ours_kind, ours_oid, theirs_kind, theirs_oid) = if added_by_ours {
                            dir_patches.push(TreePatch::Set {
                                path: new_path.as_bytes().to_vec(),
                                kind: e_kind,
                                oid: e_oid,
                                size: sz,
                            });
                            (e_kind, e_oid, existing.kind, existing.oid)
                        } else {
                            (existing.kind, existing.oid, e_kind, e_oid)
                        };
                        extra_conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: new_path.clone(),
                            reason: format!(
                                "directory rename/add conflict: {} redirected to {}",
                                e.path, new_path
                            ),
                            base: None,
                            ours: Some(ours_oid),
                            theirs: Some(theirs_oid),
                            base_kind: None,
                            ours_kind: Some(ours_kind),
                            theirs_kind: Some(theirs_kind),
                        });
                    }
                }
            }
            Ok(())
        };
        redirect_adds(&t_diff, &o_dir_renames, &t_renames, false)?;
        redirect_adds(&o_diff, &t_dir_renames, &o_renames, true)?;

        if !dir_patches.is_empty() {
            tree_oid = store.patch_tree(tree_oid, &dir_patches)?;
        }
    }

    conflicts.retain(|c| !suppress_conflicts.contains(&c.path));
    conflicts.extend(extra_conflicts);
    let mut notices = policy_notices;
    notices.extend(notice_slots.into_iter().flatten());
    Ok(TreeMergeResult { tree_oid, conflicts, notices })
}

#[allow(clippy::too_many_arguments)]
fn resolve_blob_conflict_with_policy(
    store: &ObjectStore,
    rel: &str,
    policy: Option<MergePolicy>,
    opts: &MergeOptions,
    b_data: &[u8],
    o_data: &[u8],
    t_data: &[u8],
    o_oid: Oid,
    o_kind: EntryKind,
    t_oid: Oid,
    t_kind: EntryKind,
    merged_kind: EntryKind,
    notices: &mut Vec<String>,
) -> io::Result<Option<(EntryKind, Oid, u64)>> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    match policy {
        MergePolicy::Union => match merge_blobs_3way_union(b_data, o_data, t_data) {
            BlobMerge::Clean(bytes) => {
                let new_oid = store.write_blob(&bytes)?;
                notices.push(format!("Auto-merged {rel} via merge=union"));
                Ok(Some((merged_kind, new_oid, bytes.len() as u64)))
            }
            BlobMerge::Conflict => Ok(None),
        },
        MergePolicy::Ours => {
            notices.push(format!("Auto-resolved {rel} via merge=ours"));
            Ok(Some((o_kind, o_oid, o_data.len() as u64)))
        }
        MergePolicy::Theirs => {
            notices.push(format!("Auto-resolved {rel} via merge=theirs"));
            Ok(Some((t_kind, t_oid, t_data.len() as u64)))
        }
        MergePolicy::Lww => {
            if pick_lww_theirs(opts) {
                notices.push(format!("Auto-resolved {rel} via merge=lww (theirs)"));
                Ok(Some((t_kind, t_oid, t_data.len() as u64)))
            } else {
                notices.push(format!("Auto-resolved {rel} via merge=lww (ours)"));
                Ok(Some((o_kind, o_oid, o_data.len() as u64)))
            }
        }
    }
}

fn merge_entry_mode(base: EntryKind, ours: EntryKind, theirs: EntryKind) -> EntryKind {
    if ours == theirs {
        ours
    } else if ours == base {
        theirs
    } else {
        ours
    }
}

#[allow(clippy::too_many_arguments)]
fn merge_trees_rec(
    store: &ObjectStore,
    base: Option<Oid>,
    ours: Option<Oid>,
    theirs: Option<Oid>,
    prefix: &[u8],
    rules: &mut MergePolicyRules,
    opts: &MergeOptions,
    conflicts: &mut Vec<MergeConflict>,
    notices: &mut Vec<String>,
) -> io::Result<Option<Oid>> {
    // Fast O(1) subtree-sharing rules!
    if ours == theirs {
        return Ok(ours);
    }
    if ours == base {
        return Ok(theirs);
    }
    if theirs == base {
        return Ok(ours);
    }

    let load = |opt: Option<Oid>| -> io::Result<BTreeMap<Vec<u8>, TreeEntry>> {
        let mut m = BTreeMap::new();
        if let Some(oid) = opt {
            for e in &store.tree(&oid)?.entries {
                m.insert(e.name.to_vec(), e.clone());
            }
        }
        Ok(m)
    };

    let b_map = load(base)?;
    let o_map = load(ours)?;
    let t_map = load(theirs)?;

    // Load nested `.gitattributes` strictly from `ours` (zero extra tree reads).
    let pushed_layer = if opts.apply_policies && !prefix.is_empty() {
        if let Some(attr_entry) = o_map.get(b".gitattributes".as_slice()) {
            if matches!(attr_entry.kind, EntryKind::File | EntryKind::Exec) {
                let data = store.blob(&attr_entry.oid)?;
                let scope = String::from_utf8_lossy(prefix);
                rules.push_layer(&scope, &data)
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    let res = (|| -> io::Result<Option<Oid>> {
        let mut all_names: BTreeMap<Vec<u8>, ()> = BTreeMap::new();
        for k in b_map.keys().chain(o_map.keys()).chain(t_map.keys()) {
            all_names.entry(k.clone()).or_insert(());
        }

        let mut result_entries = Vec::new();
        for name in all_names.keys() {
            let b_e = b_map.get(name);
            let o_e = o_map.get(name);
            let t_e = t_map.get(name);
            let eq = |x: Option<&TreeEntry>, y: Option<&TreeEntry>| match (x, y) {
                (Some(a), Some(b)) => a.oid == b.oid && a.kind == b.kind,
                (None, None) => true,
                _ => false,
            };

            if eq(o_e, t_e) {
                if let Some(e) = o_e {
                    result_entries.push(e.clone());
                }
                continue;
            }
            if eq(o_e, b_e) {
                if let Some(e) = t_e {
                    result_entries.push(e.clone());
                }
                continue;
            }
            if eq(t_e, b_e) {
                if let Some(e) = o_e {
                    result_entries.push(e.clone());
                }
                continue;
            }

            let path = join_path(prefix, name);
            let rel = String::from_utf8_lossy(&path).into_owned();

            // Both sides modified this entry differently.
            let b_dir = b_e.is_some_and(|e| e.kind == EntryKind::Dir);
            let o_dir = o_e.is_some_and(|e| e.kind == EntryKind::Dir);
            let t_dir = t_e.is_some_and(|e| e.kind == EntryKind::Dir);

            // If all present entries are directories, recurse into subtree!
            if (o_e.is_none() || o_dir) && (t_e.is_none() || t_dir) && (b_e.is_none() || b_dir) {
                if let Some(sub_oid) = merge_trees_rec(
                    store,
                    b_e.map(|e| e.oid),
                    o_e.map(|e| e.oid),
                    t_e.map(|e| e.oid),
                    &path,
                    rules,
                    opts,
                    conflicts,
                    notices,
                )? {
                    result_entries.push(TreeEntry {
                        name: name.clone().into_boxed_slice(),
                        kind: EntryKind::Dir,
                        oid: sub_oid,
                        size: 0,
                    });
                }
                continue;
            }

            let policy = if opts.apply_policies {
                rules.resolve(&rel)
            } else {
                None
            };

            // Regular-file vs regular-file 3-way content merge. Symlinks must never be line-merged
            // (nor merged with regular files); report a conflict unless a non-union policy applies.
            match (b_e, o_e, t_e) {
                (Some(be), Some(oe), Some(te))
                    if matches!(be.kind, EntryKind::File | EntryKind::Exec)
                        && matches!(oe.kind, EntryKind::File | EntryKind::Exec)
                        && matches!(te.kind, EntryKind::File | EntryKind::Exec) =>
                {
                    let kind = if oe.kind == te.kind {
                        oe.kind
                    } else if oe.kind == be.kind {
                        te.kind
                    } else if te.kind == be.kind {
                        oe.kind
                    } else {
                        conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: rel,
                            reason: "mode conflict".into(),
                            base: Some(be.oid),
                            ours: Some(oe.oid),
                            theirs: Some(te.oid),
                            base_kind: Some(be.kind),
                            ours_kind: Some(oe.kind),
                            theirs_kind: Some(te.kind),
                        });
                        result_entries.push(oe.clone());
                        continue;
                    };
                    let b_data = store.blob(&be.oid)?;
                    let o_data = store.blob(&oe.oid)?;
                    let t_data = store.blob(&te.oid)?;
                    match merge_blobs_3way(&b_data, &o_data, &t_data) {
                        BlobMerge::Clean(merged_bytes) => {
                            let new_oid = store.write_blob(&merged_bytes)?;
                            result_entries.push(TreeEntry {
                                name: name.clone().into_boxed_slice(),
                                kind,
                                oid: new_oid,
                                size: merged_bytes.len() as u64,
                            });
                        }
                        BlobMerge::Conflict => {
                            if let Some((res_kind, res_oid, res_size)) = resolve_blob_conflict_with_policy(
                                store,
                                &rel,
                                policy,
                                opts,
                                &b_data,
                                &o_data,
                                &t_data,
                                oe.oid,
                                oe.kind,
                                te.oid,
                                te.kind,
                                kind,
                                notices,
                            )? {
                                result_entries.push(TreeEntry {
                                    name: name.clone().into_boxed_slice(),
                                    kind: res_kind,
                                    oid: res_oid,
                                    size: res_size,
                                });
                            } else {
                                conflicts.push(MergeConflict {
                                    rename_targets: None,
                                    path: rel,
                                    reason: "content conflict".into(),
                                    base: Some(be.oid),
                                    ours: Some(oe.oid),
                                    theirs: Some(te.oid),
                                    base_kind: Some(be.kind),
                                    ours_kind: Some(oe.kind),
                                    theirs_kind: Some(te.kind),
                                });
                                result_entries.push(oe.clone());
                            }
                        }
                    }
                }
                (Some(be), Some(oe), Some(te))
                    if be.kind == EntryKind::Link || oe.kind == EntryKind::Link || te.kind == EntryKind::Link =>
                {
                    match policy {
                        Some(MergePolicy::Ours) => {
                            notices.push(format!("Auto-resolved {rel} via merge=ours"));
                            result_entries.push(oe.clone());
                        }
                        Some(MergePolicy::Theirs) => {
                            notices.push(format!("Auto-resolved {rel} via merge=theirs"));
                            result_entries.push(te.clone());
                        }
                        Some(MergePolicy::Lww) => {
                            if pick_lww_theirs(opts) {
                                notices.push(format!("Auto-resolved {rel} via merge=lww (theirs)"));
                                result_entries.push(te.clone());
                            } else {
                                notices.push(format!("Auto-resolved {rel} via merge=lww (ours)"));
                                result_entries.push(oe.clone());
                            }
                        }
                        _ => {
                            conflicts.push(MergeConflict {
                                rename_targets: None,
                                path: rel,
                                reason: "symlink conflict".into(),
                                base: Some(be.oid),
                                ours: Some(oe.oid),
                                theirs: Some(te.oid),
                                base_kind: Some(be.kind),
                                ours_kind: Some(oe.kind),
                                theirs_kind: Some(te.kind),
                            });
                            result_entries.push(oe.clone());
                        }
                    }
                }
                (None, Some(oe), Some(te)) if !oe.kind.is_dir() && !te.kind.is_dir() => {
                    let resolved = match policy {
                        Some(MergePolicy::Union)
                            if matches!(oe.kind, EntryKind::File | EntryKind::Exec)
                                && matches!(te.kind, EntryKind::File | EntryKind::Exec) =>
                        {
                            let o_data = store.blob(&oe.oid)?;
                            let t_data = store.blob(&te.oid)?;
                            match merge_blobs_3way_union(b"", &o_data, &t_data) {
                                BlobMerge::Clean(merged_bytes) => {
                                    let new_oid = store.write_blob(&merged_bytes)?;
                                    notices.push(format!("Auto-merged {rel} via merge=union"));
                                    Some(TreeEntry {
                                        name: name.clone().into_boxed_slice(),
                                        kind: oe.kind,
                                        oid: new_oid,
                                        size: merged_bytes.len() as u64,
                                    })
                                }
                                BlobMerge::Conflict => None,
                            }
                        }
                        Some(MergePolicy::Ours) => {
                            notices.push(format!("Auto-resolved {rel} via merge=ours"));
                            Some(oe.clone())
                        }
                        Some(MergePolicy::Theirs) => {
                            notices.push(format!("Auto-resolved {rel} via merge=theirs"));
                            Some(te.clone())
                        }
                        Some(MergePolicy::Lww) => {
                            if pick_lww_theirs(opts) {
                                notices.push(format!("Auto-resolved {rel} via merge=lww (theirs)"));
                                Some(te.clone())
                            } else {
                                notices.push(format!("Auto-resolved {rel} via merge=lww (ours)"));
                                Some(oe.clone())
                            }
                        }
                        _ => None,
                    };
                    if let Some(entry) = resolved {
                        result_entries.push(entry);
                    } else {
                        conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: rel,
                            reason: "add/add conflict".into(),
                            base: None,
                            ours: Some(oe.oid),
                            theirs: Some(te.oid),
                            base_kind: None,
                            ours_kind: Some(oe.kind),
                            theirs_kind: Some(te.kind),
                        });
                        result_entries.push(oe.clone());
                    }
                }
                _ => {
                    // Non-directory modify/delete conflicts can be resolved by ours/theirs/lww;
                    // file/directory conflicts always require manual resolution.
                    let is_non_dir_md = !b_dir && !o_dir && !t_dir && (o_e.is_none() || t_e.is_none());
                    let handled = if is_non_dir_md {
                        match policy {
                            Some(MergePolicy::Ours) => {
                                notices.push(format!("Auto-resolved {rel} via merge=ours"));
                                if let Some(oe) = o_e {
                                    result_entries.push(oe.clone());
                                }
                                true
                            }
                            Some(MergePolicy::Theirs) => {
                                notices.push(format!("Auto-resolved {rel} via merge=theirs"));
                                if let Some(te) = t_e {
                                    result_entries.push(te.clone());
                                }
                                true
                            }
                            Some(MergePolicy::Lww) => {
                                let take_theirs = pick_lww_theirs(opts);
                                notices.push(format!(
                                    "Auto-resolved {rel} via merge=lww ({})",
                                    if take_theirs { "theirs" } else { "ours" }
                                ));
                                let winner = if take_theirs { t_e } else { o_e };
                                if let Some(e) = winner {
                                    result_entries.push(e.clone());
                                }
                                true
                            }
                            _ => false,
                        }
                    } else {
                        false
                    };
                    if !handled {
                        conflicts.push(MergeConflict {
                            rename_targets: None,
                            path: rel,
                            reason: "modify/delete or file/directory conflict".into(),
                            base: b_e.map(|e| e.oid),
                            ours: o_e.map(|e| e.oid),
                            theirs: t_e.map(|e| e.oid),
                            base_kind: b_e.map(|e| e.kind),
                            ours_kind: o_e.map(|e| e.kind),
                            theirs_kind: t_e.map(|e| e.kind),
                        });
                        if let Some(oe) = o_e {
                            result_entries.push(oe.clone());
                        }
                    }
                }
            }
        }

        if result_entries.is_empty() {
            return Ok(None);
        }
        Ok(Some(store.write_tree(Tree::from_entries(result_entries))?))
    })();

    if pushed_layer {
        rules.pop_layer();
    }
    res
}

enum BlobMerge {
    Clean(Vec<u8>),
    Conflict,
}

pub fn is_binary(data: &[u8]) -> bool {
    data.iter().take(8192).any(|&b| b == 0)
}

fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' {
            lines.push(&data[start..=i]);
            start = i + 1;
        }
    }
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

/// Computes minimal edit hunks `(base_start, base_end, replacement_lines)` from `a` to `b` using LCS/Myers.
#[derive(Clone, Debug)]
struct EditHunk<'a> {
    a_start: usize,
    a_end: usize,
    b_lines: Vec<&'a [u8]>,
}

/// Myers O(ND) diff returning edit ops: `(a_idx, b_idx)` pairs of matching lines.
fn diff_matches(a: &[&[u8]], b: &[&[u8]]) -> Vec<(usize, usize)> {
    // Strip common prefix and suffix first (fast path for typical edits).
    let mut prefix = 0;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < (a.len() - prefix)
        && suffix < (b.len() - prefix)
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut matches = Vec::with_capacity(prefix + suffix + 16);
    for i in 0..prefix {
        matches.push((i, i));
    }

    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    if !a_mid.is_empty() && !b_mid.is_empty() {
        let mid_matches = myers_matches(a_mid, b_mid);
        for (ai, bi) in mid_matches {
            matches.push((prefix + ai, prefix + bi));
        }
    }

    for s in (0..suffix).rev() {
        matches.push((a.len() - 1 - s, b.len() - 1 - s));
    }
    matches
}

fn myers_matches(a: &[&[u8]], b: &[&[u8]]) -> Vec<(usize, usize)> {
    let n = a.len();
    let m = b.len();
    if n > u32::MAX as usize || m > u32::MAX as usize {
        return Vec::new();
    }
    let max_d = (n + m).min(4096);
    let offset = max_d as isize;
    let mut v = vec![0u32; 2 * max_d + 1];
    // Store only the active `d + 1` diagonals per step as `u32` (8x-160x less memory than cloning full `v`).
    let mut trace: Vec<Vec<u32>> = Vec::new();

    let snapshot_row = |v: &[u32], d: usize| -> Vec<u32> {
        let mut row = Vec::with_capacity(d + 1);
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            row.push(v[(k + offset) as usize]);
            k += 2;
        }
        row
    };

    'outer: for d in 0..=max_d {
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let idx = (k + offset) as usize;
            let mut x = if k == -d_i || (k != d_i && v[idx - 1] < v[idx + 1]) {
                v[idx + 1] as usize
            } else {
                v[idx - 1] as usize + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[idx] = x as u32;
            if x >= n && y >= m {
                trace.push(snapshot_row(&v, d));
                break 'outer;
            }
            k += 2;
        }
        trace.push(snapshot_row(&v, d));
    }

    if trace.is_empty() || trace.len() > max_d + 1 {
        return Vec::new();
    }
    let last_d = trace.len() - 1;
    let end_k = n as isize - m as isize;
    if end_k.abs() as usize > last_d || ((end_k + last_d as isize) & 1) != 0 {
        return Vec::new();
    }
    let end_idx = ((end_k + last_d as isize) / 2) as usize;
    if (trace[last_d][end_idx] as usize) < n {
        // Edit distance exceeded cap: fall back to empty matches (conservative conflict).
        return Vec::new();
    }

    // Backtrack using compact diagonal rows.
    let mut matches = Vec::new();
    let mut x = n;
    let mut y = m;
    for d in (1..=last_d).rev() {
        let prev = &trace[d - 1];
        let k = x as isize - y as isize;
        let d_i = d as isize;
        let prev_d_i = (d - 1) as isize;
        let prev_k = if k == -d_i {
            k + 1
        } else if k == d_i {
            k - 1
        } else {
            let left = prev[((k - 1 + prev_d_i) / 2) as usize];
            let right = prev[((k + 1 + prev_d_i) / 2) as usize];
            if left < right { k + 1 } else { k - 1 }
        };
        let prev_x = prev[((prev_k + prev_d_i) / 2) as usize] as usize;
        let prev_y = (prev_x as isize - prev_k) as usize;
        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            matches.push((x, y));
        }
        x = prev_x;
        y = prev_y;
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        matches.push((x, y));
    }
    matches.reverse();
    matches
}

/// Check only introduced lines, using the same alignment as the patch renderer.
pub fn check_added_lines(out: &mut String, path: &str, old: &[u8], new: &[u8]) {
    if is_binary(old) || is_binary(new) {
        return;
    }
    let a = split_lines(old);
    let b = split_lines(new);
    let mut next = 0;
    for (_, idx) in diff_matches(&a, &b)
        .into_iter()
        .chain(std::iter::once((a.len(), b.len())))
    {
        for i in next..idx {
            let line = b[i].strip_suffix(b"\n").unwrap_or(b[i]);
            let indent = line.iter().take_while(|x| matches!(x, b' ' | b'\t')).count();
            let mut problems = Vec::new();
            if [b"<<<<<<<", b"=======", b">>>>>>>", b"|||||||"]
                .iter()
                .any(|m| line.starts_with(*m))
            {
                problems.push("leftover conflict marker");
            }
            if line.last().is_some_and(u8::is_ascii_whitespace) {
                problems.push("trailing whitespace");
            }
            if line[..indent].windows(2).any(|pair| pair == b" \t") {
                problems.push("space before tab in indent");
            }
            if !problems.is_empty() {
                out.push_str(&format!(
                    "{path}:{}: {}.\n+{}\n",
                    i + 1,
                    problems.join(", "),
                    String::from_utf8_lossy(line)
                ));
            }
        }
        next = idx + 1;
    }
    let blank = |lines: &[&[u8]]| {
        lines
            .iter()
            .rev()
            .take_while(|l| l.iter().all(u8::is_ascii_whitespace))
            .count()
    };
    if blank(&b) > blank(&a) {
        out.push_str(&format!("{path}:{}: new blank line at EOF.\n", b.len() - blank(&b) + 1));
    }
}

fn diff_hunks<'a>(base: &[&'a [u8]], other: &[&'a [u8]]) -> Vec<EditHunk<'a>> {
    let matches = diff_matches(base, other);
    let mut hunks = Vec::new();
    let (mut ba, mut bb) = (0usize, 0usize);
    for (ma, mb) in matches.into_iter().chain(std::iter::once((base.len(), other.len()))) {
        if ba < ma || bb < mb {
            hunks.push(EditHunk {
                a_start: ba,
                a_end: ma,
                b_lines: other[bb..mb].to_vec(),
            });
        }
        ba = ma + 1;
        bb = mb + 1;
    }
    hunks
}

/// Apply the saved index delta with intact, unambiguous three-line context.
/// Unlike a three-way merge, an already-applied hunk or changed context fails.
/// Ambiguous placement and binary changes are deliberately refused before the
/// stash transaction can publish anything.
pub(crate) fn apply_index_patch(base: &[u8], saved: &[u8], current: &[u8]) -> Option<Vec<u8>> {
    if current == base {
        return Some(saved.to_vec());
    }
    if saved == base {
        return Some(current.to_vec());
    }
    if is_binary(base) || is_binary(saved) {
        return None;
    }
    let a = split_lines(base);
    let b = split_lines(saved);
    let c = split_lines(current);
    let hunks = diff_hunks(&a, &b);
    let mut out = Vec::new();
    let mut cursor = 0;
    let mut i = 0;
    while i < hunks.len() {
        let start = i;
        while i + 1 < hunks.len() && hunks[i + 1].a_start <= hunks[i].a_end + 6 {
            i += 1;
        }
        let from = hunks[start].a_start.saturating_sub(3);
        let to = (hunks[i].a_end + 3).min(a.len());
        let old = &a[from..to];
        if old.is_empty() || old.len() > c.len() {
            return None;
        }
        let mut positions = (cursor..=c.len() - old.len()).filter(|&pos| {
            (from != 0 || pos == 0) && (to != a.len() || pos + old.len() == c.len()) && c[pos..pos + old.len()] == *old
        });
        let pos = positions.next()?;
        if positions.next().is_some() {
            return None;
        }
        for line in &c[cursor..pos] {
            out.extend_from_slice(line);
        }
        let mut source = from;
        for hunk in &hunks[start..=i] {
            for line in &a[source..hunk.a_start] {
                out.extend_from_slice(line);
            }
            for line in &hunk.b_lines {
                out.extend_from_slice(line);
            }
            source = hunk.a_end;
        }
        for line in &a[source..to] {
            out.extend_from_slice(line);
        }
        cursor = pos + old.len();
        i += 1;
    }
    for line in &c[cursor..] {
        out.extend_from_slice(line);
    }
    Some(out)
}

/// Clean 3-way line-level merge (succeeds iff hunks are non-overlapping or identical).
fn merge_blobs_3way(base: &[u8], ours: &[u8], theirs: &[u8]) -> BlobMerge {
    if ours == theirs {
        return BlobMerge::Clean(ours.to_vec());
    }
    if ours == base {
        return BlobMerge::Clean(theirs.to_vec());
    }
    if theirs == base {
        return BlobMerge::Clean(ours.to_vec());
    }
    if is_binary(base) || is_binary(ours) || is_binary(theirs) {
        return BlobMerge::Conflict;
    }
    let b_lines = split_lines(base);
    let o_lines = split_lines(ours);
    let t_lines = split_lines(theirs);

    let o_hunks = diff_hunks(&b_lines, &o_lines);
    let t_hunks = diff_hunks(&b_lines, &t_lines);

    let mut out: Vec<u8> = Vec::with_capacity(ours.len().max(theirs.len()) + 64);
    let mut pos = 0usize;
    let (mut oi, mut ti) = (0usize, 0usize);

    while oi < o_hunks.len() || ti < t_hunks.len() {
        let next = match (o_hunks.get(oi), t_hunks.get(ti)) {
            (Some(o), Some(t)) => {
                // Check overlap OR abutting edits (matching Git xdiff: adjacent modified lines conflict).
                let overlap = o.a_start <= t.a_end && t.a_start <= o.a_end;
                if overlap {
                    if o.a_start == t.a_start && o.a_end == t.a_end && o.b_lines == t.b_lines {
                        // Both sides made the exact same edit.
                        for line in &b_lines[pos..o.a_start] {
                            out.extend_from_slice(line);
                        }
                        for line in &o.b_lines {
                            out.extend_from_slice(line);
                        }
                        pos = o.a_end;
                        oi += 1;
                        ti += 1;
                        continue;
                    }
                    return BlobMerge::Conflict;
                }
                if o.a_start < t.a_start {
                    0
                } else {
                    1
                }
            }
            (Some(_), None) => 0,
            (None, Some(_)) => 1,
            (None, None) => break,
        };
        let h = if next == 0 {
            oi += 1;
            &o_hunks[oi - 1]
        } else {
            ti += 1;
            &t_hunks[ti - 1]
        };
        for line in &b_lines[pos..h.a_start] {
            out.extend_from_slice(line);
        }
        for line in &h.b_lines {
            out.extend_from_slice(line);
        }
        pos = h.a_end;
    }
    for line in &b_lines[pos..] {
        out.extend_from_slice(line);
    }
    BlobMerge::Clean(out)
}

/// Git-native `merge=union`: 3-way line-level text merge that keeps both sides (`ours` then
/// `theirs`) on overlapping/abutting hunks without conflict markers. Binary inputs still conflict.
fn merge_blobs_3way_union(base: &[u8], ours: &[u8], theirs: &[u8]) -> BlobMerge {
    if ours == theirs {
        return BlobMerge::Clean(ours.to_vec());
    }
    if ours == base {
        return BlobMerge::Clean(theirs.to_vec());
    }
    if theirs == base {
        return BlobMerge::Clean(ours.to_vec());
    }
    if is_binary(base) || is_binary(ours) || is_binary(theirs) {
        return BlobMerge::Conflict;
    }
    let b_lines = split_lines(base);
    let o_lines = split_lines(ours);
    let t_lines = split_lines(theirs);
    let o_hunks = diff_hunks(&b_lines, &o_lines);
    let t_hunks = diff_hunks(&b_lines, &t_lines);

    let mut out = Vec::with_capacity(ours.len() + theirs.len() + 64);
    let mut pos = 0usize;
    let (mut oi, mut ti) = (0usize, 0usize);

    while oi < o_hunks.len() || ti < t_hunks.len() {
        match (o_hunks.get(oi), t_hunks.get(ti)) {
            (Some(o), Some(t)) if o.a_start <= t.a_end && t.a_start <= o.a_end => {
                if o.a_start == t.a_start && o.a_end == t.a_end && o.b_lines == t.b_lines {
                    for line in &b_lines[pos..o.a_start] {
                        out.extend_from_slice(line);
                    }
                    for line in &o.b_lines {
                        out.extend_from_slice(line);
                    }
                    pos = o.a_end;
                    oi += 1;
                    ti += 1;
                    continue;
                }
                let cluster_start = o.a_start.min(t.a_start);
                let mut cluster_end = o.a_end.max(t.a_end);
                let o_start_idx = oi;
                let t_start_idx = ti;
                oi += 1;
                ti += 1;
                loop {
                    let mut grew = false;
                    while oi < o_hunks.len() && o_hunks[oi].a_start <= cluster_end {
                        cluster_end = cluster_end.max(o_hunks[oi].a_end);
                        oi += 1;
                        grew = true;
                    }
                    while ti < t_hunks.len() && t_hunks[ti].a_start <= cluster_end {
                        cluster_end = cluster_end.max(t_hunks[ti].a_end);
                        ti += 1;
                        grew = true;
                    }
                    if !grew {
                        break;
                    }
                }
                for line in &b_lines[pos..cluster_start] {
                    out.extend_from_slice(line);
                }
                let reconstruct = |hunks: &[EditHunk<'_>]| -> Vec<u8> {
                    let mut side = Vec::new();
                    let mut cur = cluster_start;
                    for h in hunks {
                        for line in &b_lines[cur..h.a_start] {
                            side.extend_from_slice(line);
                        }
                        for line in &h.b_lines {
                            side.extend_from_slice(line);
                        }
                        cur = h.a_end;
                    }
                    for line in &b_lines[cur..cluster_end] {
                        side.extend_from_slice(line);
                    }
                    side
                };
                let ours_side = reconstruct(&o_hunks[o_start_idx..oi]);
                let theirs_side = reconstruct(&t_hunks[t_start_idx..ti]);
                if ours_side == theirs_side {
                    out.extend_from_slice(&ours_side);
                } else {
                    out.extend_from_slice(&ours_side);
                    if !ours_side.is_empty() && !theirs_side.is_empty() && !ours_side.ends_with(b"\n") {
                        out.push(b'\n');
                    }
                    out.extend_from_slice(&theirs_side);
                }
                pos = cluster_end;
            }
            (Some(o), Some(t)) if o.a_start < t.a_start => {
                for line in &b_lines[pos..o.a_start] {
                    out.extend_from_slice(line);
                }
                for line in &o.b_lines {
                    out.extend_from_slice(line);
                }
                pos = o.a_end;
                oi += 1;
            }
            (Some(_), Some(t)) => {
                for line in &b_lines[pos..t.a_start] {
                    out.extend_from_slice(line);
                }
                for line in &t.b_lines {
                    out.extend_from_slice(line);
                }
                pos = t.a_end;
                ti += 1;
            }
            (Some(o), None) => {
                for line in &b_lines[pos..o.a_start] {
                    out.extend_from_slice(line);
                }
                for line in &o.b_lines {
                    out.extend_from_slice(line);
                }
                pos = o.a_end;
                oi += 1;
            }
            (None, Some(t)) => {
                for line in &b_lines[pos..t.a_start] {
                    out.extend_from_slice(line);
                }
                for line in &t.b_lines {
                    out.extend_from_slice(line);
                }
                pos = t.a_end;
                ti += 1;
            }
            (None, None) => break,
        }
    }
    for line in &b_lines[pos..] {
        out.extend_from_slice(line);
    }
    BlobMerge::Clean(out)
}

/// Interactive 3-way line-level merge that emits standard Git conflict markers
/// (`<<<<<<<`, `=======`, `>>>>>>>`) for overlapping hunks while cleanly merging
/// all non-overlapping hunks in the same file. Only invoked for opt-in human flows
/// (never on the agent `graft`/`land` hot path).
pub fn merge_blobs_3way_marked(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    ours_label: &str,
    theirs_label: &str,
) -> (Vec<u8>, bool) {
    match merge_blobs_3way(base, ours, theirs) {
        BlobMerge::Clean(merged) => return (merged, false),
        BlobMerge::Conflict => {}
    }
    if is_binary(base) || is_binary(ours) || is_binary(theirs) {
        return (ours.to_vec(), true);
    }
    let b_lines = split_lines(base);
    let o_lines = split_lines(ours);
    let t_lines = split_lines(theirs);
    let o_hunks = diff_hunks(&b_lines, &o_lines);
    let t_hunks = diff_hunks(&b_lines, &t_lines);

    let push_ensure_nl = |out: &mut Vec<u8>| {
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.push(b'\n');
        }
    };

    let mut out = Vec::with_capacity(ours.len() + theirs.len() + 128);
    let mut pos = 0usize;
    let (mut oi, mut ti) = (0usize, 0usize);
    let mut had_conflict = false;

    while oi < o_hunks.len() || ti < t_hunks.len() {
        match (o_hunks.get(oi), t_hunks.get(ti)) {
            (Some(o), Some(t)) if o.a_start <= t.a_end && t.a_start <= o.a_end => {
                if o.a_start == t.a_start && o.a_end == t.a_end && o.b_lines == t.b_lines {
                    for line in &b_lines[pos..o.a_start] {
                        out.extend_from_slice(line);
                    }
                    for line in &o.b_lines {
                        out.extend_from_slice(line);
                    }
                    pos = o.a_end;
                    oi += 1;
                    ti += 1;
                    continue;
                }
                // Merge a maximal overlapping cluster of hunks from both sides.
                let cluster_start = o.a_start.min(t.a_start);
                let mut cluster_end = o.a_end.max(t.a_end);
                let o_start_idx = oi;
                let t_start_idx = ti;
                oi += 1;
                ti += 1;
                loop {
                    let mut grew = false;
                    while oi < o_hunks.len() && o_hunks[oi].a_start <= cluster_end {
                        cluster_end = cluster_end.max(o_hunks[oi].a_end);
                        oi += 1;
                        grew = true;
                    }
                    while ti < t_hunks.len() && t_hunks[ti].a_start <= cluster_end {
                        cluster_end = cluster_end.max(t_hunks[ti].a_end);
                        ti += 1;
                        grew = true;
                    }
                    if !grew {
                        break;
                    }
                }

                for line in &b_lines[pos..cluster_start] {
                    out.extend_from_slice(line);
                }
                let reconstruct = |hunks: &[EditHunk<'_>]| -> Vec<u8> {
                    let mut side = Vec::new();
                    let mut cur = cluster_start;
                    for h in hunks {
                        for line in &b_lines[cur..h.a_start] {
                            side.extend_from_slice(line);
                        }
                        for line in &h.b_lines {
                            side.extend_from_slice(line);
                        }
                        cur = h.a_end;
                    }
                    for line in &b_lines[cur..cluster_end] {
                        side.extend_from_slice(line);
                    }
                    side
                };
                let ours_side = reconstruct(&o_hunks[o_start_idx..oi]);
                let theirs_side = reconstruct(&t_hunks[t_start_idx..ti]);
                if ours_side == theirs_side {
                    out.extend_from_slice(&ours_side);
                } else {
                    had_conflict = true;
                    push_ensure_nl(&mut out);
                    out.extend_from_slice(format!("<<<<<<< {ours_label}\n").as_bytes());
                    out.extend_from_slice(&ours_side);
                    push_ensure_nl(&mut out);
                    out.extend_from_slice(b"=======\n");
                    out.extend_from_slice(&theirs_side);
                    push_ensure_nl(&mut out);
                    out.extend_from_slice(format!(">>>>>>> {theirs_label}\n").as_bytes());
                }
                pos = cluster_end;
            }
            (Some(o), Some(t)) if o.a_start < t.a_start => {
                for line in &b_lines[pos..o.a_start] {
                    out.extend_from_slice(line);
                }
                for line in &o.b_lines {
                    out.extend_from_slice(line);
                }
                pos = o.a_end;
                oi += 1;
            }
            (Some(_), Some(t)) => {
                for line in &b_lines[pos..t.a_start] {
                    out.extend_from_slice(line);
                }
                for line in &t.b_lines {
                    out.extend_from_slice(line);
                }
                pos = t.a_end;
                ti += 1;
            }
            (Some(o), None) => {
                for line in &b_lines[pos..o.a_start] {
                    out.extend_from_slice(line);
                }
                for line in &o.b_lines {
                    out.extend_from_slice(line);
                }
                pos = o.a_end;
                oi += 1;
            }
            (None, Some(t)) => {
                for line in &b_lines[pos..t.a_start] {
                    out.extend_from_slice(line);
                }
                for line in &t.b_lines {
                    out.extend_from_slice(line);
                }
                pos = t.a_end;
                ti += 1;
            }
            (None, None) => break,
        }
    }
    for line in &b_lines[pos..] {
        out.extend_from_slice(line);
    }
    (out, had_conflict)
}

/// Renders a standard unified diff (`git diff` format) between two blobs.
#[allow(dead_code)]
pub fn unified_diff(path: &str, old_bytes: Option<&[u8]>, new_bytes: Option<&[u8]>, context: usize) -> String {
    unified_diff_with_modes(path, old_bytes, new_bytes, None, None, context)
}

pub fn unified_diff_with_modes(
    path: &str,
    old_bytes: Option<&[u8]>,
    new_bytes: Option<&[u8]>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    context: usize,
) -> String {
    git_patch(path, old_bytes, new_bytes, old_mode, new_mode, context, None, false)
}

#[allow(clippy::too_many_arguments)]
pub fn git_patch(
    path: &str,
    old_bytes: Option<&[u8]>,
    new_bytes: Option<&[u8]>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    context: usize,
    rename: Option<&DetectedRename>,
    full_index: bool,
) -> String {
    let old_b = old_bytes.unwrap_or_default();
    let new_b = new_bytes.unwrap_or_default();
    let old_path = rename.map_or(path, |r| &r.old_path);
    let mut out = format!("diff --git a/{old_path} b/{path}\n");
    let mode_changed = old_mode.is_some() && new_mode.is_some() && old_mode != new_mode;
    if old_bytes.is_none() {
        out.push_str(&format!("new file mode {:06o}\n", new_mode.unwrap_or(0o100644)));
    } else if new_bytes.is_none() {
        out.push_str(&format!("deleted file mode {:06o}\n", old_mode.unwrap_or(0o100644)));
    } else if mode_changed {
        out.push_str(&format!("old mode {:06o}\n", old_mode.unwrap()));
        out.push_str(&format!("new mode {:06o}\n", new_mode.unwrap()));
    }
    if let Some(r) = rename {
        out.push_str(&format!(
            "similarity index {}%\nrename from {old_path}\nrename to {path}\n",
            r.score
        ));
    }
    if old_bytes == new_bytes {
        return if mode_changed || rename.is_some() {
            out
        } else {
            String::new()
        };
    }
    let index = |data: Option<&[u8]>| {
        data.map(|bytes| Oid::hash_git_object(crate::oid::ObjKind::Blob, bytes))
            .unwrap_or_default()
            .short(if full_index { 40 } else { 7 })
    };
    out.push_str(&format!("index {}..{}", index(old_bytes), index(new_bytes)));
    if old_bytes.is_some() && new_bytes.is_some() && !mode_changed {
        out.push_str(&format!(" {:06o}", old_mode.unwrap_or(0o100644)));
    }
    out.push('\n');
    let old_label = old_bytes.map_or_else(|| "/dev/null".into(), |_| format!("a/{old_path}"));
    let new_label = new_bytes.map_or_else(|| "/dev/null".into(), |_| format!("b/{path}"));
    if is_binary(old_b) || is_binary(new_b) {
        out.push_str(&format!("Binary files {old_label} and {new_label} differ\n"));
        return out;
    }
    let a = split_lines(old_b);
    let b = split_lines(new_b);
    let hunks = diff_hunks(&a, &b);
    if hunks.is_empty() {
        return out;
    }
    out.push_str(&format!("--- {old_label}\n+++ {new_label}\n"));

    // Group nearby edit hunks within `2 * context`.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < hunks.len() {
        let start = i;
        let mut end = i;
        while end + 1 < hunks.len() && hunks[end + 1].a_start <= hunks[end].a_end + 2 * context {
            end += 1;
        }
        groups.push((start, end));
        i = end + 1;
    }

    // Track line offset delta between a and b.
    let mut b_offset: isize = 0;
    let mut hunk_b_starts = Vec::with_capacity(hunks.len());
    for h in &hunks {
        let bs = (h.a_start as isize + b_offset) as usize;
        hunk_b_starts.push(bs);
        b_offset += h.b_lines.len() as isize - (h.a_end - h.a_start) as isize;
    }

    for (gs, ge) in groups {
        let a_ctx_start = hunks[gs].a_start.saturating_sub(context);
        let a_ctx_end = (hunks[ge].a_end + context).min(a.len());
        let b_ctx_start = hunk_b_starts[gs].saturating_sub(context);

        let mut body = String::new();
        let mut a_count = 0usize;
        let mut b_count = 0usize;
        let mut cur_a = a_ctx_start;

        for hi in gs..=ge {
            let h = &hunks[hi];
            while cur_a < h.a_start {
                body.push(' ');
                body.push_str(&String::from_utf8_lossy(a[cur_a]));
                if !a[cur_a].ends_with(b"\n") {
                    body.push_str("\n\\ No newline at end of file\n");
                }
                cur_a += 1;
                a_count += 1;
                b_count += 1;
            }
            for &line in &a[h.a_start..h.a_end] {
                body.push('-');
                body.push_str(&String::from_utf8_lossy(line));
                if !line.ends_with(b"\n") {
                    body.push_str("\n\\ No newline at end of file\n");
                }
                a_count += 1;
            }
            for &line in &h.b_lines {
                body.push('+');
                body.push_str(&String::from_utf8_lossy(line));
                if !line.ends_with(b"\n") {
                    body.push_str("\n\\ No newline at end of file\n");
                }
                b_count += 1;
            }
            cur_a = h.a_end;
        }
        while cur_a < a_ctx_end {
            body.push(' ');
            body.push_str(&String::from_utf8_lossy(a[cur_a]));
            if !a[cur_a].ends_with(b"\n") {
                body.push_str("\n\\ No newline at end of file\n");
            }
            cur_a += 1;
            a_count += 1;
            b_count += 1;
        }

        let a_disp_start = if a_count == 0 { a_ctx_start } else { a_ctx_start + 1 };
        let b_disp_start = if b_count == 0 { b_ctx_start } else { b_ctx_start + 1 };
        let range = |start: usize, n| {
            if n == 1 {
                start.to_string()
            } else {
                format!("{start},{n}")
            }
        };
        out.push_str(&format!(
            "@@ -{} +{} @@\n{body}",
            range(a_disp_start, a_count),
            range(b_disp_start, b_count)
        ));
    }
    out
}

/// Counts line insertions and deletions between two blobs (for `--stat` / `--numstat`).
pub fn line_stats(old_bytes: Option<&[u8]>, new_bytes: Option<&[u8]>) -> (usize, usize) {
    let old_b = old_bytes.unwrap_or(b"");
    let new_b = new_bytes.unwrap_or(b"");
    if is_binary(old_b) || is_binary(new_b) {
        return (0, 0);
    }
    let a = split_lines(old_b);
    let b = split_lines(new_b);
    let mut ins = 0;
    let mut del = 0;
    for h in diff_hunks(&a, &b) {
        del += h.a_end - h.a_start;
        ins += h.b_lines.len();
    }
    (ins, del)
}

fn commit_obj_timestamp(c: &crate::store::CommitObj) -> i64 {
    parse_git_timestamp(&c.committer).unwrap_or(0)
}

/// Checks if `ancestor` is an ancestor of `descendant` in the commit DAG.
pub fn is_ancestor(store: &ObjectStore, ancestor: &Oid, descendant: &Oid) -> io::Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let _ = store.read_commit(ancestor)?;
    let mut seen = HashSet::new();
    let mut heap = std::collections::BinaryHeap::new();
    let desc_ts = commit_obj_timestamp(&store.read_commit(descendant)?);
    heap.push((desc_ts, *descendant));
    seen.insert(*descendant);
    while let Some((_, cur)) = heap.pop() {
        let c = store.read_commit(&cur)?;
        for p in c.parents {
            if &p == ancestor {
                return Ok(true);
            }
            if seen.insert(p) {
                let pts = commit_obj_timestamp(&store.read_commit(&p)?);
                heap.push((pts, p));
            }
        }
    }
    Ok(false)
}

/// Computes a true lowest common ancestor (merge-base) of `a` and `b` using Git's commit-timestamp
/// paint-down algorithm (O(diverged commits) instead of walking entire repository history).
/// Computes all minimal lowest common ancestors (LCAs) of commits `a` and `b`,
/// ordered newest-first by committer timestamp.
pub fn merge_bases(store: &ObjectStore, a: &Oid, b: &Oid) -> io::Result<Vec<Oid>> {
    const P1: u8 = 1;
    const P2: u8 = 2;
    const STALE: u8 = 4;
    const RESULT: u8 = 8;

    if a == b {
        return Ok(vec![*a]);
    }
    let mut flags: HashMap<Oid, u8> = HashMap::new();
    let mut timestamps: HashMap<Oid, i64> = HashMap::new();
    let mut heap: std::collections::BinaryHeap<(i64, Oid)> = std::collections::BinaryHeap::new();
    let mut active: HashSet<Oid> = HashSet::new();
    let mut candidates: Vec<(i64, Oid)> = Vec::new();

    let ts_a = commit_obj_timestamp(&store.read_commit(a)?);
    let ts_b = commit_obj_timestamp(&store.read_commit(b)?);
    flags.insert(*a, P1);
    flags.insert(*b, P2);
    timestamps.insert(*a, ts_a);
    timestamps.insert(*b, ts_b);
    heap.push((ts_a, *a));
    heap.push((ts_b, *b));
    active.insert(*a);
    active.insert(*b);

    while !active.is_empty() {
        let Some((ts, cur)) = heap.pop() else {
            break;
        };
        active.remove(&cur);
        let mut f = flags.get(&cur).copied().unwrap_or(0);
        let prop = if (f & (P1 | P2)) == (P1 | P2) && (f & STALE) == 0 {
            if (f & RESULT) == 0 {
                f |= RESULT;
                flags.insert(cur, f);
                candidates.push((ts, cur));
            }
            // Paint parents (not `cur` itself) STALE so non-lowest common ancestors are eliminated.
            P1 | P2 | STALE
        } else {
            f & (P1 | P2 | STALE)
        };
        let c = store.read_commit(&cur)?;
        for p in c.parents {
            let old = flags.get(&p).copied().unwrap_or(0);
            if (old & prop) == prop {
                continue;
            }
            let next = old | prop;
            flags.insert(p, next);
            if (next & (STALE | RESULT)) == 0 {
                active.insert(p);
            } else {
                active.remove(&p);
            }
            let pts = match timestamps.get(&p).copied() {
                Some(t) => t,
                None => {
                    let t = commit_obj_timestamp(&store.read_commit(&p)?);
                    timestamps.insert(p, t);
                    t
                }
            };
            heap.push((pts, p));
        }
    }

    let mut minimal: Vec<(i64, Oid)> = candidates
        .into_iter()
        .filter(|(_, oid)| (flags.get(oid).copied().unwrap_or(0) & STALE) == 0)
        .collect();
    // If multiple candidates survived (e.g. clock-skewed merge DAG), eliminate any ancestor of another candidate.
    if minimal.len() > 1 {
        let snapshot = minimal.clone();
        minimal.retain(|&(_, c1)| {
            !snapshot
                .iter()
                .any(|&(_, c2)| c2 != c1 && is_ancestor(store, &c1, &c2).unwrap_or(false))
        });
    }
    minimal.sort_by(|x, y| y.cmp(x));
    Ok(minimal.into_iter().map(|(_, oid)| oid).collect())
}

pub fn merge_base(store: &ObjectStore, a: &Oid, b: &Oid) -> io::Result<Option<Oid>> {
    Ok(merge_bases(store, a, b)?.into_iter().next())
}

/// Resolves the 3-way merge base tree for commits `a` and `b`.
/// When a criss-cross merge produces >= 2 minimal LCAs, recursively merges those LCA trees into
/// a virtual merge-base tree (Git `merge-ort` / `merge-recursive` semantics), eliminating spurious conflicts.
pub fn resolve_merge_base_tree(store: &ObjectStore, a: &Oid, b: &Oid) -> io::Result<Option<Oid>> {
    resolve_merge_base_tree_rec(store, a, b, 0)
}

fn resolve_merge_base_tree_rec(store: &ObjectStore, a: &Oid, b: &Oid, depth: usize) -> io::Result<Option<Oid>> {
    let bases = merge_bases(store, a, b)?;
    if bases.is_empty() {
        return Ok(None);
    }
    if bases.len() == 1 || depth >= 8 {
        return Ok(Some(store.commit_tree(&bases[0])?));
    }
    let mut acc_commit = bases[0];
    let mut acc_tree = store.commit_tree(&acc_commit)?;
    for &next_base in &bases[1..] {
        let inner_base_tree = resolve_merge_base_tree_rec(store, &acc_commit, &next_base, depth + 1)?;
        let next_tree = store.commit_tree(&next_base)?;
        let merged = merge_trees_inner(
            store,
            inner_base_tree,
            Some(acc_tree),
            Some(next_tree),
            false,
            MergeOptions::without_policies(),
        )?;
        acc_tree = merged.tree_oid;
        acc_commit = next_base;
    }
    Ok(Some(acc_tree))
}

/// Walks commits reachable from `tip`, stopping before any commit reachable from `stop` (if any),
/// in committer-timestamp descending order without walking the entire `stop` history upfront.
pub fn rev_walk(store: &ObjectStore, tip: &Oid, stop: Option<&Oid>, limit: usize) -> io::Result<Vec<Oid>> {
    rev_walk_many(store, &[*tip], stop, limit)
}

pub fn rev_walk_many(store: &ObjectStore, tips: &[Oid], stop: Option<&Oid>, limit: usize) -> io::Result<Vec<Oid>> {
    rev_walk_filtered(store, tips, stop, limit, |_, _| Ok(true))
}

/// Filter before counting towards the limit. Path history can simplify merges
/// by choosing a single parent to traverse without changing the stored commit.
pub(crate) fn rev_walk_filtered(
    store: &ObjectStore,
    tips: &[Oid],
    stop: Option<&Oid>,
    limit: usize,
    mut select: impl FnMut(&Oid, &mut crate::store::CommitObj) -> io::Result<bool>,
) -> io::Result<Vec<Oid>> {
    const INTERESTING: u8 = 1;
    const UNINTERESTING: u8 = 2;

    if limit == 0 || tips.is_empty() {
        return Ok(Vec::new());
    }

    let mut flags: HashMap<Oid, u8> = HashMap::new();
    let mut timestamps: HashMap<Oid, i64> = HashMap::new();
    let mut heap: std::collections::BinaryHeap<(i64, Oid)> = std::collections::BinaryHeap::new();
    let mut emitted: HashSet<Oid> = HashSet::new();
    let mut out: Vec<Oid> = Vec::new();

    for tip in tips {
        if stop == Some(tip) || flags.insert(*tip, INTERESTING).is_some() {
            continue;
        }
        let ts = commit_obj_timestamp(&store.read_commit(tip)?);
        timestamps.insert(*tip, ts);
        heap.push((ts, *tip));
    }
    let mut interesting_queued = heap.len();
    if interesting_queued == 0 {
        return Ok(out);
    }

    if let Some(s) = stop {
        let stop_ts = commit_obj_timestamp(&store.read_commit(s)?);
        flags.insert(*s, UNINTERESTING);
        timestamps.insert(*s, stop_ts);
        heap.push((stop_ts, *s));
    }

    // Extra slop iterations after `interesting_queued == 0` so slightly clock-skewed `stop` commits
    // finish painting any shared ancestors.
    let mut slop = 8usize;

    while let Some((_, cur)) = heap.pop() {
        let f = flags.get(&cur).copied().unwrap_or(0);
        let is_unint = (f & UNINTERESTING) != 0;
        let mut c = store.read_commit(&cur)?;
        if !is_unint {
            interesting_queued = interesting_queued.saturating_sub(1);
            if emitted.insert(cur) && select(&cur, &mut c)? {
                out.push(cur);
            }
        }
        let prop = if is_unint { UNINTERESTING } else { INTERESTING };
        for p in c.parents {
            let old = flags.get(&p).copied().unwrap_or(0);
            if (old & prop) == prop {
                continue;
            }
            let next = old | prop;
            flags.insert(p, next);
            let pts = match timestamps.get(&p).copied() {
                Some(t) => t,
                None => {
                    let t = commit_obj_timestamp(&store.read_commit(&p)?);
                    timestamps.insert(p, t);
                    t
                }
            };
            if (next & UNINTERESTING) != 0 {
                if (old & INTERESTING) != 0 && (old & UNINTERESTING) == 0 && !emitted.contains(&p) {
                    interesting_queued = interesting_queued.saturating_sub(1);
                }
                heap.push((pts, p));
            } else {
                interesting_queued += 1;
                heap.push((pts, p));
            }
        }
        if interesting_queued == 0 || (stop.is_none() && out.len() >= limit) {
            if stop.is_none() || slop == 0 {
                break;
            }
            slop -= 1;
        }
        // When `stop` is Some, only stop early once we have enough non-excluded items and no
        // higher-timestamp uninteresting work remains pending.
        if stop.is_some() && out.len() >= limit && heap.peek().is_none_or(|(_, o)| (flags.get(o).copied().unwrap_or(0) & UNINTERESTING) == 0) {
            break;
        }
    }

    if stop.is_some() {
        out.retain(|oid| (flags.get(oid).copied().unwrap_or(0) & UNINTERESTING) == 0);
        out.truncate(limit);
    }
    Ok(out)
}

#[derive(Clone, Debug, Serialize)]
pub struct BlameLine {
    pub commit: Oid,
    pub author: String,
    pub timestamp: i64,
    pub line_no: usize,
    pub orig_line_no: usize,
    pub text: String,
}

fn author_name_and_ts(raw: &str) -> (String, i64) {
    let name = raw
        .split_once('<')
        .map(|(n, _)| n.trim())
        .unwrap_or(raw.trim())
        .to_string();
    let mut parts = raw.split_whitespace().rev();
    let _tz = parts.next();
    let ts = parts
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    (name, ts)
}

/// Computes line-level `git blame` attribution directly from `ObjectStore`, optionally accelerated
/// by `PathIndex` (skipping untouched commits in O(1) and following renames when `follow == true`).
pub fn blame_file_indexed(
    store: &ObjectStore,
    path_index: Option<&PathIndex>,
    tip_commit: &Oid,
    path: &[u8],
    start_line: Option<usize>,
    end_line: Option<usize>,
    max_commits: usize,
    follow: bool,
) -> io::Result<Vec<BlameLine>> {
    let tip_c = store.read_commit(tip_commit)?;
    let entry = store
        .lookup_path_shallow(&tip_c.tree, path)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no such path `{}` in {}",
                    String::from_utf8_lossy(path),
                    tip_commit.short(12)
                ),
            )
        })?;
    let tip_blob = store.blob(&entry.oid)?;
    let tip_lines = split_lines(&tip_blob);
    let total = tip_lines.len();
    if total == 0 {
        return Ok(Vec::new());
    }
    let lo = start_line.unwrap_or(1).max(1).min(total);
    let hi = end_line.unwrap_or(total).max(lo).min(total);

    if let Some(idx) = path_index {
        let _ = idx.ensure_indexed(store, tip_commit, max_commits);
    }

    let mut result: Vec<Option<BlameLine>> = vec![None; total];
    let mut active: Vec<(usize, usize)> = ((lo - 1)..hi).map(|i| (i, i)).collect();

    let mut cur_oid = *tip_commit;
    let mut cur_commit = tip_c;
    let mut cur_path = String::from_utf8_lossy(path).into_owned();
    let mut cur_blob_oid = entry.oid;
    let mut cur_blob_bytes = tip_blob.clone();

    for _ in 0..max_commits {
        if active.is_empty() {
            break;
        }
        // O(1) index fast-skip: if PathIndex knows `cur_oid` did NOT touch `cur_path`, jump straight to parent!
        if let Some(idx) = path_index {
            if let Some(rec) = idx.get(&cur_oid) {
                let touched = rec.paths.iter().any(|p| p == &cur_path)
                    || rec.renames.iter().any(|(_, np)| np == &cur_path);
                if !touched {
                    if let Some(p_oid) = rec.first_parent {
                        cur_oid = p_oid;
                        cur_commit = store.read_commit(&p_oid)?;
                        continue;
                    }
                }
            }
        }

        let (author_name, ts) = author_name_and_ts(&cur_commit.author);
        let Some(&parent_oid) = cur_commit.parents.first() else {
            for (final_idx, cur_idx) in active.drain(..) {
                result[final_idx] = Some(BlameLine {
                    commit: cur_oid,
                    author: author_name.clone(),
                    timestamp: ts,
                    line_no: final_idx + 1,
                    orig_line_no: cur_idx + 1,
                    text: String::from_utf8_lossy(tip_lines[final_idx])
                        .trim_end_matches(&['\r', '\n'][..])
                        .to_string(),
                });
            }
            break;
        };

        let parent_commit = store.read_commit(&parent_oid)?;
        let mut parent_path = cur_path.clone();
        let mut parent_entry = store.lookup_path_shallow(&parent_commit.tree, parent_path.as_bytes())?;

        // Follow renames across commits when `cur_path` did not exist in parent.
        if parent_entry.is_none() && follow {
            let renamed_from = if let Some(idx) = path_index {
                idx.get(&cur_oid)
                    .and_then(|rec| {
                        rec.renames
                            .iter()
                            .find(|(_, np)| np == &cur_path)
                            .map(|(op, _)| op.clone())
                    })
            } else {
                None
            };
            let prev_path = match renamed_from {
                Some(p) => Some(p),
                None => {
                    let diff = diff_trees(store, Some(&parent_commit.tree), Some(&cur_commit.tree))?;
                    detect_renames(store, &diff, 50)?
                        .into_iter()
                        .find(|r| r.new_path == cur_path)
                        .map(|r| r.old_path)
                }
            };
            if let Some(old_p) = prev_path {
                if let Some(pe) = store.lookup_path_shallow(&parent_commit.tree, old_p.as_bytes())? {
                    parent_path = old_p;
                    parent_entry = Some(pe);
                }
            }
        }

        match parent_entry {
            None => {
                for (final_idx, cur_idx) in active.drain(..) {
                    result[final_idx] = Some(BlameLine {
                        commit: cur_oid,
                        author: author_name.clone(),
                        timestamp: ts,
                        line_no: final_idx + 1,
                        orig_line_no: cur_idx + 1,
                        text: String::from_utf8_lossy(tip_lines[final_idx])
                            .trim_end_matches(&['\r', '\n'][..])
                            .to_string(),
                    });
                }
                break;
            }
            Some(pe) if pe.oid == cur_blob_oid => {
                cur_oid = parent_oid;
                cur_commit = parent_commit;
                cur_path = parent_path;
            }
            Some(pe) => {
                let parent_blob = store.blob(&pe.oid)?;
                let p_lines = split_lines(&parent_blob);
                let c_lines = split_lines(&cur_blob_bytes);
                let matches = diff_matches(&p_lines, &c_lines);
                let mut cur_to_parent: HashMap<usize, usize> = HashMap::with_capacity(matches.len());
                for (pi, ci) in matches {
                    cur_to_parent.insert(ci, pi);
                }
                let mut next_active = Vec::with_capacity(active.len());
                for (final_idx, cur_idx) in active {
                    if let Some(&pi) = cur_to_parent.get(&cur_idx) {
                        next_active.push((final_idx, pi));
                    } else {
                        result[final_idx] = Some(BlameLine {
                            commit: cur_oid,
                            author: author_name.clone(),
                            timestamp: ts,
                            line_no: final_idx + 1,
                            orig_line_no: cur_idx + 1,
                            text: String::from_utf8_lossy(tip_lines[final_idx])
                                .trim_end_matches(&['\r', '\n'][..])
                                .to_string(),
                        });
                    }
                }
                active = next_active;
                cur_oid = parent_oid;
                cur_commit = parent_commit;
                cur_path = parent_path;
                cur_blob_oid = pe.oid;
                cur_blob_bytes = parent_blob;
            }
        }
    }

    if !active.is_empty() {
        let (author_name, ts) = author_name_and_ts(&cur_commit.author);
        for (final_idx, cur_idx) in active {
            result[final_idx] = Some(BlameLine {
                commit: cur_oid,
                author: author_name.clone(),
                timestamp: ts,
                line_no: final_idx + 1,
                orig_line_no: cur_idx + 1,
                text: String::from_utf8_lossy(tip_lines[final_idx])
                    .trim_end_matches(&['\r', '\n'][..])
                    .to_string(),
            });
        }
    }

    Ok(result.into_iter().flatten().collect())
}

/// Computes line-level `git blame` attribution directly from `ObjectStore` (pure read-only, zero FUSE cost).
#[allow(dead_code)]
pub fn blame_file(
    store: &ObjectStore,
    tip_commit: &Oid,
    path: &[u8],
    start_line: Option<usize>,
    end_line: Option<usize>,
    max_commits: usize,
) -> io::Result<Vec<BlameLine>> {
    blame_file_indexed(store, None, tip_commit, path, start_line, end_line, max_commits, true)
}

/// Computes `git describe --tags` for `tip` given `refs/tags/<name> -> commit_oid` pairs.
pub fn describe_commit(
    store: &ObjectStore,
    tag_map: &HashMap<Oid, Vec<String>>,
    tip: &Oid,
    abbrev: usize,
    long: bool,
) -> io::Result<Option<String>> {
    if tag_map.is_empty() {
        return Ok(None);
    }
    let mut visited: HashSet<Oid> = HashSet::new();
    let mut queue: std::collections::VecDeque<(Oid, usize)> = std::collections::VecDeque::new();
    visited.insert(*tip);
    queue.push_back((*tip, 0));
    let mut steps = 0usize;

    while let Some((cur, dist)) = queue.pop_front() {
        if let Some(tags) = tag_map.get(&cur) {
            if let Some(tag) = tags.first() {
                if abbrev == 0 && !long {
                    return Ok(Some(tag.clone()));
                }
                if dist == 0 && !long {
                    return Ok(Some(tag.clone()));
                }
                let n = abbrev.max(7).min(40);
                return Ok(Some(format!("{tag}-{dist}-g{}", tip.short(n))));
            }
        }
        steps += 1;
        if steps > 100_000 {
            break;
        }
        if let Ok(c) = store.read_commit(&cur) {
            for p in c.parents {
                if visited.insert(p) {
                    queue.push_back((p, dist + 1));
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_trees_does_not_resolve_blob_sizes() {
        let tmp = std::env::temp_dir().join(format!("giv-diff-shallow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();
        let old_blob = Oid::from_bytes(&[0x51; 20]).unwrap();
        let new_blob = Oid::from_bytes(&[0x52; 20]).unwrap();
        let old_tree = Tree::from_entries(vec![TreeEntry {
            name: b"file.txt".to_vec().into_boxed_slice(),
            kind: EntryKind::File,
            oid: old_blob,
            size: 0,
        }]);
        let new_tree = Tree::from_entries(vec![TreeEntry {
            name: b"file.txt".to_vec().into_boxed_slice(),
            kind: EntryKind::File,
            oid: new_blob,
            size: 0,
        }]);
        let old_oid = store
            .put_object(crate::oid::ObjKind::Tree, &old_tree.encode_git())
            .unwrap();
        let new_oid = store
            .put_object(crate::oid::ObjKind::Tree, &new_tree.encode_git())
            .unwrap();

        let diff = diff_trees(&store, Some(&old_oid), Some(&new_oid)).unwrap();
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].status, "M");
        assert_eq!(diff[0].old_oid, Some(old_blob));
        assert_eq!(diff[0].new_oid, Some(new_blob));
        assert!(store.tree(&old_oid).is_err());

        drop(store);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn index_patch_preserves_new_head_and_refuses_uncertain_context() {
        let base = (0..40).map(|i| format!("line {i}\n")).collect::<String>();
        let saved = base.replace("line 8\n", "saved\n").replace("line 24\n", "second\n");
        let current = format!("prefix\n{}", base.replace("line 36\n", "upstream\n"));
        let expected = format!("prefix\n{}", saved.replace("line 36\n", "upstream\n"));
        assert_eq!(
            apply_index_patch(base.as_bytes(), saved.as_bytes(), current.as_bytes()),
            Some(expected.into_bytes())
        );
        assert!(apply_index_patch(base.as_bytes(), saved.as_bytes(), saved.as_bytes()).is_none());
        let changed_context = current.replace("line 10\n", "local context\n");
        assert!(apply_index_patch(base.as_bytes(), saved.as_bytes(), changed_context.as_bytes()).is_none());
        let repeated = format!("{current}{current}");
        assert!(apply_index_patch(base.as_bytes(), saved.as_bytes(), repeated.as_bytes()).is_none());
        assert!(apply_index_patch(b"a\0b", b"a\0saved", b"a\0local").is_none());
        assert_eq!(apply_index_patch(b"a\nb", b"a\nnew", b"a\nb"), Some(b"a\nnew".to_vec()));
    }

    #[test]
    fn clean_non_overlapping_3way_merge_and_conflict_detection() {
        let base = b"line1\nline2\nline3\nline4\nline5\n";
        let ours = b"LINE1\nline2\nline3\nline4\nline5\n";
        let theirs = b"line1\nline2\nline3\nline4\nLINE5\n";
        match merge_blobs_3way(base, ours, theirs) {
            BlobMerge::Clean(m) => assert_eq!(m, b"LINE1\nline2\nline3\nline4\nLINE5\n"),
            BlobMerge::Conflict => panic!("expected clean merge"),
        }

        let conflict_theirs = b"OTHER1\nline2\nline3\nline4\nline5\n";
        assert!(matches!(merge_blobs_3way(base, ours, conflict_theirs), BlobMerge::Conflict));
    }

    #[test]
    fn tree_merge_skips_untouched_subtrees() {
        let tmp = std::env::temp_dir().join(format!("giv-merge-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = ObjectStore::open(&tmp, None).unwrap();
        let b1 = store.write_blob(b"a\nb\nc\n").unwrap();
        let b2 = store.write_blob(b"x\ny\nz\n").unwrap();
        let base_t = store
            .patch_tree(
                store.empty_tree_oid().unwrap(),
                &[
                    crate::store::TreePatch::Set { path: b"dir1/f.txt".to_vec(), kind: EntryKind::File, oid: b1, size: 6 },
                    crate::store::TreePatch::Set { path: b"dir2/g.txt".to_vec(), kind: EntryKind::File, oid: b2, size: 6 },
                ],
            )
            .unwrap();
        let b1_o = store.write_blob(b"A\nb\nc\n").unwrap();
        let b1_t = store.write_blob(b"a\nb\nC\n").unwrap();
        let ours_t = store
            .patch_tree(base_t, &[crate::store::TreePatch::Set { path: b"dir1/f.txt".to_vec(), kind: EntryKind::File, oid: b1_o, size: 6 }])
            .unwrap();
        let theirs_t = store
            .patch_tree(base_t, &[crate::store::TreePatch::Set { path: b"dir1/f.txt".to_vec(), kind: EntryKind::File, oid: b1_t, size: 6 }])
            .unwrap();

        let res = merge_trees(&store, Some(base_t), Some(ours_t), Some(theirs_t)).unwrap();
        assert!(res.conflicts.is_empty());
        let merged_e = store.lookup_path(&res.tree_oid, b"dir1/f.txt").unwrap().unwrap();
        assert_eq!(&*store.blob(&merged_e.oid).unwrap(), b"A\nb\nC\n");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn abutting_edits_symlink_conflicts_unified_diff_and_true_lca() {
        // Abutting edits on adjacent lines must conflict (matching Git xdiff).
        let base = b"l1\nl2\nl3\nl4\n";
        let ours = b"l1\nL2\nl3\nl4\n";
        let theirs = b"l1\nl2\nL3\nl4\n";
        assert!(matches!(merge_blobs_3way(base, ours, theirs), BlobMerge::Conflict));

        // Unified diff headers for empty add/delete + no-trailing-newline marker.
        let add_diff = unified_diff("new.txt", None, Some(b"a\nb"), 3);
        assert!(add_diff.contains("@@ -0,0 +1,2 @@"), "{add_diff}");
        assert!(add_diff.contains("\\ No newline at end of file"), "{add_diff}");
        let del_diff = unified_diff("old.txt", Some(b"x\ny\n"), None, 3);
        assert!(del_diff.contains("@@ -1,2 +0,0 @@"), "{del_diff}");

        let tmp = std::env::temp_dir().join(format!("giv-merge-lca-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = ObjectStore::open(&tmp, None).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        // Symlink conflict when both sides change symlink target differently; clean when identical.
        let s_base = store.write_blob(b"target-0").unwrap();
        let s_ours = store.write_blob(b"target-1").unwrap();
        let s_theirs = store.write_blob(b"target-2").unwrap();
        let t_base = store
            .patch_tree(empty, &[crate::store::TreePatch::Set { path: b"lnk".to_vec(), kind: EntryKind::Link, oid: s_base, size: 8 }])
            .unwrap();
        let t_ours = store
            .patch_tree(empty, &[crate::store::TreePatch::Set { path: b"lnk".to_vec(), kind: EntryKind::Link, oid: s_ours, size: 8 }])
            .unwrap();
        let t_theirs = store
            .patch_tree(empty, &[crate::store::TreePatch::Set { path: b"lnk".to_vec(), kind: EntryKind::Link, oid: s_theirs, size: 8 }])
            .unwrap();
        let conflict_res = merge_trees(&store, Some(t_base), Some(t_ours), Some(t_theirs)).unwrap();
        assert_eq!(conflict_res.conflicts.len(), 1);
        let clean_res = merge_trees(&store, Some(t_base), Some(t_ours), Some(t_ours)).unwrap();
        assert!(clean_res.conflicts.is_empty());

        // True LCA on skewed timestamps: root(1000) -> mid(1005) -> a(1010), b(1011)
        // plus side branch from root(1000) -> side(5000) merged into a(5010) and b(5020):
        // LCA(a, b) must be `side` or `mid`, NOT `root`!
        let mk = |parents: Vec<Oid>, ts: i64, msg: &str| {
            store
                .write_commit(&crate::store::CommitObj {
                    tree: empty,
                    parents,
                    author: format!("a <a@b> {ts} +0000"),
                    committer: format!("a <a@b> {ts} +0000"),
                    message: format!("{msg}\n"),
                    extra_headers: vec![],
                })
                .unwrap()
        };
        let root = mk(vec![], 1000, "root");
        let mid = mk(vec![root], 1005, "mid");
        let a_branch = mk(vec![mid], 1010, "a1");
        let b_branch = mk(vec![mid], 1011, "b1");
        // Merge a_branch into b2 with lower timestamp than a2 to test timestamp paint-down.
        let b2 = mk(vec![b_branch, a_branch], 1020, "b2");
        let a2 = mk(vec![a_branch], 1030, "a2");
        assert_eq!(merge_base(&store, &a2, &b2).unwrap(), Some(a_branch));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn marked_merge_blame_and_describe() {
        // Marked 3-way merge cleanly merges non-overlapping hunks while marking overlaps.
        let base = b"top\nmid1\nmid2\nmid3\nbot\n";
        let ours = b"TOP_OURS\nmid1\nmid2_OURS\nmid3\nbot\n";
        let theirs = b"top\nmid1\nmid2_THEIRS\nmid3\nBOT_THEIRS\n";
        let (merged, conflicted) = merge_blobs_3way_marked(base, ours, theirs, "HEAD", "feat");
        assert!(conflicted);
        let text = String::from_utf8(merged).unwrap();
        assert!(text.contains("TOP_OURS\n"), "{text}");
        assert!(text.contains("BOT_THEIRS\n"), "{text}");
        assert!(text.contains("<<<<<<< HEAD\nmid2_OURS\n=======\nmid2_THEIRS\n>>>>>>> feat\n"), "{text}");

        // Blame and describe over a 3-commit history with a tag on commit #1.
        let tmp = std::env::temp_dir().join(format!("giv-merge-blame-desc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = ObjectStore::open(&tmp, None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let mk_commit = |tree: Oid, parents: Vec<Oid>, author: &str, ts: i64, msg: &str| {
            store
                .write_commit(&crate::store::CommitObj {
                    tree,
                    parents,
                    author: format!("{author} <{author}@x> {ts} +0000"),
                    committer: format!("{author} <{author}@x> {ts} +0000"),
                    message: format!("{msg}\n"),
                    extra_headers: vec![],
                })
                .unwrap()
        };

        let b1 = store.write_blob(b"line1\nline2\nline3\n").unwrap();
        let t1 = store
            .patch_tree(
                empty,
                &[crate::store::TreePatch::Set {
                    path: b"f.txt".to_vec(),
                    kind: EntryKind::File,
                    oid: b1,
                    size: 18,
                }],
            )
            .unwrap();
        let c1 = mk_commit(t1, vec![], "Alice", 1000, "c1");

        let b2 = store.write_blob(b"line1\nLINE2_BOB\nline3\n").unwrap();
        let t2 = store
            .patch_tree(
                t1,
                &[crate::store::TreePatch::Set {
                    path: b"f.txt".to_vec(),
                    kind: EntryKind::File,
                    oid: b2,
                    size: 22,
                }],
            )
            .unwrap();
        let c2 = mk_commit(t2, vec![c1], "Bob", 2000, "c2");

        let b3 = store.write_blob(b"line1\nLINE2_BOB\nline3\nline4_carol\n").unwrap();
        let t3 = store
            .patch_tree(
                t2,
                &[crate::store::TreePatch::Set {
                    path: b"f.txt".to_vec(),
                    kind: EntryKind::File,
                    oid: b3,
                    size: 34,
                }],
            )
            .unwrap();
        let c3 = mk_commit(t3, vec![c2], "Carol", 3000, "c3");

        let blamed = blame_file(&store, &c3, b"f.txt", None, None, 100).unwrap();
        assert_eq!(blamed.len(), 4);
        assert_eq!(blamed[0].author, "Alice");
        assert_eq!(blamed[1].author, "Bob");
        assert_eq!(blamed[2].author, "Alice");
        assert_eq!(blamed[3].author, "Carol");

        let mut tags = HashMap::new();
        tags.insert(c1, vec!["v1.0.0".to_string()]);
        assert_eq!(describe_commit(&store, &tags, &c1, 7, false).unwrap().as_deref(), Some("v1.0.0"));
        assert_eq!(
            describe_commit(&store, &tags, &c3, 0, false).unwrap().as_deref(),
            Some("v1.0.0")
        );
        let desc = describe_commit(&store, &tags, &c3, 7, true).unwrap().unwrap();
        assert_eq!(desc, format!("v1.0.0-2-g{}", c3.short(7)));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rename_aware_3way_merge_handles_modify_rename_and_conflicts() {
        let tmp = std::env::temp_dir().join(format!("giv-rename-merge-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp, None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let base_body = b"line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let ours_body = b"line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8-ours\n";
        let theirs_body = b"line1-theirs\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";

        let b_oid = store.write_blob(base_body).unwrap();
        let o_oid = store.write_blob(ours_body).unwrap();
        let t_oid = store.write_blob(theirs_body).unwrap();

        let base_t = store
            .patch_tree(
                empty,
                &[TreePatch::Set {
                    path: b"src/a.txt".to_vec(),
                    kind: EntryKind::File,
                    oid: b_oid,
                    size: base_body.len() as u64,
                }],
            )
            .unwrap();
        // Ours renames `src/a.txt` -> `src/b.txt` AND edits line 8.
        let ours_t = store
            .patch_tree(
                base_t,
                &[
                    TreePatch::Delete { path: b"src/a.txt".to_vec() },
                    TreePatch::Set {
                        path: b"src/b.txt".to_vec(),
                        kind: EntryKind::File,
                        oid: o_oid,
                        size: ours_body.len() as u64,
                    },
                ],
            )
            .unwrap();
        // Theirs edits line 1 of `src/a.txt` in place.
        let theirs_t = store
            .patch_tree(
                base_t,
                &[TreePatch::Set {
                    path: b"src/a.txt".to_vec(),
                    kind: EntryKind::File,
                    oid: t_oid,
                    size: theirs_body.len() as u64,
                }],
            )
            .unwrap();

        let res = merge_trees(&store, Some(base_t), Some(ours_t), Some(theirs_t)).unwrap();
        assert!(res.conflicts.is_empty(), "rename+modify must merge cleanly: {:?}", res.conflicts);
        assert!(store.lookup_path(&res.tree_oid, b"src/a.txt").unwrap().is_none());
        let merged_entry = store.lookup_path(&res.tree_oid, b"src/b.txt").unwrap().unwrap();
        let merged_bytes = store.blob(&merged_entry.oid).unwrap();
        assert_eq!(
            merged_bytes.as_slice(),
            b"line1-theirs\nline2\nline3\nline4\nline5\nline6\nline7\nline8-ours\n"
        );

        // Rename/rename to different destinations must surface an explicit conflict.
        let theirs_ren2 = store
            .patch_tree(
                base_t,
                &[
                    TreePatch::Delete { path: b"src/a.txt".to_vec() },
                    TreePatch::Set {
                        path: b"src/c.txt".to_vec(),
                        kind: EntryKind::File,
                        oid: t_oid,
                        size: theirs_body.len() as u64,
                    },
                ],
            )
            .unwrap();
        let rr = merge_trees(&store, Some(base_t), Some(ours_t), Some(theirs_ren2)).unwrap();
        assert!(rr.conflicts.iter().any(|c| c.reason.contains("rename/rename")));
        let mut paths: Vec<_> = rr.conflicts.iter().map(|c| c.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            ["src/a.txt", "src/b.txt", "src/c.txt"],
            "rename/rename must expose the deleted source and both destination stages: {:?}",
            rr.conflicts
        );
        let conflict = |path: &str| rr.conflicts.iter().find(|c| c.path == path).unwrap();
        assert_eq!(
            (
                conflict("src/a.txt").base,
                conflict("src/a.txt").ours,
                conflict("src/a.txt").theirs,
            ),
            (Some(b_oid), None, None)
        );
        assert_eq!(
            (
                conflict("src/b.txt").base,
                conflict("src/b.txt").ours,
                conflict("src/b.txt").theirs,
            ),
            (None, Some(o_oid), None)
        );
        assert_eq!(
            (
                conflict("src/c.txt").base,
                conflict("src/c.txt").ours,
                conflict("src/c.txt").theirs,
            ),
            (None, None, Some(t_oid))
        );
        assert_ne!(conflict("src/b.txt").ours, conflict("src/c.txt").theirs);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rename_conflict_preserves_gitlink_kind_and_oids() {
        let tmp = std::env::temp_dir().join(format!("giv-module-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let base_oid = Oid::from_bytes(&[0x11; 20]).unwrap();
        let base_t = store
            .patch_tree(
                empty,
                &[TreePatch::Set {
                    path: b"sub".to_vec(),
                    kind: EntryKind::Module,
                    oid: base_oid,
                    size: 0,
                }],
            )
            .unwrap();
        let ours_t = store
            .patch_tree(
                base_t,
                &[
                    TreePatch::Delete { path: b"sub".to_vec() },
                    TreePatch::Set {
                        path: b"ours-sub".to_vec(),
                        kind: EntryKind::Module,
                        oid: base_oid,
                        size: 0,
                    },
                ],
            )
            .unwrap();
        let theirs_t = store
            .patch_tree(
                base_t,
                &[
                    TreePatch::Delete { path: b"sub".to_vec() },
                    TreePatch::Set {
                        path: b"theirs-sub".to_vec(),
                        kind: EntryKind::Module,
                        oid: base_oid,
                        size: 0,
                    },
                ],
            )
            .unwrap();

        let res = merge_trees(&store, Some(base_t), Some(ours_t), Some(theirs_t)).unwrap();
        let by_path: HashMap<_, _> = res.conflicts.iter().map(|c| (c.path.as_str(), c)).collect();
        assert_eq!(by_path.len(), 3, "{:?}", res.conflicts);
        assert_eq!(by_path["sub"].base_kind, Some(EntryKind::Module));
        assert_eq!(by_path["ours-sub"].ours_kind, Some(EntryKind::Module));
        assert_eq!(by_path["theirs-sub"].theirs_kind, Some(EntryKind::Module));
        assert_eq!(by_path["ours-sub"].ours, Some(base_oid));
        assert_eq!(by_path["theirs-sub"].theirs, Some(base_oid));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn directory_rename_redirects_new_file_and_indexed_blame_follows_renames() {
        let tmp = std::env::temp_dir().join(format!("giv-dir-ren-blame-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let f1 = store.write_blob(b"alpha 1\nalpha 2\nalpha 3\n").unwrap();
        let f2 = store.write_blob(b"beta 1\nbeta 2\nbeta 3\n").unwrap();
        let f3 = store.write_blob(b"gamma added by theirs\n").unwrap();

        let base_t = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b"old_pkg/f1.rs".to_vec(), kind: EntryKind::File, oid: f1, size: 24 },
                    TreePatch::Set { path: b"old_pkg/f2.rs".to_vec(), kind: EntryKind::File, oid: f2, size: 21 },
                ],
            )
            .unwrap();
        let ours_t = store
            .patch_tree(
                base_t,
                &[
                    TreePatch::Delete { path: b"old_pkg/f1.rs".to_vec() },
                    TreePatch::Delete { path: b"old_pkg/f2.rs".to_vec() },
                    TreePatch::Set { path: b"new_pkg/f1.rs".to_vec(), kind: EntryKind::File, oid: f1, size: 24 },
                    TreePatch::Set { path: b"new_pkg/f2.rs".to_vec(), kind: EntryKind::File, oid: f2, size: 21 },
                ],
            )
            .unwrap();
        let theirs_t = store
            .patch_tree(
                base_t,
                &[TreePatch::Set {
                    path: b"old_pkg/f3.rs".to_vec(),
                    kind: EntryKind::File,
                    oid: f3,
                    size: 22,
                }],
            )
            .unwrap();

        let res = merge_trees(&store, Some(base_t), Some(ours_t), Some(theirs_t)).unwrap();
        assert!(res.conflicts.is_empty());
        assert!(store.lookup_path(&res.tree_oid, b"old_pkg/f3.rs").unwrap().is_none());
        assert_eq!(store.lookup_path(&res.tree_oid, b"new_pkg/f3.rs").unwrap().unwrap().oid, f3);

        // Verify indexed blame follows rename `old_pkg/f1.rs` -> `new_pkg/f1.rs` back to Alice.
        let c1 = store
            .write_commit(&crate::store::CommitObj {
                tree: base_t,
                parents: vec![],
                author: "Alice <a@x> 100 +0000".into(),
                committer: "Alice <a@x> 100 +0000".into(),
                message: "init\n".into(),
                extra_headers: vec![],
            })
            .unwrap();
        let f1_v2 = store.write_blob(b"alpha 1\nalpha 2\nalpha 3\nalpha 4 bob\n").unwrap();
        let t2 = store
            .patch_tree(
                ours_t,
                &[TreePatch::Set {
                    path: b"new_pkg/f1.rs".to_vec(),
                    kind: EntryKind::File,
                    oid: f1_v2,
                    size: 36,
                }],
            )
            .unwrap();
        let c2 = store
            .write_commit(&crate::store::CommitObj {
                tree: t2,
                parents: vec![c1],
                author: "Bob <b@x> 200 +0000".into(),
                committer: "Bob <b@x> 200 +0000".into(),
                message: "rename and append\n".into(),
                extra_headers: vec![],
            })
            .unwrap();
        let pidx = PathIndex::open(&tmp, false).unwrap();
        let blamed = blame_file_indexed(&store, Some(&pidx), &c2, b"new_pkg/f1.rs", None, None, 100, true).unwrap();
        assert_eq!(blamed.len(), 4);
        assert_eq!(blamed[0].author, "Alice");
        assert_eq!(blamed[3].author, "Bob");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn criss_cross_merge_constructs_virtual_merge_base() {
        let tmp = std::env::temp_dir().join(format!("giv-crisscross-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = ObjectStore::open(&tmp, None).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        let mk_commit = |tree: Oid, parents: Vec<Oid>, ts: i64, msg: &str| {
            store
                .write_commit(&crate::store::CommitObj {
                    tree,
                    parents,
                    author: format!("T <t@e> {ts} +0000"),
                    committer: format!("T <t@e> {ts} +0000"),
                    message: format!("{msg}\n"),
                    extra_headers: vec![],
                })
                .unwrap()
        };
        let mk_tree = |a: &[u8], b: &[u8]| {
            let oa = store.write_blob(a).unwrap();
            let ob = store.write_blob(b).unwrap();
            store
                .patch_tree(
                    empty,
                    &[
                        TreePatch::Set {
                            path: b"a.txt".to_vec(),
                            kind: EntryKind::File,
                            oid: oa,
                            size: a.len() as u64,
                        },
                        TreePatch::Set {
                            path: b"b.txt".to_vec(),
                            kind: EntryKind::File,
                            oid: ob,
                            size: b.len() as u64,
                        },
                    ],
                )
                .unwrap()
        };

        // Base: a=v0, b=v0
        // A1 (parent Base): a=v1, b=v0
        // B1 (parent Base): a=v0, b=v1
        // M1 (parents A1, B1): a=v2, b=v1  (merges B1 into A1 and advances a -> v2)
        // M2 (parents B1, A1): a=v1, b=v2  (merges A1 into B1 and advances b -> v2)
        // Criss-cross merge(M1, M2) has TWO minimal LCAs (A1 and B1):
        //   - Single LCA A1 would see base(b)=v0, M1(b)=v1, M2(b)=v2 -> FALSE CONFLICT on b.txt!
        //   - Single LCA B1 would see base(a)=v0, M1(a)=v2, M2(a)=v1 -> FALSE CONFLICT on a.txt!
        //   - Virtual merge base merge(A1, B1) has a=v1, b=v1 -> CLEAN MERGE (a=v2, b=v2)!
        let c_base = mk_commit(mk_tree(b"a0\n", b"b0\n"), vec![], 100, "base");
        let c_a1 = mk_commit(mk_tree(b"a1\n", b"b0\n"), vec![c_base], 200, "a1");
        let c_b1 = mk_commit(mk_tree(b"a0\n", b"b1\n"), vec![c_base], 201, "b1");
        let t_m1 = mk_tree(b"a2\n", b"b1\n");
        let t_m2 = mk_tree(b"a1\n", b"b2\n");
        let c_m1 = mk_commit(t_m1, vec![c_a1, c_b1], 300, "m1");
        let c_m2 = mk_commit(t_m2, vec![c_b1, c_a1], 301, "m2");

        let lcas = merge_bases(&store, &c_m1, &c_m2).unwrap();
        assert_eq!(lcas.len(), 2, "criss-cross must find both minimal LCAs: {lcas:?}");

        let vbase = resolve_merge_base_tree(&store, &c_m1, &c_m2).unwrap();
        let res = merge_trees(&store, vbase, Some(t_m1), Some(t_m2)).unwrap();
        assert!(res.conflicts.is_empty(), "virtual merge base must eliminate false criss-cross conflict: {:?}", res.conflicts);
        let a_oid = store.lookup_path(&res.tree_oid, b"a.txt").unwrap().unwrap().oid;
        let b_oid = store.lookup_path(&res.tree_oid, b"b.txt").unwrap().unwrap().oid;
        assert_eq!(&*store.blob(&a_oid).unwrap(), b"a2\n");
        assert_eq!(&*store.blob(&b_oid).unwrap(), b"b2\n");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unified_diff_with_modes_emits_mode_only_header() {
        let d = unified_diff_with_modes(
            "run.sh",
            Some(b"#!/bin/sh\necho hi\n"),
            Some(b"#!/bin/sh\necho hi\n"),
            Some(0o100644),
            Some(0o100755),
            3,
        );
        assert!(d.contains("diff --git a/run.sh b/run.sh\n"), "{d}");
        assert!(d.contains("old mode 100644\nnew mode 100755\n"), "{d}");
        assert!(!d.contains("@@"), "mode-only diff must not emit hunks: {d}");

        let empty = unified_diff_with_modes(
            "run.sh",
            Some(b"same\n"),
            Some(b"same\n"),
            Some(0o100644),
            Some(0o100644),
            3,
        );
        assert!(empty.is_empty(), "identical bytes and mode must produce empty diff: {empty}");
    }

    #[test]
    fn directory_rename_skipped_when_old_dir_still_has_files() {
        let tmp = std::env::temp_dir().join(format!("giv-dir-ren-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let a = store.write_blob(b"alpha\n").unwrap();
        let b = store.write_blob(b"beta\n").unwrap();
        let stay = store.write_blob(b"stay in utils\n").unwrap();
        let newf = store.write_blob(b"new util\n").unwrap();

        let base_t = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b"src/utils/a.rs".to_vec(), kind: EntryKind::File, oid: a, size: 6 },
                    TreePatch::Set { path: b"src/utils/b.rs".to_vec(), kind: EntryKind::File, oid: b, size: 5 },
                    TreePatch::Set { path: b"src/utils/stay.rs".to_vec(), kind: EntryKind::File, oid: stay, size: 14 },
                ],
            )
            .unwrap();
        // Ours moves 2 files out of src/utils -> src/net, but src/utils/stay.rs remains in src/utils.
        let ours_t = store
            .patch_tree(
                base_t,
                &[
                    TreePatch::Delete { path: b"src/utils/a.rs".to_vec() },
                    TreePatch::Delete { path: b"src/utils/b.rs".to_vec() },
                    TreePatch::Set { path: b"src/net/a.rs".to_vec(), kind: EntryKind::File, oid: a, size: 6 },
                    TreePatch::Set { path: b"src/net/b.rs".to_vec(), kind: EntryKind::File, oid: b, size: 5 },
                ],
            )
            .unwrap();
        // Theirs adds a new file to src/utils/.
        let theirs_t = store
            .patch_tree(
                base_t,
                &[TreePatch::Set { path: b"src/utils/new.rs".to_vec(), kind: EntryKind::File, oid: newf, size: 9 }],
            )
            .unwrap();

        let res = merge_trees(&store, Some(base_t), Some(ours_t), Some(theirs_t)).unwrap();
        assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
        assert!(res.notices.is_empty(), "partial refactor must not emit redirect notice: {:?}", res.notices);
        assert_eq!(store.lookup_path(&res.tree_oid, b"src/utils/new.rs").unwrap().unwrap().oid, newf);
        assert!(store.lookup_path(&res.tree_oid, b"src/net/new.rs").unwrap().is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn directory_rename_nested_subpath_and_collisions() {
        let tmp = std::env::temp_dir().join(format!("giv-dir-ren-collide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let fb = store.write_blob(b"b\n").unwrap();
        let fc = store.write_blob(b"c\n").unwrap();
        let f_ours = store.write_blob(b"ours new\n").unwrap();
        let f_theirs = store.write_blob(b"theirs new\n").unwrap();

        let base_t = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b"z/b.txt".to_vec(), kind: EntryKind::File, oid: fb, size: 2 },
                    TreePatch::Set { path: b"z/c.txt".to_vec(), kind: EntryKind::File, oid: fc, size: 2 },
                ],
            )
            .unwrap();
        let ours_mv = store
            .patch_tree(
                base_t,
                &[
                    TreePatch::Delete { path: b"z/b.txt".to_vec() },
                    TreePatch::Delete { path: b"z/c.txt".to_vec() },
                    TreePatch::Set { path: b"y/b.txt".to_vec(), kind: EntryKind::File, oid: fb, size: 2 },
                    TreePatch::Set { path: b"y/c.txt".to_vec(), kind: EntryKind::File, oid: fc, size: 2 },
                ],
            )
            .unwrap();

        // 1. Nested subpath under vacated dir redirects cleanly with notice.
        let theirs_nested = store
            .patch_tree(
                base_t,
                &[TreePatch::Set { path: b"z/sub/deep.txt".to_vec(), kind: EntryKind::File, oid: f_theirs, size: 11 }],
            )
            .unwrap();
        let r_nested = merge_trees(&store, Some(base_t), Some(ours_mv), Some(theirs_nested)).unwrap();
        assert!(r_nested.conflicts.is_empty(), "{:?}", r_nested.conflicts);
        assert!(store.lookup_path(&r_nested.tree_oid, b"z/sub/deep.txt").unwrap().is_none());
        assert_eq!(store.lookup_path(&r_nested.tree_oid, b"y/sub/deep.txt").unwrap().unwrap().oid, f_theirs);
        assert!(
            r_nested.notices.iter().any(|n| n.contains("Path updated:") && n.contains("y/sub/deep.txt")),
            "expected Path updated notice: {:?}",
            r_nested.notices
        );

        // 2. Target add collision (different bytes) produces explicit conflict and removes old path.
        let ours_with_new = store
            .patch_tree(
                ours_mv,
                &[TreePatch::Set { path: b"y/new.txt".to_vec(), kind: EntryKind::File, oid: f_ours, size: 9 }],
            )
            .unwrap();
        let theirs_with_new = store
            .patch_tree(
                base_t,
                &[TreePatch::Set { path: b"z/new.txt".to_vec(), kind: EntryKind::File, oid: f_theirs, size: 11 }],
            )
            .unwrap();
        let r_col = merge_trees(&store, Some(base_t), Some(ours_with_new), Some(theirs_with_new)).unwrap();
        assert_eq!(r_col.conflicts.len(), 1, "{:?}", r_col.conflicts);
        assert_eq!(r_col.conflicts[0].path, "y/new.txt");
        assert!(r_col.conflicts[0].reason.contains("directory rename/add conflict"));
        assert_eq!(r_col.conflicts[0].ours, Some(f_ours));
        assert_eq!(r_col.conflicts[0].theirs, Some(f_theirs));
        assert!(store.lookup_path(&r_col.tree_oid, b"z/new.txt").unwrap().is_none());

        // 3. Target add collision with identical bytes merges cleanly.
        let theirs_same = store
            .patch_tree(
                base_t,
                &[TreePatch::Set { path: b"z/new.txt".to_vec(), kind: EntryKind::File, oid: f_ours, size: 9 }],
            )
            .unwrap();
        let r_same = merge_trees(&store, Some(base_t), Some(ours_with_new), Some(theirs_same)).unwrap();
        assert!(r_same.conflicts.is_empty(), "{:?}", r_same.conflicts);
        assert!(store.lookup_path(&r_same.tree_oid, b"z/new.txt").unwrap().is_none());
        assert_eq!(store.lookup_path(&r_same.tree_oid, b"y/new.txt").unwrap().unwrap().oid, f_ours);

        // 4. Target directory collision and non-dir ancestor collision surface explicit conflicts without clobbering.
        let ours_dir_target = store
            .patch_tree(
                ours_mv,
                &[TreePatch::Set { path: b"y/new.txt/child.txt".to_vec(), kind: EntryKind::File, oid: f_ours, size: 9 }],
            )
            .unwrap();
        let r_df = merge_trees(&store, Some(base_t), Some(ours_dir_target), Some(theirs_with_new)).unwrap();
        assert_eq!(r_df.conflicts.len(), 1, "{:?}", r_df.conflicts);
        assert_eq!(r_df.conflicts[0].path, "z/new.txt");
        assert!(r_df.conflicts[0].reason.contains("file-directory conflict"));
        assert_eq!(store.lookup_path(&r_df.tree_oid, b"y/new.txt/child.txt").unwrap().unwrap().oid, f_ours);

        let ours_file_anc = store
            .patch_tree(
                ours_mv,
                &[TreePatch::Set { path: b"y/sub".to_vec(), kind: EntryKind::File, oid: f_ours, size: 9 }],
            )
            .unwrap();
        let r_anc = merge_trees(&store, Some(base_t), Some(ours_file_anc), Some(theirs_nested)).unwrap();
        assert_eq!(r_anc.conflicts.len(), 1, "{:?}", r_anc.conflicts);
        assert_eq!(r_anc.conflicts[0].path, "z/sub/deep.txt");
        assert_eq!(store.lookup_path(&r_anc.tree_oid, b"y/sub").unwrap().unwrap().oid, f_ours);

        // 5. Cross-side 2-to-1 directory rename collision (ours z->x + adds y/wham, theirs y->x + adds z/wham).
        let fd = store.write_blob(b"d\n").unwrap();
        let fe = store.write_blob(b"e\n").unwrap();
        let base_2to1 = store
            .patch_tree(
                base_t,
                &[
                    TreePatch::Set { path: b"y/d.txt".to_vec(), kind: EntryKind::File, oid: fd, size: 2 },
                    TreePatch::Set { path: b"y/e.txt".to_vec(), kind: EntryKind::File, oid: fe, size: 2 },
                ],
            )
            .unwrap();
        let ours_2to1 = store
            .patch_tree(
                base_2to1,
                &[
                    TreePatch::Delete { path: b"z/b.txt".to_vec() },
                    TreePatch::Delete { path: b"z/c.txt".to_vec() },
                    TreePatch::Set { path: b"x/b.txt".to_vec(), kind: EntryKind::File, oid: fb, size: 2 },
                    TreePatch::Set { path: b"x/c.txt".to_vec(), kind: EntryKind::File, oid: fc, size: 2 },
                    TreePatch::Set { path: b"y/wham.txt".to_vec(), kind: EntryKind::File, oid: f_ours, size: 9 },
                ],
            )
            .unwrap();
        let theirs_2to1 = store
            .patch_tree(
                base_2to1,
                &[
                    TreePatch::Delete { path: b"y/d.txt".to_vec() },
                    TreePatch::Delete { path: b"y/e.txt".to_vec() },
                    TreePatch::Set { path: b"x/d.txt".to_vec(), kind: EntryKind::File, oid: fd, size: 2 },
                    TreePatch::Set { path: b"x/e.txt".to_vec(), kind: EntryKind::File, oid: fe, size: 2 },
                    TreePatch::Set { path: b"z/wham.txt".to_vec(), kind: EntryKind::File, oid: f_theirs, size: 11 },
                ],
            )
            .unwrap();
        let r_2to1 = merge_trees(&store, Some(base_2to1), Some(ours_2to1), Some(theirs_2to1)).unwrap();
        assert_eq!(r_2to1.conflicts.len(), 1, "{:?}", r_2to1.conflicts);
        assert_eq!(r_2to1.conflicts[0].path, "x/wham.txt");
        assert!(r_2to1.conflicts[0].reason.contains("directory rename/rename conflict"));
        assert_eq!(r_2to1.conflicts[0].ours, Some(f_ours));
        assert_eq!(r_2to1.conflicts[0].theirs, Some(f_theirs));
        assert!(store.lookup_path(&r_2to1.tree_oid, b"y/wham.txt").unwrap().is_none());
        assert!(store.lookup_path(&r_2to1.tree_oid, b"z/wham.txt").unwrap().is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn criss_cross_virtual_merge_base_skips_directory_rename() {
        let tmp = std::env::temp_dir().join(format!("giv-cc-dirren-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();
        let fb = store.write_blob(b"b\n").unwrap();
        let fc = store.write_blob(b"c\n").unwrap();
        let fn1 = store.write_blob(b"new1\n").unwrap();

        let mk_commit = |tree: Oid, parents: Vec<Oid>, ts: i64, msg: &str| {
            store
                .write_commit(&crate::store::CommitObj {
                    tree,
                    parents,
                    author: format!("T <t@e> {ts} +0000"),
                    committer: format!("T <t@e> {ts} +0000"),
                    message: format!("{msg}\n"),
                    extra_headers: vec![],
                })
                .unwrap()
        };

        let t_base = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b"z/b.txt".to_vec(), kind: EntryKind::File, oid: fb, size: 2 },
                    TreePatch::Set { path: b"z/c.txt".to_vec(), kind: EntryKind::File, oid: fc, size: 2 },
                ],
            )
            .unwrap();
        let t_a1 = store
            .patch_tree(
                t_base,
                &[
                    TreePatch::Delete { path: b"z/b.txt".to_vec() },
                    TreePatch::Delete { path: b"z/c.txt".to_vec() },
                    TreePatch::Set { path: b"y/b.txt".to_vec(), kind: EntryKind::File, oid: fb, size: 2 },
                    TreePatch::Set { path: b"y/c.txt".to_vec(), kind: EntryKind::File, oid: fc, size: 2 },
                ],
            )
            .unwrap();
        let t_b1 = store
            .patch_tree(
                t_base,
                &[TreePatch::Set { path: b"z/new.txt".to_vec(), kind: EntryKind::File, oid: fn1, size: 5 }],
            )
            .unwrap();

        let c_base = mk_commit(t_base, vec![], 100, "base");
        let c_a1 = mk_commit(t_a1, vec![c_base], 200, "a1");
        let c_b1 = mk_commit(t_b1, vec![c_base], 201, "b1");
        let c_m1 = mk_commit(t_a1, vec![c_a1, c_b1], 300, "m1");
        let c_m2 = mk_commit(t_b1, vec![c_b1, c_a1], 301, "m2");

        let vbase = resolve_merge_base_tree(&store, &c_m1, &c_m2).unwrap().unwrap();
        // Virtual merge base construction must not run directory-rename redirection.
        assert_eq!(store.lookup_path(&vbase, b"z/new.txt").unwrap().unwrap().oid, fn1);
        assert!(store.lookup_path(&vbase, b"y/new.txt").unwrap().is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn gitattributes_policy_parsing_glob_scoping_and_ours_only() {
        let tmp = std::env::temp_dir().join(format!("giv-merge-policy-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        // Glob matching: *, ?, **, anchored vs basename.
        assert!(attr_glob_match("*.idx", "manifest.idx"));
        assert!(!attr_glob_match("*.idx", "a/manifest.idx"));
        assert!(attr_glob_match("**/*.idx", "manifest.idx"));
        assert!(attr_glob_match("**/*.idx", "a/b/manifest.idx"));
        assert!(attr_glob_match("docs/**/*.json", "docs/index.json"));
        assert!(attr_glob_match("docs/**/*.json", "docs/a/b/index.json"));
        assert!(!attr_glob_match("docs/**/*.json", "src/index.json"));
        assert!(attr_glob_match("v?.lock", "v1.lock"));
        assert!(!attr_glob_match("v?.lock", "v10.lock"));

        // Timestamp parsing helper.
        assert_eq!(parse_git_timestamp("Agent <a@b> 1700000123 +0800"), Some(1700000123));
        assert_eq!(parse_git_timestamp("Agent <a@b> 1700000456 -0500"), Some(1700000456));
        assert_eq!(parse_git_timestamp("Agent <a@b> 1700000789"), Some(1700000789));
        assert_eq!(parse_git_timestamp("invalid"), None);

        // Nested `.gitattributes` overrides root and `-merge` resets to default conflict.
        let root_attr = store
            .write_blob(
                b"# comment\n*.idx text merge=lww\n/root-only.txt merge=ours\nsub/override.idx merge=theirs\nsub/reset.idx -merge\n",
            )
            .unwrap();
        let sub_attr = store
            .write_blob(b"*.idx merge=union\nstrict.idx !merge\n")
            .unwrap();
        let b_file = store.write_blob(b"line1\n").unwrap();
        let o_file = store.write_blob(b"ours\n").unwrap();
        let t_file = store.write_blob(b"theirs\n").unwrap();

        let base = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b".gitattributes".to_vec(), kind: EntryKind::File, oid: root_attr, size: 1 },
                    TreePatch::Set { path: b"sub/.gitattributes".to_vec(), kind: EntryKind::File, oid: sub_attr, size: 1 },
                    TreePatch::Set { path: b"top.idx".to_vec(), kind: EntryKind::File, oid: b_file, size: 6 },
                    TreePatch::Set { path: b"sub/a.idx".to_vec(), kind: EntryKind::File, oid: b_file, size: 6 },
                    TreePatch::Set { path: b"sub/strict.idx".to_vec(), kind: EntryKind::File, oid: b_file, size: 6 },
                    TreePatch::Set { path: b"root-only.txt".to_vec(), kind: EntryKind::File, oid: b_file, size: 6 },
                    TreePatch::Set { path: b"sub/root-only.txt".to_vec(), kind: EntryKind::File, oid: b_file, size: 6 },
                ],
            )
            .unwrap();
        let ours = store
            .patch_tree(
                base,
                &[
                    TreePatch::Set { path: b"top.idx".to_vec(), kind: EntryKind::File, oid: o_file, size: 5 },
                    TreePatch::Set { path: b"sub/a.idx".to_vec(), kind: EntryKind::File, oid: o_file, size: 5 },
                    TreePatch::Set { path: b"sub/strict.idx".to_vec(), kind: EntryKind::File, oid: o_file, size: 5 },
                    TreePatch::Set { path: b"root-only.txt".to_vec(), kind: EntryKind::File, oid: o_file, size: 5 },
                    TreePatch::Set { path: b"sub/root-only.txt".to_vec(), kind: EntryKind::File, oid: o_file, size: 5 },
                ],
            )
            .unwrap();
        let theirs = store
            .patch_tree(
                base,
                &[
                    TreePatch::Set { path: b"top.idx".to_vec(), kind: EntryKind::File, oid: t_file, size: 7 },
                    TreePatch::Set { path: b"sub/a.idx".to_vec(), kind: EntryKind::File, oid: t_file, size: 7 },
                    TreePatch::Set { path: b"sub/strict.idx".to_vec(), kind: EntryKind::File, oid: t_file, size: 7 },
                    TreePatch::Set { path: b"root-only.txt".to_vec(), kind: EntryKind::File, oid: t_file, size: 7 },
                    TreePatch::Set { path: b"sub/root-only.txt".to_vec(), kind: EntryKind::File, oid: t_file, size: 7 },
                ],
            )
            .unwrap();

        let res = merge_trees_with_options(
            &store,
            Some(base),
            Some(ours),
            Some(theirs),
            MergeOptions::for_commit_replay(Some(100), Some(200)),
        )
        .unwrap();
        // `sub/strict.idx` was reset with `!merge`, and `sub/root-only.txt` didn't match anchored `/root-only.txt`.
        let mut cpaths: Vec<&str> = res.conflicts.iter().map(|c| c.path.as_str()).collect();
        cpaths.sort_unstable();
        assert_eq!(cpaths, vec!["sub/root-only.txt", "sub/strict.idx"]);
        // `top.idx` resolved via merge=lww (theirs=200 > ours=100).
        let top_oid = store.lookup_path(&res.tree_oid, b"top.idx").unwrap().unwrap().oid;
        assert_eq!(store.blob(&top_oid).unwrap().as_ref(), b"theirs\n");
        // `sub/a.idx` resolved via nested `sub/.gitattributes` merge=union.
        let sub_a_oid = store.lookup_path(&res.tree_oid, b"sub/a.idx").unwrap().unwrap().oid;
        assert_eq!(store.blob(&sub_a_oid).unwrap().as_ref(), b"ours\ntheirs\n");
        // `/root-only.txt` resolved via merge=ours.
        let root_only_oid = store.lookup_path(&res.tree_oid, b"root-only.txt").unwrap().unwrap().oid;
        assert_eq!(store.blob(&root_only_oid).unwrap().as_ref(), b"ours\n");

        // Security boundary: `.gitattributes` added only on `theirs` must NOT bypass conflicts.
        let evil_attr = store.write_blob(b"* merge=theirs\n").unwrap();
        let sec_base = store
            .patch_tree(empty, &[TreePatch::Set { path: b"code.rs".to_vec(), kind: EntryKind::File, oid: b_file, size: 6 }])
            .unwrap();
        let sec_ours = store
            .patch_tree(sec_base, &[TreePatch::Set { path: b"code.rs".to_vec(), kind: EntryKind::File, oid: o_file, size: 5 }])
            .unwrap();
        let sec_theirs = store
            .patch_tree(
                sec_base,
                &[
                    TreePatch::Set { path: b".gitattributes".to_vec(), kind: EntryKind::File, oid: evil_attr, size: 15 },
                    TreePatch::Set { path: b"code.rs".to_vec(), kind: EntryKind::File, oid: t_file, size: 7 },
                ],
            )
            .unwrap();
        let sec_res = merge_trees_with_options(
            &store,
            Some(sec_base),
            Some(sec_ours),
            Some(sec_theirs),
            MergeOptions::for_commit_replay(Some(100), Some(200)),
        )
        .unwrap();
        assert_eq!(sec_res.conflicts.len(), 1);
        assert_eq!(sec_res.conflicts[0].path, "code.rs");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_policy_union_ours_theirs_lww_and_non_content_conflicts() {
        let tmp = std::env::temp_dir().join(format!("giv-merge-policy-ops-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        let attrs = store
            .write_blob(
                b"*.lww merge=lww\n*.union merge=union\n*.ours merge=ours\n*.theirs merge=theirs\n",
            )
            .unwrap();
        let b_txt = store.write_blob(b"base\n").unwrap();
        let o_txt = store.write_blob(b"ours\n").unwrap();
        let t_txt = store.write_blob(b"theirs\n").unwrap();
        let b_bin = store.write_blob(b"\x00base").unwrap();
        let o_bin = store.write_blob(b"\x00ours").unwrap();
        let t_bin = store.write_blob(b"\x00theirs").unwrap();
        let o_link = store.write_blob(b"target-ours").unwrap();
        let t_link = store.write_blob(b"target-theirs").unwrap();

        let base = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b".gitattributes".to_vec(), kind: EntryKind::File, oid: attrs, size: 1 },
                    TreePatch::Set { path: b"state.lww".to_vec(), kind: EntryKind::File, oid: b_txt, size: 5 },
                    TreePatch::Set { path: b"md.lww".to_vec(), kind: EntryKind::File, oid: b_txt, size: 5 },
                    TreePatch::Set { path: b"bin.union".to_vec(), kind: EntryKind::File, oid: b_bin, size: 5 },
                    TreePatch::Set { path: b"link.theirs".to_vec(), kind: EntryKind::Link, oid: b_txt, size: 5 },
                ],
            )
            .unwrap();
        let ours = store
            .patch_tree(
                base,
                &[
                    TreePatch::Set { path: b"state.lww".to_vec(), kind: EntryKind::File, oid: o_txt, size: 5 },
                    TreePatch::Set { path: b"md.lww".to_vec(), kind: EntryKind::File, oid: o_txt, size: 5 },
                    TreePatch::Set { path: b"addadd.union".to_vec(), kind: EntryKind::File, oid: o_txt, size: 5 },
                    TreePatch::Set { path: b"addadd.lww".to_vec(), kind: EntryKind::File, oid: o_txt, size: 5 },
                    TreePatch::Set { path: b"bin.union".to_vec(), kind: EntryKind::File, oid: o_bin, size: 5 },
                    TreePatch::Set { path: b"link.theirs".to_vec(), kind: EntryKind::Link, oid: o_link, size: 11 },
                    TreePatch::Set { path: b"fd.lww".to_vec(), kind: EntryKind::File, oid: o_txt, size: 5 },
                ],
            )
            .unwrap();
        let theirs = store
            .patch_tree(
                base,
                &[
                    TreePatch::Set { path: b"state.lww".to_vec(), kind: EntryKind::File, oid: t_txt, size: 7 },
                    TreePatch::Delete { path: b"md.lww".to_vec() },
                    TreePatch::Set { path: b"addadd.union".to_vec(), kind: EntryKind::File, oid: t_txt, size: 7 },
                    TreePatch::Set { path: b"addadd.lww".to_vec(), kind: EntryKind::File, oid: t_txt, size: 7 },
                    TreePatch::Set { path: b"bin.union".to_vec(), kind: EntryKind::File, oid: t_bin, size: 7 },
                    TreePatch::Set { path: b"link.theirs".to_vec(), kind: EntryKind::Link, oid: t_link, size: 13 },
                    TreePatch::Set { path: b"fd.lww/nested".to_vec(), kind: EntryKind::File, oid: t_txt, size: 7 },
                ],
            )
            .unwrap();

        // Case 1: theirs newer (200 > 100) -> lww picks theirs (including deletion of `md.lww`).
        let r1 = merge_trees_with_options(
            &store,
            Some(base),
            Some(ours),
            Some(theirs),
            MergeOptions::for_branch_merge(Some(100), Some(200)),
        )
        .unwrap();
        let mut c1: Vec<&str> = r1.conflicts.iter().map(|c| c.path.as_str()).collect();
        c1.sort_unstable();
        // Binary `merge=union` and file/dir `fd.lww` must still conflict.
        assert_eq!(c1, vec!["bin.union", "fd.lww"]);
        assert_eq!(
            store.blob(&store.lookup_path(&r1.tree_oid, b"state.lww").unwrap().unwrap().oid).unwrap().as_ref(),
            b"theirs\n"
        );
        assert!(store.lookup_path(&r1.tree_oid, b"md.lww").unwrap().is_none());
        assert_eq!(
            store.blob(&store.lookup_path(&r1.tree_oid, b"addadd.union").unwrap().unwrap().oid).unwrap().as_ref(),
            b"ours\ntheirs\n"
        );
        assert_eq!(
            store.blob(&store.lookup_path(&r1.tree_oid, b"addadd.lww").unwrap().unwrap().oid).unwrap().as_ref(),
            b"theirs\n"
        );
        assert_eq!(
            store.blob(&store.lookup_path(&r1.tree_oid, b"link.theirs").unwrap().unwrap().oid).unwrap().as_ref(),
            b"target-theirs"
        );
        assert!(r1.notices.iter().any(|n| n.contains("state.lww") && n.contains("merge=lww (theirs)")));

        // Case 2: ours newer (300 > 200) -> lww picks ours (keeps `md.lww`).
        let r2 = merge_trees_with_options(
            &store,
            Some(base),
            Some(ours),
            Some(theirs),
            MergeOptions::for_commit_replay(Some(300), Some(200)),
        )
        .unwrap();
        assert_eq!(
            store.blob(&store.lookup_path(&r2.tree_oid, b"state.lww").unwrap().unwrap().oid).unwrap().as_ref(),
            b"ours\n"
        );
        assert!(store.lookup_path(&r2.tree_oid, b"md.lww").unwrap().is_some());

        // Case 3: equal timestamps -> tie-breaker differs between commit replay (theirs) and branch merge (ours).
        let r_tie_replay = merge_trees_with_options(
            &store,
            Some(base),
            Some(ours),
            Some(theirs),
            MergeOptions::for_commit_replay(Some(500), Some(500)),
        )
        .unwrap();
        assert_eq!(
            store.blob(&store.lookup_path(&r_tie_replay.tree_oid, b"state.lww").unwrap().unwrap().oid).unwrap().as_ref(),
            b"theirs\n"
        );
        let r_tie_merge = merge_trees_with_options(
            &store,
            Some(base),
            Some(ours),
            Some(theirs),
            MergeOptions::for_branch_merge(Some(500), Some(500)),
        )
        .unwrap();
        assert_eq!(
            store.blob(&store.lookup_path(&r_tie_merge.tree_oid, b"state.lww").unwrap().unwrap().oid).unwrap().as_ref(),
            b"ours\n"
        );

        // Case 4: `without_policies()` disables `.gitattributes` resolution (virtual merge-base safety).
        let r_no_pol = merge_trees_with_options(
            &store,
            Some(base),
            Some(ours),
            Some(theirs),
            MergeOptions::without_policies(),
        )
        .unwrap();
        assert!(r_no_pol.conflicts.iter().any(|c| c.path == "state.lww"));
        assert!(r_no_pol.notices.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_policy_applies_on_rename_modify_conflict() {
        let tmp = std::env::temp_dir().join(format!("giv-merge-policy-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        let sub_attr = store.write_blob(b"*.idx merge=lww\n").unwrap();
        let b_txt = store.write_blob(b"line1\nline2\nline3\nline4\nline5\n").unwrap();
        let o_txt = store.write_blob(b"line1-ours\nline2\nline3\nline4\nline5\n").unwrap();
        let t_txt = store.write_blob(b"line1-theirs\nline2\nline3\nline4\nline5\n").unwrap();

        let base = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b"dest/.gitattributes".to_vec(), kind: EntryKind::File, oid: sub_attr, size: 16 },
                    TreePatch::Set { path: b"old.idx".to_vec(), kind: EntryKind::File, oid: b_txt, size: 30 },
                ],
            )
            .unwrap();
        // Ours renames `old.idx` -> `dest/new.idx` and edits line1; theirs edits `old.idx` line1.
        let ours = store
            .patch_tree(
                base,
                &[
                    TreePatch::Delete { path: b"old.idx".to_vec() },
                    TreePatch::Set { path: b"dest/new.idx".to_vec(), kind: EntryKind::File, oid: o_txt, size: 35 },
                ],
            )
            .unwrap();
        let theirs = store
            .patch_tree(
                base,
                &[TreePatch::Set { path: b"old.idx".to_vec(), kind: EntryKind::File, oid: t_txt, size: 37 }],
            )
            .unwrap();

        let res = merge_trees_with_options(
            &store,
            Some(base),
            Some(ours),
            Some(theirs),
            MergeOptions::for_commit_replay(Some(100), Some(200)),
        )
        .unwrap();
        assert!(res.conflicts.is_empty(), "{:?}", res.conflicts);
        assert!(store.lookup_path(&res.tree_oid, b"old.idx").unwrap().is_none());
        let dst_oid = store.lookup_path(&res.tree_oid, b"dest/new.idx").unwrap().unwrap().oid;
        assert_eq!(store.blob(&dst_oid).unwrap().as_ref(), b"line1-theirs\nline2\nline3\nline4\nline5\n");
        assert!(res.notices.iter().any(|n| n.contains("dest/new.idx") && n.contains("merge=lww (theirs)")));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
