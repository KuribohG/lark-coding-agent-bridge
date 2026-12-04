//! Pure in-process 3-way tree & line-level blob merge, unified diff, and commit DAG queries.
//!
//! Zero working trees, zero `git` subprocess spawns, O(changed subtrees) cost even on 125k-file repos.

use crate::oid::Oid;
use crate::store::{git_tree_cmp, EntryKind, ObjectStore, Tree, TreeEntry};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;

#[derive(Clone, Debug, Serialize)]
pub struct MergeConflict {
    pub path: String,
    pub reason: String,
    pub base: Option<Oid>,
    pub ours: Option<Oid>,
    pub theirs: Option<Oid>,
}

#[derive(Clone, Debug)]
pub struct TreeMergeResult {
    pub tree_oid: Oid,
    pub conflicts: Vec<MergeConflict>,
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

/// Computes diff entries between two trees (`old_root` -> `new_root`), skipping identical subtrees in O(1).
pub fn diff_trees(
    store: &ObjectStore,
    old_root: Option<&Oid>,
    new_root: Option<&Oid>,
) -> io::Result<Vec<TreeDiffEntry>> {
    let mut out = Vec::new();
    diff_trees_rec(store, old_root, new_root, b"", &mut out)?;
    Ok(out)
}

fn diff_trees_rec(
    store: &ObjectStore,
    old_oid: Option<&Oid>,
    new_oid: Option<&Oid>,
    prefix: &[u8],
    out: &mut Vec<TreeDiffEntry>,
) -> io::Result<()> {
    if old_oid == new_oid {
        return Ok(());
    }
    let old_entries: Vec<TreeEntry> = match old_oid {
        Some(o) => store.tree(o)?.entries.clone(),
        None => Vec::new(),
    };
    let new_entries: Vec<TreeEntry> = match new_oid {
        Some(n) => store.tree(n)?.entries.clone(),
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
                        diff_trees_rec(store, Some(&a.oid), Some(&b.oid), &p, out)?;
                    } else if a.kind == EntryKind::Dir {
                        diff_trees_rec(store, Some(&a.oid), None, &p, out)?;
                        out.push(TreeDiffEntry {
                            path: String::from_utf8_lossy(&p).into_owned(),
                            status: "A".into(),
                            old_oid: None,
                            new_oid: Some(b.oid),
                            old_mode: None,
                            new_mode: Some(b.kind.git_mode()),
                        });
                    } else if b.kind == EntryKind::Dir {
                        out.push(TreeDiffEntry {
                            path: String::from_utf8_lossy(&p).into_owned(),
                            status: "D".into(),
                            old_oid: Some(a.oid),
                            new_oid: None,
                            old_mode: Some(a.kind.git_mode()),
                            new_mode: None,
                        });
                        diff_trees_rec(store, None, Some(&b.oid), &p, out)?;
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
                let a = &old_entries[i];
                let p = join_path(prefix, &a.name);
                if a.kind == EntryKind::Dir {
                    diff_trees_rec(store, Some(&a.oid), None, &p, out)?;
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
                let b = &new_entries[j];
                let p = join_path(prefix, &b.name);
                if b.kind == EntryKind::Dir {
                    diff_trees_rec(store, None, Some(&b.oid), &p, out)?;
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

/// Pure in-process 3-way tree merge: skips unchanged subtrees in O(1) by comparing tree OIDs.
pub fn merge_trees(
    store: &ObjectStore,
    base: Option<Oid>,
    ours: Option<Oid>,
    theirs: Option<Oid>,
) -> io::Result<TreeMergeResult> {
    let mut conflicts = Vec::new();
    let merged = merge_trees_rec(store, base, ours, theirs, b"", &mut conflicts)?;
    let tree_oid = match merged {
        Some(oid) => oid,
        None => store.empty_tree_oid()?,
    };
    Ok(TreeMergeResult { tree_oid, conflicts })
}

fn merge_trees_rec(
    store: &ObjectStore,
    base: Option<Oid>,
    ours: Option<Oid>,
    theirs: Option<Oid>,
    prefix: &[u8],
    conflicts: &mut Vec<MergeConflict>,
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
                conflicts,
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

        // Regular-file vs regular-file 3-way content merge. Symlinks must never be line-merged
        // (nor merged with regular files); report a conflict instead.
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
                        path: rel,
                        reason: "mode conflict".into(),
                        base: Some(be.oid),
                        ours: Some(oe.oid),
                        theirs: Some(te.oid),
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
                        conflicts.push(MergeConflict {
                            path: rel,
                            reason: "content conflict".into(),
                            base: Some(be.oid),
                            ours: Some(oe.oid),
                            theirs: Some(te.oid),
                        });
                        result_entries.push(oe.clone());
                    }
                }
            }
            (Some(be), Some(oe), Some(te))
                if be.kind == EntryKind::Link || oe.kind == EntryKind::Link || te.kind == EntryKind::Link =>
            {
                conflicts.push(MergeConflict {
                    path: rel,
                    reason: "symlink conflict".into(),
                    base: Some(be.oid),
                    ours: Some(oe.oid),
                    theirs: Some(te.oid),
                });
                result_entries.push(oe.clone());
            }
            (None, Some(oe), Some(te)) if !oe.kind.is_dir() && !te.kind.is_dir() => {
                conflicts.push(MergeConflict {
                    path: rel,
                    reason: "add/add conflict".into(),
                    base: None,
                    ours: Some(oe.oid),
                    theirs: Some(te.oid),
                });
                result_entries.push(oe.clone());
            }
            _ => {
                conflicts.push(MergeConflict {
                    path: rel,
                    reason: "modify/delete or file/directory conflict".into(),
                    base: b_e.map(|e| e.oid),
                    ours: o_e.map(|e| e.oid),
                    theirs: t_e.map(|e| e.oid),
                });
                if let Some(oe) = o_e {
                    result_entries.push(oe.clone());
                }
            }
        }
    }

    if result_entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(store.write_tree(Tree::from_entries(result_entries))?))
}

enum BlobMerge {
    Clean(Vec<u8>),
    Conflict,
}

fn is_binary(data: &[u8]) -> bool {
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
pub fn unified_diff(path: &str, old_bytes: Option<&[u8]>, new_bytes: Option<&[u8]>, context: usize) -> String {
    let old_b = old_bytes.unwrap_or(b"");
    let new_b = new_bytes.unwrap_or(b"");
    let mut out = String::new();
    out.push_str(&format!("diff --git a/{path} b/{path}\n"));
    if old_bytes.is_none() {
        out.push_str("new file mode 100644\n");
    } else if new_bytes.is_none() {
        out.push_str("deleted file mode 100644\n");
    }
    if is_binary(old_b) || is_binary(new_b) {
        out.push_str(&format!("Binary files a/{path} and b/{path} differ\n"));
        return out;
    }
    let a = split_lines(old_b);
    let b = split_lines(new_b);
    let hunks = diff_hunks(&a, &b);
    if hunks.is_empty() {
        // Still emit header for newly created or deleted empty files.
        return if old_bytes.is_none() || new_bytes.is_none() {
            out
        } else {
            String::new()
        };
    }
    let old_label = if old_bytes.is_none() {
        "/dev/null".to_string()
    } else {
        format!("a/{path}")
    };
    let new_label = if new_bytes.is_none() {
        "/dev/null".to_string()
    } else {
        format!("b/{path}")
    };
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
        out.push_str(&format!(
            "@@ -{a_disp_start},{a_count} +{b_disp_start},{b_count} @@\n{body}"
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

fn commit_timestamp(c: &crate::store::CommitObj) -> i64 {
    let mut parts = c.committer.split_whitespace().rev();
    let _tz = parts.next();
    parts
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
}

/// Checks if `ancestor` is an ancestor of `descendant` in the commit DAG.
pub fn is_ancestor(store: &ObjectStore, ancestor: &Oid, descendant: &Oid) -> io::Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let _ = store.read_commit(ancestor)?;
    let mut seen = HashSet::new();
    let mut heap = std::collections::BinaryHeap::new();
    let desc_ts = commit_timestamp(&store.read_commit(descendant)?);
    heap.push((desc_ts, *descendant));
    seen.insert(*descendant);
    while let Some((_, cur)) = heap.pop() {
        let c = store.read_commit(&cur)?;
        for p in c.parents {
            if &p == ancestor {
                return Ok(true);
            }
            if seen.insert(p) {
                let pts = commit_timestamp(&store.read_commit(&p)?);
                heap.push((pts, p));
            }
        }
    }
    Ok(false)
}

/// Computes a true lowest common ancestor (merge-base) of `a` and `b` using Git's commit-timestamp
/// paint-down algorithm (O(diverged commits) instead of walking entire repository history).
pub fn merge_base(store: &ObjectStore, a: &Oid, b: &Oid) -> io::Result<Option<Oid>> {
    const P1: u8 = 1;
    const P2: u8 = 2;
    const STALE: u8 = 4;
    const RESULT: u8 = 8;

    if a == b {
        return Ok(Some(*a));
    }
    let mut flags: HashMap<Oid, u8> = HashMap::new();
    let mut timestamps: HashMap<Oid, i64> = HashMap::new();
    let mut heap: std::collections::BinaryHeap<(i64, Oid)> = std::collections::BinaryHeap::new();
    let mut active: HashSet<Oid> = HashSet::new();
    let mut candidates: Vec<(i64, Oid)> = Vec::new();

    let ts_a = commit_timestamp(&store.read_commit(a)?);
    let ts_b = commit_timestamp(&store.read_commit(b)?);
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
                    let t = commit_timestamp(&store.read_commit(&p)?);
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
    Ok(minimal.into_iter().max().map(|(_, oid)| oid))
}

/// Walks commits reachable from `tip`, stopping before any commit reachable from `stop` (if any),
/// in committer-timestamp descending order without walking the entire `stop` history upfront.
pub fn rev_walk(
    store: &ObjectStore,
    tip: &Oid,
    stop: Option<&Oid>,
    limit: usize,
) -> io::Result<Vec<Oid>> {
    const INTERESTING: u8 = 1;
    const UNINTERESTING: u8 = 2;

    if limit == 0 || stop == Some(tip) {
        return Ok(Vec::new());
    }

    let mut flags: HashMap<Oid, u8> = HashMap::new();
    let mut timestamps: HashMap<Oid, i64> = HashMap::new();
    let mut heap: std::collections::BinaryHeap<(i64, Oid)> = std::collections::BinaryHeap::new();
    let mut emitted: HashSet<Oid> = HashSet::new();
    let mut out: Vec<Oid> = Vec::new();

    let tip_ts = commit_timestamp(&store.read_commit(tip)?);
    flags.insert(*tip, INTERESTING);
    timestamps.insert(*tip, tip_ts);
    heap.push((tip_ts, *tip));
    let mut interesting_queued = 1usize;

    if let Some(s) = stop {
        let stop_ts = commit_timestamp(&store.read_commit(s)?);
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
        if !is_unint {
            interesting_queued = interesting_queued.saturating_sub(1);
            if emitted.insert(cur) {
                out.push(cur);
            }
        }
        let c = store.read_commit(&cur)?;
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
                    let t = commit_timestamp(&store.read_commit(&p)?);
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

/// Computes line-level `git blame` attribution directly from `ObjectStore` (pure read-only, zero FUSE cost).
pub fn blame_file(
    store: &ObjectStore,
    tip_commit: &Oid,
    path: &[u8],
    start_line: Option<usize>,
    end_line: Option<usize>,
    max_commits: usize,
) -> io::Result<Vec<BlameLine>> {
    let tip_c = store.read_commit(tip_commit)?;
    let entry = store
        .lookup_path(&tip_c.tree, path)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no such path `{}` in {}", String::from_utf8_lossy(path), tip_commit.short(12))))?;
    let tip_blob = store.blob(&entry.oid)?;
    let tip_lines = split_lines(&tip_blob);
    let total = tip_lines.len();
    if total == 0 {
        return Ok(Vec::new());
    }
    let lo = start_line.unwrap_or(1).max(1).min(total);
    let hi = end_line.unwrap_or(total).max(lo).min(total);

    let mut result: Vec<Option<BlameLine>> = vec![None; total];
    // Active unattributed lines: `(final_0based_idx, current_0based_idx_in_cur_blob)`.
    let mut active: Vec<(usize, usize)> = ((lo - 1)..hi).map(|i| (i, i)).collect();

    let mut cur_oid = *tip_commit;
    let mut cur_commit = tip_c;
    let mut cur_blob_oid = entry.oid;
    let mut cur_blob_bytes = tip_blob.clone();

    for _ in 0..max_commits {
        if active.is_empty() {
            break;
        }
        let (author_name, ts) = author_name_and_ts(&cur_commit.author);
        let Some(&parent_oid) = cur_commit.parents.first() else {
            // Root commit: attribute all remaining lines here.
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
        let parent_entry = store.lookup_path(&parent_commit.tree, path)?;
        match parent_entry {
            None => {
                // File was introduced in `cur_oid`.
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
                // Unchanged in this commit; keep walking without diffing.
                cur_oid = parent_oid;
                cur_commit = parent_commit;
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
                cur_blob_oid = pe.oid;
                cur_blob_bytes = parent_blob;
            }
        }
    }

    // If history cap was reached, attribute any leftovers to `cur_oid`.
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
}
