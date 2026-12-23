//! CitC-style thin workspace state: base commit/tree + local upper overlay + whiteout log.
//!
//! No `.git` directory, no Git index, no `index.lock`. Every workspace exposes a virtual
//! hidden `.giv-ws` marker (served on direct lookup, omitted from readdir) so `giv` and the
//! `git` shim automatically discover the daemon socket and workspace name.

#![cfg_attr(not(unix), allow(dead_code))]

#[cfg(unix)]
mod exchange;
#[cfg(unix)]
mod inventory;

use crate::admission;
use crate::ignore::IgnoreRules;
use crate::lfs::{self, LfsStore};
#[cfg(unix)]
use crate::longpath;
use crate::meta::{now_unix, MetaStore, Snapshot, SnapshotDelta};
use crate::oid::Oid;
use crate::store::{sync_dir, EntryKind, ObjectStore, Tree, TreeEntry, TreePatch};
use crate::submodule::SubmoduleRegistry;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Fixed timestamp for unchanged committed files (2020-01-01 00:00:00 UTC).
pub const FILE_TIME: u64 = 1_577_836_800;
pub const FILE_NANOS: u64 = FILE_TIME * 1_000_000_000;

/// Node number layout: workspace slot in high 20 bits, path hash key in low 44 bits.
pub const HASH_BITS: u32 = 44;
const HASH_MASK: u64 = (1 << HASH_BITS) - 1;

/// Hidden temporary prefix inside `upper/` (same-dir atomic renames avoid cross-dir kernel locks).
pub const HIDDEN: &[u8] = b".giv-tmp-";
/// Virtual read-only workspace discovery marker (lookup-only, omitted from readdir).
pub const MARKER_NAME: &[u8] = b".giv-ws";
/// Virtual read-only CitC-style workspace metadata & snapshot browser (lookup-only, omitted from root readdir).
pub const VIRTUAL_DIR: &[u8] = b".giv";
pub const AUTO_SNAP_CAP: usize = 64;

pub fn is_virtual_path(path: &[u8]) -> bool {
    path == VIRTUAL_DIR || path.starts_with(b".giv/")
}

pub fn natural(path: &[u8]) -> u64 {
    if path.is_empty() {
        return 0;
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in path {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    ((hash ^ (hash >> HASH_BITS)) & HASH_MASK).max(1)
}

pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(dir.len() + 1 + name.len());
    if !dir.is_empty() {
        path.extend_from_slice(dir);
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

pub fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (&[], path),
    }
}

pub fn within(path: &[u8], dir: &[u8]) -> bool {
    path.len() >= dir.len()
        && path.starts_with(dir)
        && (path.len() == dir.len() || dir.is_empty() || path[dir.len()] == b'/')
}

pub fn make_dir(path: &Path, all: bool) -> io::Result<()> {
    let r = if all {
        fs::create_dir_all(path)
    } else {
        fs::create_dir(path)
    };
    match r {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

pub fn write_whole(path: &Path, data: &[u8]) -> io::Result<()> {
    replace_file(path, data, None)?;
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

// The caller orders the parent directory sync with its other writes.
pub(crate) fn replace_file(path: &Path, data: &[u8], mode: Option<u32>) -> io::Result<()> {
    let (tmp, mut f) = loop {
        let tmp = path.with_file_name(format!(
            ".giv-tmp-w-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new().create_new(true).write(true).open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let install = || -> io::Result<()> {
        f.write_all(data)?;
        if let Some(mode) = mode {
            crate::sys::set_permissions_mode(&tmp, mode)?;
            // An executable bit is part of the installed version.
            f.sync_all()?;
        } else {
            f.sync_data()?;
        }
        drop(f);
        crate::sys::atomic_replace(&tmp, path)
    };
    if let Err(e) = install() {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    Ok(())
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Lightweight borrow bundle providing zero-overhead access to the main `ObjectStore`,
/// read-only `SubmoduleRegistry`, and `LfsStore`.
#[derive(Clone, Copy)]
pub struct ReadCtx<'a> {
    pub store: &'a ObjectStore,
    pub submodules: &'a SubmoduleRegistry,
    pub lfs: &'a LfsStore,
}

impl<'a> ReadCtx<'a> {
    pub fn tree(&self, store_id: u16, oid: &Oid) -> io::Result<Arc<Tree>> {
        if store_id == 0 {
            self.store.tree(oid)
        } else {
            let sub = self
                .submodules
                .store(store_id)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("submodule store #{store_id} missing"),
                    )
                })?;
            sub.tree(oid)
        }
    }

    pub fn tree_shallow(&self, store_id: u16, oid: &Oid) -> io::Result<Arc<Tree>> {
        if store_id == 0 {
            self.store.tree_shallow(oid)
        } else {
            let sub = self
                .submodules
                .store(store_id)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("submodule store #{store_id} missing"),
                    )
                })?;
            sub.tree_shallow(oid)
        }
    }

    pub fn object_size(&self, store_id: u16, oid: &Oid) -> io::Result<u64> {
        if store_id == 0 {
            self.store.object_size(oid)
        } else {
            let sub = self
                .submodules
                .store(store_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("submodule store #{store_id} missing")))?;
            sub.object_size(oid)
        }
    }

    pub fn blob(&self, store_id: u16, oid: &Oid) -> io::Result<Arc<Vec<u8>>> {
        if store_id == 0 {
            self.store.blob(oid)
        } else {
            let sub = self
                .submodules
                .store(store_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("submodule store #{store_id} missing")))?;
            sub.blob(oid)
        }
    }

    pub fn enrich_entry(
        &self,
        root_tree: &Oid,
        store_id: u16,
        rel_path: &[u8],
        kind: EntryKind,
        oid: Oid,
        size: u64,
    ) -> Low {
        if store_id == 0 && matches!(kind, EntryKind::File | EntryKind::Exec) {
            if let Some(ptr) = self.lfs.resolve_pointer(self.store, root_tree, rel_path, &oid, size) {
                return Low {
                    kind,
                    oid,
                    size: ptr.size,
                    store_id: 0,
                    lfs: true,
                };
            }
        }
        Low {
            kind,
            oid,
            size,
            store_id,
            lfs: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Low {
    pub kind: EntryKind,
    pub oid: Oid,
    pub size: u64,
    /// `0` = main `ObjectStore`; `1..` = read-only submodule store index in `SubmoduleRegistry`.
    pub store_id: u16,
    /// True iff this blob is a Git LFS pointer backed by a local file in `LfsStore` (`size` = real file size).
    pub lfs: bool,
}

impl Low {
    pub fn main(kind: EntryKind, oid: Oid, size: u64) -> Self {
        Low {
            kind,
            oid,
            size,
            store_id: 0,
            lfs: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Found {
    GivMarker,
    GivVirtual { dir: bool },
    Lower(Low),
    Upper { dir: bool, under: Option<Low> },
}

impl Found {
    pub fn is_dir(&self) -> bool {
        match self {
            Found::GivMarker => false,
            Found::GivVirtual { dir } => *dir,
            Found::Lower(low) => low.kind.is_dir(),
            Found::Upper { dir, .. } => *dir,
        }
    }
}

pub enum Listing {
    Tree(u16, Arc<Tree>, HashSet<Box<[u8]>>),
    Merged(Vec<(Box<[u8]>, Found)>),
}

impl Listing {
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        match self {
            Listing::Tree(_, t, _) => t.entries.len(),
            Listing::Merged(v) => v.len(),
        }
    }

    pub fn get(&self, index: usize) -> Option<(&[u8], Found)> {
        match self {
            Listing::Tree(store_id, tree, hidden) => {
                let entry = tree.entries.get(index)?;
                if hidden.contains(&entry.name) {
                    return None;
                }
                Some((
                    &entry.name,
                    Found::Lower(Low {
                        kind: entry.kind,
                        oid: entry.oid,
                        size: entry.size,
                        store_id: *store_id,
                        lfs: false,
                    }),
                ))
            }
            Listing::Merged(items) => items.get(index).map(|(n, f)| (&n[..], *f)),
        }
    }

    pub fn is_empty(&self) -> bool {
        (0..self.len()).all(|i| self.get(i).is_none())
    }
}

type Names = BTreeMap<Box<[u8]>, bool>;

/// Per-workspace CitC-style sparse client view (`sparse.json`): filters visible paths in FUSE,
/// `ls-files`, and `status` while preserving out-of-view subtrees untouched on `commit`/`sync`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SparseSpec {
    /// Allowed path prefixes (empty = include all paths unless excluded).
    #[serde(default)]
    pub include: Vec<String>,
    /// Excluded path prefixes (always hidden, takes precedence over `include`).
    #[serde(default)]
    pub exclude: Vec<String>,
}

impl SparseSpec {
    pub fn normalized(mut self) -> Self {
        let norm = |v: Vec<String>| -> Vec<String> {
            let mut out: Vec<String> = v
                .into_iter()
                .map(|s| s.trim().trim_matches('/').to_string())
                .filter(|s| !s.is_empty() && s != ".")
                .collect();
            out.sort();
            out.dedup();
            out
        };
        self.include = norm(self.include);
        self.exclude = norm(self.exclude);
        self
    }

    pub fn is_active(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }

    pub fn allows_path(&self, rel: &[u8], is_dir: bool) -> bool {
        if rel.is_empty() || !self.is_active() {
            return true;
        }
        let s = String::from_utf8_lossy(rel);
        for ex in &self.exclude {
            if s == ex.as_str()
                || (s.len() > ex.len() && s.starts_with(ex.as_str()) && s.as_bytes()[ex.len()] == b'/')
            {
                return false;
            }
        }
        if self.include.is_empty() {
            return true;
        }
        for inc in &self.include {
            if s == inc.as_str()
                || (s.len() > inc.len() && s.starts_with(inc.as_str()) && s.as_bytes()[inc.len()] == b'/')
            {
                return true;
            }
            // Directories strictly above an included prefix stay visible so traversal reaches it.
            if is_dir
                && inc.len() > s.len()
                && inc.starts_with(s.as_ref())
                && inc.as_bytes()[s.len()] == b'/'
            {
                return true;
            }
        }
        false
    }
}

pub struct View {
    pub base: Oid,
    pub root: Oid,
    // Base and overlay installations advance the persistent recovery generation.
    pub generation: u64,
    pub sparse_revision: u64,
    pub sparse: Option<SparseSpec>,
    upper: HashMap<Box<[u8]>, Names>,
    white: HashMap<Box<[u8]>, HashSet<Box<[u8]>>>,
}

impl View {
    pub fn new(base: Oid, root: Oid, generation: u64) -> View {
        let mut upper = HashMap::new();
        upper.insert(Box::default(), BTreeMap::new());
        View {
            base,
            root,
            generation,
            sparse_revision: 0,
            sparse: None,
            upper,
            white: HashMap::new(),
        }
    }

    pub fn visible_generation(&self) -> u64 {
        self.generation.saturating_add(self.sparse_revision)
    }

    fn validate_git_add(
        &self,
        ctx: &ReadCtx<'_>,
        paths: &[String],
        status_entries: &[StatusEntry],
        ignore: Option<&IgnoreRules>,
        index: &BTreeMap<String, StagedEntry>,
        update_only: bool,
    ) -> io::Result<Vec<String>> {
        let mut ignored = Vec::new();
        if !paths.is_empty() {
            // Git 2.45+ validates -u against the index. A replacement at a
            // staged deletion is visible in the worktree but no longer tracked.
            let removed = |path: &str| matches!(index.get(path), Some(StagedEntry::Delete));
            let names: BTreeSet<&str> = status_entries
                .iter()
                .filter(|e| !update_only || e.conflicted || (e.kind != StatusKind::Untracked && !removed(&e.path)))
                .map(|e| e.path.as_str())
                .collect();
            let mut scanned = false;
            let mut lower = Vec::new();
            for raw in paths {
                let spec = crate::pathspec::Paths::new(std::slice::from_ref(raw))?;
                if !spec.has_positive() || raw.is_empty() || raw == "." || names.contains(raw.as_str()) {
                    continue;
                }
                let literal = !raw.starts_with(':') && !raw.contains(['*', '?', '[', '\\']);
                if literal && !update_only {
                    let path = raw.trim_end_matches('/');
                    if let Some(found) = self.find_shallow(ctx, path.as_bytes())? {
                        if !raw.ends_with('/') || found.is_dir() {
                            if ignore.is_some_and(|ig| ig.is_ignored(path, found.is_dir()))
                                && (removed(path)
                                    || ctx
                                        .store
                                        .lookup_path_shallow(&self.root, path.as_bytes())?
                                        .is_none())
                            {
                                ignored.push(path.to_owned());
                            }
                            continue;
                        }
                    }
                }
                if spec.unmatched_names(names.iter().copied()).is_none() {
                    continue;
                }
                if literal {
                    if update_only {
                        let path = raw.trim_end_matches('/');
                        if let Some(entry) = ctx.store.lookup_path_shallow(&self.root, path.as_bytes())? {
                            if entry.kind.is_dir() {
                                // All changed descendants were checked above. A clean
                                // descendant also makes the directory a valid match.
                                let mut files = Vec::new();
                                ctx.store
                                    .list_files_shallow(&entry.oid, path.as_bytes(), &mut files)?;
                                if files.iter().any(|(p, _)| {
                                    self.sparse_allows(p, false) && std::str::from_utf8(p).is_ok_and(|s| !removed(s))
                                }) {
                                    continue;
                                }
                            } else if !raw.ends_with('/')
                                && !removed(path)
                                && self.sparse_allows(path.as_bytes(), false)
                            {
                                continue;
                            }
                        }
                    }
                } else {
                    if !scanned {
                        ctx.store.list_files_shallow(&self.root, b"", &mut lower)?;
                        scanned = true;
                    }
                    let visible = lower
                        .iter()
                        .filter(|(p, e)| self.sparse_allows(p, e.kind.is_dir()))
                        .filter_map(|(p, _)| std::str::from_utf8(p).ok())
                        .filter(|p| !removed(p));
                    if spec.unmatched_names(visible).is_none() {
                        continue;
                    }
                }
                return Err(io::Error::other(format!("pathspec '{raw}' did not match any files")));
            }
        }
        Ok(ignored)
    }

    pub fn sparse_allows(&self, path: &[u8], is_dir: bool) -> bool {
        match &self.sparse {
            Some(sp) if sp.is_active() => sp.allows_path(path, is_dir),
            _ => true,
        }
    }

    pub fn find(&self, ctx: &ReadCtx<'_>, path: &[u8]) -> io::Result<Option<Found>> {
        self.find_inner(ctx, path, true, &mut false)
    }

    pub fn find_shallow(&self, ctx: &ReadCtx<'_>, path: &[u8]) -> io::Result<Option<Found>> {
        self.find_inner(ctx, path, false, &mut false)
    }

    /// A miss below a gitlink can change without any update to this view, e.g. after a local submodule init.
    #[cfg(unix)]
    pub fn lookup_shallow(&self, ctx: &ReadCtx<'_>, path: &[u8]) -> io::Result<(Option<Found>, bool)> {
        let mut crossed_module = false;
        let found = self.find_inner(ctx, path, false, &mut crossed_module)?;
        Ok((found, crossed_module))
    }

    fn find_inner(
        &self,
        ctx: &ReadCtx<'_>,
        path: &[u8],
        with_sizes: bool,
        crossed_module: &mut bool,
    ) -> io::Result<Option<Found>> {
        if path.is_empty() {
            return Ok(Some(Found::Upper {
                dir: true,
                under: Some(Low::main(EntryKind::Dir, self.root, 0)),
            }));
        }
        if path == MARKER_NAME {
            return Ok(Some(Found::GivMarker));
        }
        if is_virtual_path(path) {
            return Ok(Some(Found::GivVirtual { dir: path == VIRTUAL_DIR }));
        }
        let mut cur_store: u16 = 0;
        let mut cur_root_tree = self.root;
        let mut sub_prefix_len: usize = 0;
        let load_tree = |store_id: u16, oid: &Oid| {
            if with_sizes {
                ctx.tree(store_id, oid)
            } else {
                ctx.tree_shallow(store_id, oid)
            }
        };
        let (mut low, mut up, mut start) = (Some(load_tree(0, &self.root)?), true, 0usize);
        loop {
            let end = path[start..]
                .iter()
                .position(|&b| b == b'/')
                .map_or(path.len(), |i| start + i);
            let (dir, name) = (&path[..start.saturating_sub(1)], &path[start..end]);
            let deleted = self.white.get(dir).is_some_and(|names| names.contains(name));
            let mut under = match (&low, deleted) {
                (Some(tree), false) => tree.get(name).map(|e| Low {
                    kind: e.kind,
                    oid: e.oid,
                    size: e.size,
                    store_id: cur_store,
                    lfs: false,
                }),
                _ => None,
            };

            // Mount-through read-only submodule trees when traversing a `160000` gitlink entry.
            if let Some(Low {
                kind: EntryKind::Module,
                oid: mod_commit,
                ..
            }) = under
            {
                *crossed_module = true;
                let mod_rel = &path[sub_prefix_len..end];
                if let Some((sub_id, sub_tree)) = ctx.submodules.resolve_module_tree(
                    ctx.store,
                    &cur_root_tree,
                    cur_store,
                    mod_rel,
                    mod_commit,
                )? {
                    under = Some(Low {
                        kind: EntryKind::Dir,
                        oid: sub_tree,
                        size: 0,
                        store_id: sub_id,
                        lfs: false,
                    });
                    cur_store = sub_id;
                    cur_root_tree = sub_tree;
                    sub_prefix_len = (end + 1).min(path.len());
                }
            }

            let above = if up {
                self.upper.get(dir).and_then(|names| names.get(name)).copied()
            } else {
                None
            };
            let last = end == path.len();
            match (above, under) {
                (Some(is_dir), _) => {
                    if !self.sparse_allows(&path[..end], is_dir) {
                        return Ok(None);
                    }
                    if last {
                        return Ok(Some(Found::Upper { dir: is_dir, under }));
                    }
                    if !is_dir {
                        return Ok(None);
                    }
                    low = match under {
                        Some(Low {
                            kind: EntryKind::Dir,
                            oid,
                            store_id,
                            ..
                        }) => Some(load_tree(store_id, &oid)?),
                        _ => None,
                    };
                }
                (None, Some(entry)) => {
                    if !self.sparse_allows(&path[..end], entry.kind.is_dir()) {
                        return Ok(None);
                    }
                    if last {
                        let enriched = if with_sizes {
                            ctx.enrich_entry(
                                &self.root,
                                entry.store_id,
                                path,
                                entry.kind,
                                entry.oid,
                                entry.size,
                            )
                        } else {
                            entry
                        };
                        return Ok(Some(Found::Lower(enriched)));
                    }
                    if entry.kind != EntryKind::Dir {
                        return Ok(None);
                    }
                    low = Some(load_tree(entry.store_id, &entry.oid)?);
                    up = false;
                }
                (None, None) => return Ok(None),
            }
            start = end + 1;
        }
    }

    /// Returns directory prefixes (`""` for root, `"a/b"` for `a/b/.gitignore`) that have a `.gitignore` file in `upper`.
    pub fn upper_gitignore_dirs(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (dir, names) in &self.upper {
            if names.get(b".gitignore".as_slice()) == Some(&false) {
                out.push(String::from_utf8_lossy(dir).into_owned());
            }
        }
        out
    }

    pub fn list(&self, ctx: &ReadCtx<'_>, path: &[u8], found: &Found) -> io::Result<Option<Listing>> {
        self.list_inner(ctx, path, found, true)
    }

    pub fn list_shallow(&self, ctx: &ReadCtx<'_>, path: &[u8], found: &Found) -> io::Result<Option<Listing>> {
        self.list_inner(ctx, path, found, false)
    }

    fn list_inner(
        &self,
        ctx: &ReadCtx<'_>,
        path: &[u8],
        found: &Found,
        with_sizes: bool,
    ) -> io::Result<Option<Listing>> {
        let deleted = self.white.get(path);
        let sparse_active = self.sparse.as_ref().is_some_and(SparseSpec::is_active);
        let lfs_active = with_sizes
            && ctx
                .lfs
                .rules_for_tree(ctx.store, &self.root)
                .is_ok_and(|r| r.is_active());
        let load_tree = |store_id: u16, oid: &Oid| {
            if with_sizes {
                ctx.tree(store_id, oid)
            } else {
                ctx.tree_shallow(store_id, oid)
            }
        };
        match found {
            Found::Lower(Low {
                kind: EntryKind::Dir,
                oid,
                store_id,
                ..
            }) => {
                let tree = load_tree(*store_id, oid)?;
                if (!lfs_active || *store_id != 0) && !sparse_active {
                    Ok(Some(Listing::Tree(
                        *store_id,
                        tree,
                        deleted.cloned().unwrap_or_default(),
                    )))
                } else {
                    let mut items = Vec::with_capacity(tree.entries.len());
                    for entry in &tree.entries {
                        if deleted.is_some_and(|names| names.contains(&entry.name)) {
                            continue;
                        }
                        let child_path = join(path, &entry.name);
                        if sparse_active && !self.sparse_allows(&child_path, entry.kind.is_dir()) {
                            continue;
                        }
                        let low = if lfs_active && *store_id == 0 {
                            ctx.enrich_entry(
                                &self.root,
                                0,
                                &child_path,
                                entry.kind,
                                entry.oid,
                                entry.size,
                            )
                        } else {
                            Low {
                                kind: entry.kind,
                                oid: entry.oid,
                                size: entry.size,
                                store_id: *store_id,
                                lfs: false,
                            }
                        };
                        items.push((entry.name.clone(), Found::Lower(low)));
                    }
                    Ok(Some(Listing::Merged(items)))
                }
            }
            Found::Lower(Low {
                kind: EntryKind::Module,
                ..
            }) => Ok(Some(Listing::Merged(Vec::new()))),
            Found::Upper { dir: true, under } => {
                let above = self.upper.get(path);
                let mut items = Vec::new();
                if let Some(Low {
                    kind: EntryKind::Dir,
                    oid,
                    store_id,
                    ..
                }) = under
                {
                    let tree = load_tree(*store_id, oid)?;
                    for entry in &tree.entries {
                        if deleted.is_some_and(|names| names.contains(&entry.name))
                            || above.is_some_and(|names| names.contains_key(&entry.name))
                        {
                            continue;
                        }
                        let child_path = join(path, &entry.name);
                        if sparse_active && !self.sparse_allows(&child_path, entry.kind.is_dir()) {
                            continue;
                        }
                        let low = if lfs_active && *store_id == 0 {
                            ctx.enrich_entry(&self.root, 0, &child_path, entry.kind, entry.oid, entry.size)
                        } else {
                            Low {
                                kind: entry.kind,
                                oid: entry.oid,
                                size: entry.size,
                                store_id: *store_id,
                                lfs: false,
                            }
                        };
                        items.push((entry.name.clone(), Found::Lower(low)));
                    }
                }
                for (name, &dir) in above.into_iter().flatten() {
                    if sparse_active {
                        let child_path = join(path, name);
                        if !self.sparse_allows(&child_path, dir) {
                            continue;
                        }
                    }
                    items.push((name.clone(), Found::Upper { dir, under: None }));
                }
                Ok(Some(Listing::Merged(items)))
            }
            _ => Ok(None),
        }
    }

    pub fn has_dir(&self, path: &[u8]) -> bool {
        self.upper.contains_key(path)
    }

    pub fn add_upper(&mut self, path: &[u8], dir: bool) {
        let (parent, name) = split(path);
        self.upper.entry(parent.into()).or_default().insert(name.into(), dir);
        if dir {
            self.upper.entry(path.into()).or_default();
        }
    }

    pub fn has_upper(&self, path: &[u8]) -> bool {
        let (parent, name) = split(path);
        self.upper.get(parent).is_some_and(|names| names.contains_key(name))
    }

    pub fn has_white(&self, path: &[u8]) -> bool {
        let (parent, name) = split(path);
        self.white.get(parent).is_some_and(|names| names.contains(name))
    }

    pub fn remove_upper(&mut self, path: &[u8]) {
        let (parent, name) = split(path);
        if let Some(names) = self.upper.get_mut(parent) {
            names.remove(name);
        }
        self.upper.remove(path);
    }

    pub fn add_white(&mut self, path: &[u8]) -> bool {
        let (parent, name) = split(path);
        self.white.entry(parent.into()).or_default().insert(name.into())
    }

    pub fn remove_white(&mut self, path: &[u8]) -> bool {
        let (parent, name) = split(path);
        let Some(names) = self.white.get_mut(parent) else {
            return false;
        };
        let removed = names.remove(name);
        if names.is_empty() {
            self.white.remove(parent);
        }
        removed
    }

    pub fn clear_whites(&mut self) {
        self.white.clear();
    }

    pub fn rename_tree(&mut self, from: &[u8], to: &[u8]) {
        let (parent, name) = split(from);
        if let Some(names) = self.upper.get_mut(parent) {
            names.remove(name);
        }
        let moved: Vec<Box<[u8]>> = self.upper.keys().filter(|dir| within(dir, from)).cloned().collect();
        for dir in moved {
            let names = self.upper.remove(&dir).unwrap_or_default();
            let mut path = to.to_vec();
            path.extend_from_slice(&dir[from.len()..]);
            self.upper.insert(path.into(), names);
        }
        self.add_upper(to, true);
        self.white.retain(|dir, _| !within(dir, from));
    }

    pub fn exchange_upper(&mut self, a: &[u8], a_dir: bool, b: &[u8], b_dir: bool) {
        let a_tree: Vec<(Box<[u8]>, Names)> = if a_dir {
            let keys: Vec<Box<[u8]>> = self
                .upper
                .keys()
                .filter(|d| within(d, a))
                .cloned()
                .collect();
            keys.into_iter()
                .map(|k| {
                    let v = self.upper.remove(&k).unwrap_or_default();
                    (k, v)
                })
                .collect()
        } else {
            Vec::new()
        };
        let b_tree: Vec<(Box<[u8]>, Names)> = if b_dir {
            let keys: Vec<Box<[u8]>> = self
                .upper
                .keys()
                .filter(|d| within(d, b))
                .cloned()
                .collect();
            keys.into_iter()
                .map(|k| {
                    let v = self.upper.remove(&k).unwrap_or_default();
                    (k, v)
                })
                .collect()
        } else {
            Vec::new()
        };
        self.remove_upper(a);
        self.remove_upper(b);
        // Move `a` (and its subtree) into `b`, and `b` (and its subtree) into `a`.
        for (dir, names) in a_tree {
            let mut np = b.to_vec();
            np.extend_from_slice(&dir[a.len()..]);
            self.upper.insert(np.into(), names);
        }
        for (dir, names) in b_tree {
            let mut np = a.to_vec();
            np.extend_from_slice(&dir[b.len()..]);
            self.upper.insert(np.into(), names);
        }
        self.add_upper(b, a_dir);
        self.add_upper(a, b_dir);
    }

    pub fn uppers(&self) -> Vec<(Vec<u8>, bool)> {
        let mut paths = Vec::new();
        for (dir, names) in &self.upper {
            for (name, &is_dir) in names {
                paths.push((join(dir, name), is_dir));
            }
        }
        paths
    }

    // Return child directories before parents. A directory-to-file change
    // must account for every local file before it can start deleting any.
    #[cfg(unix)]
    pub(crate) fn replaceable_dirs(&self, path: &[u8], removes: &HashSet<&[u8]>) -> io::Result<Vec<Vec<u8>>> {
        let mut dirs = vec![path.to_vec()];
        let mut i = 0;
        while i < dirs.len() {
            if let Some(children) = self.upper.get(dirs[i].as_slice()) {
                for (name, is_dir) in children {
                    let child = join(&dirs[i], name);
                    if *is_dir {
                        dirs.push(child);
                    } else if !removes.contains(child.as_slice()) {
                        return Err(io::Error::other(format!(
                            "local file blocks directory replacement: {:?}",
                            String::from_utf8_lossy(&child)
                        )));
                    }
                }
            }
            i += 1;
        }
        dirs.reverse();
        Ok(dirs)
    }

    pub fn upper_is_empty(&self, dir: &[u8]) -> bool {
        self.upper_child_count(dir) == 0
    }

    pub(crate) fn upper_child_count(&self, dir: &[u8]) -> usize {
        self.upper.get(dir).map_or(0, BTreeMap::len)
    }

    pub fn whites(&self) -> Vec<Vec<u8>> {
        let mut paths = Vec::new();
        for (dir, names) in &self.white {
            for name in names {
                paths.push(join(dir, name));
            }
        }
        paths
    }

    /// Returns true if any strict ancestor directory of `path` is currently whited out.
    pub fn has_whited_ancestor(&self, path: &[u8]) -> bool {
        let mut cur = split(path).0;
        while !cur.is_empty() {
            if self.has_white(cur) {
                return true;
            }
            cur = split(cur).0;
        }
        false
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let entries: usize = self.upper.values().map(BTreeMap::len).sum();
        let dirs = self.upper.len().saturating_sub(1);
        (
            entries.saturating_sub(dirs),
            dirs,
            self.white.values().map(HashSet::len).sum(),
        )
    }
}

#[derive(Clone, Debug)]
pub enum Orphan {
    Blob(Low),
    File(Arc<PathBuf>),
    #[cfg(unix)]
    Directory(Arc<fuser::FileAttr>),
    Gone,
}

const SHARDS: u64 = 64;
type Shard = HashMap<u64, (Box<[u8]>, u32)>;

/// Global deduplicated path-key table shared across all mounted workspaces.
pub struct Paths {
    shards: Vec<Mutex<Shard>>,
}

impl Default for Paths {
    fn default() -> Paths {
        Paths {
            shards: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
        }
    }
}

impl Paths {
    fn shard(&self, key: u64) -> std::sync::MutexGuard<'_, Shard> {
        self.shards[(key % SHARDS) as usize].lock().unwrap()
    }

    fn key(&self, path: &[u8], taken: impl Fn(u64) -> bool, hold: Option<&dyn Fn(u64) -> bool>) -> Option<u64> {
        let mut key = natural(path);
        let mut shard = self.shard(key);
        loop {
            match shard.get_mut(&key) {
                Some((kept, holders)) if **kept == *path && !taken(key) => {
                    if hold.is_some_and(|held| !held(key)) {
                        *holders += 1;
                    }
                    return Some(key);
                }
                Some(_) => {
                    key = if key + SHARDS > HASH_MASK {
                        key % SHARDS + SHARDS
                    } else {
                        key + SHARDS
                    };
                }
                None => {
                    hold?;
                    shard.insert(key, (path.into(), 1));
                    return Some(key);
                }
            }
        }
    }

    fn release(&self, key: u64) {
        let mut shard = self.shard(key);
        if let Some((_, holders)) = shard.get_mut(&key) {
            *holders = holders.saturating_sub(1);
            if *holders == 0 {
                shard.remove(&key);
            }
        }
    }

    fn path(&self, key: u64) -> Option<Vec<u8>> {
        self.shard(key).get(&key).map(|(p, _)| p.to_vec())
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.lock().unwrap().len()).sum()
    }
}

struct Node {
    refs: u64,
    gen: u64,
    orphan: Option<Orphan>,
}

pub struct Nodes {
    slot: u64,
    paths: Arc<Paths>,
    next_gen: u64,
    nodes: HashMap<u64, Node>,
    renamed: HashMap<u64, Vec<u8>>,
    by_path: HashMap<Vec<u8>, u64>,
    /// Multi-path hard-link aliases for inodes linked at >= 2 paths.
    aliases: HashMap<u64, Vec<Vec<u8>>>,
}

impl Nodes {
    pub fn new(slot: u64, paths: Arc<Paths>) -> Nodes {
        let mut nodes = HashMap::new();
        nodes.insert(
            slot << HASH_BITS,
            Node {
                refs: 1,
                gen: 1,
                orphan: None,
            },
        );
        Nodes {
            slot,
            paths,
            next_gen: 2,
            nodes,
            renamed: HashMap::new(),
            by_path: HashMap::new(),
            aliases: HashMap::new(),
        }
    }

    pub fn root_id(&self) -> u64 {
        self.slot << HASH_BITS
    }

    pub fn gen_of(&self, id: u64) -> u64 {
        self.nodes.get(&id).map_or(0, |n| n.gen)
    }

    pub fn enter(&mut self, path: &[u8]) -> u64 {
        if path.is_empty() {
            let root = self.root_id();
            if let Some(n) = self.nodes.get_mut(&root) {
                n.refs += 1;
            }
            return root;
        }
        if let Some(&id) = self.by_path.get(path) {
            if let Some(n) = self.nodes.get_mut(&id) {
                if n.orphan.is_none() {
                    n.refs += 1;
                    return id;
                }
            }
            self.by_path.remove(path);
        }
        let slot_prefix = self.slot << HASH_BITS;
        let nodes = &self.nodes;
        let renamed = &self.renamed;
        let taken = |key: u64| {
            let id = slot_prefix | key;
            nodes.get(&id).is_some_and(|n| n.orphan.is_some()) || renamed.contains_key(&id)
        };
        let held = |key: u64| nodes.contains_key(&(slot_prefix | key));
        let key = self.paths.key(path, taken, Some(&held)).unwrap();
        let id = slot_prefix | key;
        let gen = self.next_gen;
        self.next_gen += 1;
        self.nodes
            .entry(id)
            .and_modify(|n| n.refs += 1)
            .or_insert(Node { refs: 1, gen, orphan: None });
        // Whenever linear probing assigned a non-natural key, record the direct mapping so
        // `Paths::release` on an earlier probed-past key can never break `peek(path)` chains.
        if key != natural(path) {
            self.renamed.insert(id, path.to_vec());
            self.by_path.insert(path.to_vec(), id);
        }
        id
    }

    /// Registers an additional hard-link path alias pointing to existing inode `id`.
    pub fn link_path(&mut self, id: u64, new_path: &[u8]) -> Option<u64> {
        let orig = self.at(id)?.0;
        let gen = {
            let n = self.nodes.get_mut(&id)?;
            n.refs += 1;
            n.gen
        };
        self.by_path.insert(orig.clone(), id);
        self.by_path.insert(new_path.to_vec(), id);
        self.renamed.entry(id).or_insert_with(|| orig.clone());
        let list = self.aliases.entry(id).or_insert_with(|| vec![orig]);
        if !list.iter().any(|p| p.as_slice() == new_path) {
            list.push(new_path.to_vec());
        }
        Some(gen)
    }

    /// Unlinks one path of a hard-linked inode. Returns `true` if the inode still has >= 1
    /// remaining live hard-link path (so the caller should NOT orphan the inode).
    pub fn unlink_alias(&mut self, path: &[u8]) -> bool {
        let Some(&id) = self.by_path.get(path) else {
            return false;
        };
        let Some(list) = self.aliases.get_mut(&id) else {
            return false;
        };
        list.retain(|p| p.as_slice() != path);
        self.by_path.remove(path);
        if list.is_empty() {
            self.aliases.remove(&id);
            return false;
        }
        let survivor = list[0].clone();
        self.renamed.insert(id, survivor.clone());
        self.by_path.insert(survivor, id);
        if list.len() == 1 {
            self.aliases.remove(&id);
        }
        true
    }

    pub(crate) fn has_other_alias(&self, path: &[u8]) -> bool {
        self.by_path
            .get(path)
            .and_then(|id| self.aliases.get(id))
            .is_some_and(|paths| paths.iter().any(|p| p.as_slice() != path))
    }

    pub fn peek(&self, path: &[u8]) -> Option<u64> {
        if path.is_empty() {
            return Some(self.root_id());
        }
        if let Some(&id) = self.by_path.get(path) {
            return self.nodes.get(&id).filter(|n| n.orphan.is_none()).map(|_| id);
        }
        let slot_prefix = self.slot << HASH_BITS;
        let key = self.paths.key(
            path,
            |k| {
                let id = slot_prefix | k;
                self.nodes.get(&id).is_some_and(|n| n.orphan.is_some()) || self.renamed.contains_key(&id)
            },
            None,
        )?;
        let id = slot_prefix | key;
        self.nodes.get(&id).filter(|n| n.orphan.is_none()).map(|_| id)
    }

    pub fn at(&self, id: u64) -> Option<(Vec<u8>, Option<Orphan>)> {
        let node = self.nodes.get(&id)?;
        if id == self.root_id() {
            return Some((Vec::new(), node.orphan.clone()));
        }
        if let Some(p) = self.renamed.get(&id) {
            return Some((p.clone(), node.orphan.clone()));
        }
        let p = self.paths.path(id & HASH_MASK)?;
        Some((p, node.orphan.clone()))
    }

    pub fn set_orphan(&mut self, id: u64, orphan: Orphan) {
        if let Some(n) = self.nodes.get_mut(&id) {
            n.orphan = Some(orphan);
        }
    }

    pub fn orphan(&mut self, path: &[u8], orphan: Orphan) -> Option<u64> {
        if let Some(id) = self.peek(path) {
            if let Some(n) = self.nodes.get_mut(&id) {
                n.orphan = Some(orphan);
            }
            self.by_path.remove(path);
            if let Some(old) = self.renamed.remove(&id) {
                self.by_path.remove(&old);
            }
            if let Some(al) = self.aliases.remove(&id) {
                for p in al {
                    self.by_path.remove(&p);
                }
            }
            return Some(id);
        }
        None
    }

    pub fn rename(&mut self, from: &[u8], to: &[u8]) {
        if let Some(id) = self.peek(from) {
            self.by_path.remove(from);
            if let Some(list) = self.aliases.get_mut(&id) {
                if let Some(pos) = list.iter().position(|p| p.as_slice() == from) {
                    list[pos] = to.to_vec();
                } else {
                    list.push(to.to_vec());
                }
                let primary = list[0].clone();
                self.renamed.insert(id, primary);
            } else {
                self.renamed.insert(id, to.to_vec());
            }
            self.by_path.insert(to.to_vec(), id);
        }
    }

    pub fn rename_tree(&mut self, from: &[u8], to: &[u8]) {
        let mut updated_aliases: Vec<(u64, Vec<Vec<u8>>)> = Vec::new();
        for (&id, list) in &self.aliases {
            if self.nodes.get(&id).is_some_and(|n| n.orphan.is_none())
                && list.iter().any(|p| within(p, from))
            {
                let new_list: Vec<Vec<u8>> = list
                    .iter()
                    .map(|p| {
                        if within(p, from) {
                            let mut np = to.to_vec();
                            np.extend_from_slice(&p[from.len()..]);
                            np
                        } else {
                            p.clone()
                        }
                    })
                    .collect();
                updated_aliases.push((id, new_list));
            }
        }
        for (id, new_list) in updated_aliases {
            if let Some(old_list) = self.aliases.insert(id, new_list.clone()) {
                for p in old_list {
                    self.by_path.remove(&p);
                }
            }
            if let Some(first) = new_list.first() {
                self.renamed.insert(id, first.clone());
            }
            for p in new_list {
                self.by_path.insert(p, id);
            }
        }
        let ids: Vec<(u64, Vec<u8>)> = self
            .nodes
            .keys()
            .filter_map(|&id| {
                if self.aliases.contains_key(&id) {
                    return None;
                }
                let (p, orph) = self.at(id)?;
                if orph.is_none() && within(&p, from) {
                    Some((id, p))
                } else {
                    None
                }
            })
            .collect();
        for (id, old_path) in ids {
            let mut new_path = to.to_vec();
            new_path.extend_from_slice(&old_path[from.len()..]);
            self.by_path.remove(&old_path);
            self.renamed.insert(id, new_path.clone());
            self.by_path.insert(new_path, id);
        }
    }

    /// Exchanges live inode path mappings between `a` and `b` (including subtrees for directories).
    pub fn exchange(&mut self, a: &[u8], a_dir: bool, b: &[u8], b_dir: bool) {
        let remap = |p: &[u8]| -> Option<Vec<u8>> {
            if p == a || (a_dir && within(p, a)) {
                let mut np = b.to_vec();
                np.extend_from_slice(&p[a.len()..]);
                Some(np)
            } else if p == b || (b_dir && within(p, b)) {
                let mut np = a.to_vec();
                np.extend_from_slice(&p[b.len()..]);
                Some(np)
            } else {
                None
            }
        };
        let mut updated_aliases: Vec<(u64, Vec<Vec<u8>>)> = Vec::new();
        for (&id, list) in &self.aliases {
            if self.nodes.get(&id).is_some_and(|n| n.orphan.is_none())
                && list.iter().any(|p| remap(p).is_some())
            {
                let new_list: Vec<Vec<u8>> = list
                    .iter()
                    .map(|p| remap(p).unwrap_or_else(|| p.clone()))
                    .collect();
                updated_aliases.push((id, new_list));
            }
        }
        let single_updates: Vec<(u64, Vec<u8>, Vec<u8>)> = self
            .nodes
            .keys()
            .filter_map(|&id| {
                if self.aliases.contains_key(&id) {
                    return None;
                }
                let (p, orph) = self.at(id)?;
                if orph.is_some() {
                    return None;
                }
                let np = remap(&p)?;
                Some((id, p, np))
            })
            .collect();
        for (_, old_p, _) in &single_updates {
            self.by_path.remove(old_p);
        }
        for (id, new_list) in updated_aliases {
            if let Some(old_list) = self.aliases.insert(id, new_list.clone()) {
                for p in old_list {
                    self.by_path.remove(&p);
                }
            }
            if let Some(first) = new_list.first() {
                self.renamed.insert(id, first.clone());
            }
            for p in new_list {
                self.by_path.insert(p, id);
            }
        }
        for (id, _, new_p) in single_updates {
            self.renamed.insert(id, new_p.clone());
            self.by_path.insert(new_p, id);
        }
    }

    pub fn select(&self, pred: impl Fn(&[u8]) -> bool) -> Vec<(u64, Vec<u8>)> {
        self.nodes
            .keys()
            .filter_map(|&id| {
                let (p, orph) = self.at(id)?;
                if orph.is_none() && pred(&p) {
                    Some((id, p))
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn forget(&mut self, id: u64, count: u64) -> Option<Option<Orphan>> {
        if id == self.root_id() {
            return None;
        }
        let remove = match self.nodes.get_mut(&id) {
            Some(node) => {
                node.refs = node.refs.saturating_sub(count);
                node.refs == 0
            }
            None => return None,
        };
        if !remove {
            return None;
        }
        let node = self.nodes.remove(&id)?;
        if let Some(old) = self.renamed.remove(&id) {
            self.by_path.remove(&old);
        }
        if let Some(al) = self.aliases.remove(&id) {
            for p in al {
                self.by_path.remove(&p);
            }
        }
        self.paths.release(id & HASH_MASK);
        Some(node.orphan)
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }
}

impl Drop for Nodes {
    fn drop(&mut self) {
        let root = self.root_id();
        for &id in self.nodes.keys() {
            if id != root {
                self.paths.release(id & HASH_MASK);
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceMeta {
    pub name: String,
    pub base: Oid,
    pub root: Oid,
    pub generation: u64,
    pub readonly: bool,
    #[serde(default)]
    pub human: bool,
    pub change_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub target_ref: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub upper_inventory: bool,
}

fn has_conflict_markers(bytes: &[u8]) -> bool {
    for line in bytes.split(|&b| b == b'\n') {
        let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
        if trimmed.starts_with(b"<<<<<<< ") || trimmed == b"=======" || trimmed.starts_with(b">>>>>>> ") {
            return true;
        }
    }
    false
}

#[derive(Default)]
pub(crate) struct StageOptions {
    pub git_paths: bool,
    pub resolve: bool,
    pub dry_run: bool,
    pub force: bool,
    pub intent: bool,
}

pub(crate) enum SnapshotPaths<'a> {
    Prefixes(&'a [String]),
    CommitFiles(HashSet<&'a str>),
    TrackedChanges(HashSet<&'a str>),
}

pub(crate) struct StagePlan {
    pub added: Vec<String>,
    pub ignored: Vec<String>,
    pub index: Option<BTreeMap<String, StagedEntry>>,
    pub resolved: BTreeSet<String>,
}

/// Persisted content-addressed staging entry (`staged.json`), O(staged) with zero loose objects.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum StagedEntry {
    // Listed in the index, but excluded from commits until a normal add.
    Intent {
        executable: bool,
        symlink: bool,
    },
    Set {
        oid: Oid,
        size: u64,
        executable: bool,
        #[serde(default)]
        symlink: bool,
    },
    Delete,
}

impl StagedEntry {
    // The index is a set of leaves. Installing a/b also removes a from
    // the index, even for a pathspec that selected only the child. A HEAD
    // leaf needs a tombstone while a staged-only leaf can simply go away.
    pub(crate) fn reconcile_files<'a>(
        store: &ObjectStore,
        root: &Oid,
        index: &mut BTreeMap<String, Self>,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> io::Result<()> {
        let mut parents = HashSet::new();
        for path in paths {
            if matches!(index.get(path), Some(Self::Delete)) {
                continue;
            }
            // Restoring an unchanged HEAD file removes its delta but still
            // installs that file in the index.
            let base = store.lookup_path_shallow(root, path.as_bytes())?;
            if !index.contains_key(path) && base.as_ref().is_none_or(|e| e.kind.is_dir()) {
                continue;
            }
            for (end, _) in path.match_indices('/') {
                let parent = &path[..end];
                if parents.insert(parent) {
                    if store
                        .lookup_path_shallow(root, parent.as_bytes())?
                        .is_some_and(|e| !e.kind.is_dir())
                    {
                        index.insert(parent.to_owned(), Self::Delete);
                    } else {
                        index.remove(parent);
                    }
                }
            }
            // The reverse transition must remove staged-only descendants as
            // well as the tracked descendants hidden by the new file.
            let prefix = format!("{path}/");
            let children: Vec<_> = index
                .range(prefix.clone()..)
                .take_while(|(p, _)| p.starts_with(&prefix))
                .filter(|(_, e)| e.kind().is_some())
                .map(|(p, _)| p.clone())
                .collect();
            for child in children {
                index.remove(&child);
            }
            if let Some(dir) = base.filter(|e| e.kind.is_dir()) {
                let mut files = Vec::new();
                store.list_files_shallow(&dir.oid, path.as_bytes(), &mut files)?;
                for (child, _) in files {
                    index.insert(checked_path(&child)?, Self::Delete);
                }
            }
        }
        Ok(())
    }

    pub fn kind(&self) -> Option<EntryKind> {
        match self {
            StagedEntry::Delete => None,
            StagedEntry::Intent { executable, symlink }
            | StagedEntry::Set {
                executable, symlink, ..
            } => Some(if *symlink {
                EntryKind::Link
            } else if *executable {
                EntryKind::Exec
            } else {
                EntryKind::File
            }),
        }
    }
}

/// Persisted CitC-style workspace auto-snapshot ring entry (`auto_snaps.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoSnapEntry {
    pub seq: u64,
    pub snapshot_id: String,
    pub base_commit: Oid,
    pub tree_oid: Option<Oid>,
    pub trigger: String,
    pub changed_count: usize,
    pub created_at: i64,
}

/// Persisted conflict record for interactive human conflict resolution (`conflicts.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConflictEntry {
    pub path: String,
    pub reason: String,
    pub base: Option<Oid>,
    pub ours: Option<Oid>,
    pub theirs: Option<Oid>,
    /// Git modes for base, ours and theirs. Older conflict records lack these.
    #[serde(default)]
    pub modes: [Option<u32>; 3],
    /// Only the deleted source of a divergent rename links its two destinations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename_targets: Option<[String; 2]>,
}

impl ConflictEntry {
    /// Returns Git-compatible two-column porcelain XY conflict code for this unmerged entry.
    pub fn porcelain_xy(&self) -> (char, char) {
        match (self.base.is_some(), self.ours.is_some(), self.theirs.is_some()) {
            (true, false, false) => ('D', 'D'),
            (false, true, false) => ('A', 'U'),
            (true, true, false) => ('U', 'D'),
            (false, false, true) => ('U', 'A'),
            (true, false, true) => ('D', 'U'),
            (false, true, true) => ('A', 'A'),
            _ => ('U', 'U'),
        }
    }
}

/// Generates a 128-bit random per-workspace capability token (`ws_<32-hex>`).
pub fn generate_token(name: &str, slot: u64) -> String {
    let mut bytes = [0u8; 16];
    let filled = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if filled {
        let mut s = String::with_capacity(35);
        s.push_str("ws_");
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        return s;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    crate::oid::make_id(
        "ws",
        &[
            name.as_bytes(),
            &slot.to_le_bytes(),
            &nanos.to_le_bytes(),
            &std::process::id().to_le_bytes(),
        ],
    )
}

const MAX_TRACE_PATHS: usize = 65_536;

/// Per-workspace FUSE read-set trace collected during TAP/exec runs for language-agnostic
/// Constructive Trace dependency discovery.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadTrace {
    pub read_files: Vec<String>,
    pub listed_dirs: Vec<String>,
    pub missing_paths: Vec<String>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Default)]
pub struct TraceAccumulator {
    pub read_files: HashSet<Vec<u8>>,
    pub listed_dirs: HashSet<Vec<u8>>,
    pub missing_paths: HashSet<Vec<u8>>,
    /// Paths created inside the workspace during this traced run (used with `removed_paths` to
    /// filter ephemeral scratch temp files such as Vite `.timestamp-*.mjs` out of `missing_paths`).
    pub created_paths: HashSet<Vec<u8>>,
    pub removed_paths: HashSet<Vec<u8>>,
    pub truncated: bool,
}

fn is_trace_ignored_path(path: &[u8]) -> bool {
    path == MARKER_NAME
        || is_virtual_path(path)
        || path.split(|&b| b == b'/').any(|seg| seg.starts_with(HIDDEN))
}

// Keep an in-flight operation's descriptor alive across a directory repair.
#[cfg(unix)]
#[derive(Clone, Default)]
pub struct UpperDir {
    file: Option<Arc<File>>,
    identity: (u64, u64),
}

#[cfg(unix)]
impl UpperDir {
    fn open(path: &Path) -> io::Result<Self> {
        let file = File::from(longpath::open_dir_fd(path)?);
        let meta = file.metadata()?;
        Ok(Self {
            file: Some(Arc::new(file)),
            identity: (meta.dev(), meta.ino()),
        })
    }

    pub fn raw(&self) -> Option<RawFd> {
        self.file.as_deref().map(AsRawFd::as_raw_fd)
    }

    fn exists(&self, base: &Path, dir: &[u8]) -> io::Result<bool> {
        // A pinned descriptor still stats successfully after rmdir. Check the name.
        let fd = if dir.is_empty() { None } else { self.raw() };
        match longpath::lstat(base, fd, dir) {
            Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFDIR => Err(io::Error::other("invalid upper directory")),
            Ok(st) if dir.is_empty() && self.file.is_some() && self.identity != (st.st_dev, st.st_ino) => Err(
                io::Error::other("upper directory was replaced. Inspect workspace state"),
            ),
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

pub struct Workspace {
    #[cfg(unix)]
    inventory: Mutex<inventory::Inventory>,
    pub name: String,
    pub slot: u64,
    pub dir: PathBuf,
    pub upper_dir: PathBuf,
    #[cfg(unix)]
    upper_fd: RwLock<UpperDir>,
    pub readonly: bool,
    pub human: bool,
    pub persist: bool,
    pub token: String,
    pub marker_bytes: Vec<u8>,
    pub view: RwLock<View>,
    pub nodes: Mutex<Nodes>,
    pub times: RwLock<HashMap<u64, u64>>,
    pub times_log_lines: AtomicU64,
    pub change_id: RwLock<Option<String>>,
    pub snapshot_id: RwLock<Option<String>>,
    pub target_ref: RwLock<Option<String>>,
    pub staged: RwLock<BTreeMap<String, StagedEntry>>,
    pub conflicts: RwLock<BTreeMap<String, ConflictEntry>>,
    pub auto_snaps: RwLock<Vec<AutoSnapEntry>>,
    pub dirty_epoch: AtomicU64,
    pub last_write_ts: AtomicU64,
    pub last_snapped_epoch: AtomicU64,
    pub trace_enabled: AtomicBool,
    pub trace: Mutex<TraceAccumulator>,
    pub gate: RwLock<()>,
    pub copy: Mutex<()>,
    pub commit_lock: Mutex<()>,
    // Preserve the first failed kernel write-out even if close consumes the error.
    writeback_error: Mutex<Option<String>>,
    pub gone: AtomicBool,
    pub recovery_required: AtomicBool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StatusKind {
    Modified,
    Added,
    Deleted,
    Untracked,
    SubmoduleModified,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusEntry {
    pub path: String,
    pub kind: StatusKind,
    pub executable: bool,
    #[serde(default)]
    pub ignored: bool,
    #[serde(default)]
    pub staged: bool,
    #[serde(default)]
    pub conflicted: bool,
    /// Git two-column porcelain X (HEAD vs index): `'M'`, `'A'`, `'D'`, `'U'`, `'?'`, or `None` (`' '`).
    #[serde(default)]
    pub index_status: Option<char>,
    /// Git two-column porcelain Y (index vs worktree): `'M'`, `'D'`, `'U'`, `'?'`, or `None` (`' '`).
    #[serde(default)]
    pub worktree_status: Option<char>,
}

fn checked_path(path: &[u8]) -> io::Result<String> {
    std::str::from_utf8(path).map(str::to_owned).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("non-UTF-8 workspace path: {path:02x?}"),
        )
    })
}

// POSIX path bytes cannot contain NUL. Keep legacy records byte-for-byte
// for ordinary names and escape only the record delimiter.
fn encode_whiteout(buf: &mut Vec<u8>, path: &[u8]) {
    buf.extend(path.iter().map(|&b| if b == b'\n' { 0 } else { b }));
    buf.push(b'\n');
}

fn load_whiteouts(path: &Path, view: &mut View) -> io::Result<()> {
    let mut raw = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let end = raw.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    if end != raw.len() {
        // Otherwise the next append turns a torn record into a different path.
        OpenOptions::new().write(true).open(path)?.set_len(end as u64)?;
    }
    for line in raw[..end].split_mut(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        for b in line.iter_mut() {
            if *b == 0 {
                *b = b'\n';
            }
        }
        view.add_white(line);
    }
    Ok(())
}

// The caller serializes changes with Workspace::copy or the exclusive gate.
// Append before removing the only upper copy. Roll back the append if the
// corresponding filesystem operation fails (including a short log write).
pub(crate) struct Whiteouts<'a> {
    paths: [Option<&'a [u8]>; 2],
    rollback: Option<(File, u64)>,
}

impl Whiteouts<'_> {
    fn append(&mut self) -> io::Result<()> {
        if let Some((file, _)) = &mut self.rollback {
            let mut bytes = Vec::new();
            for path in self.paths.into_iter().flatten() {
                encode_whiteout(&mut bytes, path);
            }
            file.write_all(&bytes)?;
        }
        Ok(())
    }

    pub fn commit(mut self, view: &mut View) {
        for path in self.paths.into_iter().flatten() {
            view.add_white(path);
        }
        self.rollback = None;
    }
}

impl Drop for Whiteouts<'_> {
    fn drop(&mut self) {
        if let Some((file, len)) = &self.rollback {
            if let Err(e) = file.set_len(*len) {
                log::error!("failed to roll back white.log to {len} bytes: {e}");
            }
        }
    }
}

pub(crate) fn read_optional_json<T: serde::de::DeserializeOwned>(dir: &Path, name: &str) -> io::Result<Option<T>> {
    let path = dir.join(name);
    match fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid {name}: {e}"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("cannot read {name}: {e}"))),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IndexWritePhase {
    BeforeReplacement,
    AfterReplacement,
}

#[derive(Debug)]
struct IndexPersistError {
    error: io::Error,
    phase: IndexWritePhase,
}

impl IndexPersistError {
    fn before(error: io::Error) -> Self {
        Self {
            error,
            phase: IndexWritePhase::BeforeReplacement,
        }
    }

    fn after(error: io::Error) -> Self {
        Self {
            error,
            phase: IndexWritePhase::AfterReplacement,
        }
    }

    fn after_replacement(&self) -> bool {
        self.phase == IndexWritePhase::AfterReplacement
    }
}

impl std::fmt::Display for IndexPersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for IndexPersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<IndexPersistError> for io::Error {
    fn from(error: IndexPersistError) -> Self {
        error.error
    }
}

impl Workspace {
    pub fn write_blocked(&self) -> bool {
        self.readonly || self.gone.load(Ordering::Relaxed) || self.recovery_required.load(Ordering::Acquire)
    }

    pub fn check_recovery(&self) -> io::Result<()> {
        if self.recovery_required.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "workspace installation incomplete; restart givd before writing",
            ));
        }
        if self.gone.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create(
        name: String,
        slot: u64,
        dir: PathBuf,
        base: Oid,
        root: Oid,
        readonly: bool,
        human: bool,
        persist: bool,
        change_id: Option<String>,
        snapshot_id: Option<String>,
        target_ref: Option<String>,
        token: String,
        marker_bytes: Vec<u8>,
        paths: Arc<Paths>,
    ) -> io::Result<Workspace> {
        let upper_dir = dir.join("upper");
        if persist || !readonly {
            // An unregistered directory may be the only copy of local edits.
            fs::create_dir(&dir)?;
        }
        if !readonly {
            if let Err(e) = fs::create_dir(&upper_dir) {
                let _ = fs::remove_dir(&dir);
                return Err(e);
            }
        }
        #[cfg(unix)]
        let upper_fd = if !readonly {
            UpperDir::open(&upper_dir).unwrap_or_default()
        } else {
            UpperDir::default()
        };
        #[cfg(unix)]
        let inventory = if persist && !readonly {
            inventory::Inventory::open(&dir, &mut View::new(base, root, 1), false)?
        } else {
            inventory::Inventory::default()
        };
        let ws = Workspace {
            #[cfg(unix)]
            inventory: Mutex::new(inventory),
            name,
            slot,
            dir,
            upper_dir,
            #[cfg(unix)]
            upper_fd: RwLock::new(upper_fd),
            readonly,
            human,
            persist,
            token,
            marker_bytes,
            view: RwLock::new(View::new(base, root, 1)),
            nodes: Mutex::new(Nodes::new(slot, paths)),
            times: RwLock::new(HashMap::new()),
            times_log_lines: AtomicU64::new(0),
            change_id: RwLock::new(change_id),
            snapshot_id: RwLock::new(snapshot_id),
            target_ref: RwLock::new(target_ref),
            staged: RwLock::new(BTreeMap::new()),
            conflicts: RwLock::new(BTreeMap::new()),
            auto_snaps: RwLock::new(Vec::new()),
            dirty_epoch: AtomicU64::new(0),
            last_write_ts: AtomicU64::new(0),
            last_snapped_epoch: AtomicU64::new(0),
            trace_enabled: AtomicBool::new(false),
            trace: Mutex::new(TraceAccumulator::default()),
            gate: RwLock::new(()),
            copy: Mutex::new(()),
            commit_lock: Mutex::new(()),
            writeback_error: Mutex::new(None),
            gone: AtomicBool::new(false),
            recovery_required: AtomicBool::new(false),
        };
        if persist {
            if let Err(e) = ws.save(&ws.view.read().unwrap()).and_then(|()| ws.sync_state()) {
                let _ = fs::remove_dir_all(&ws.dir);
                return Err(e);
            }
        }
        Ok(ws)
    }

    pub fn open(
        dir: PathBuf,
        slot: u64,
        marker_fn: impl Fn(&str, bool, bool, &str) -> Vec<u8>,
        paths: Arc<Paths>,
    ) -> io::Result<Workspace> {
        let meta: WorkspaceMeta = read_optional_json(&dir, "meta.json")?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing meta.json"))?;
        if dir.file_name().and_then(|n| n.to_str()) != Some(meta.name.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "workspace name in meta.json differs from directory",
            ));
        }
        let upper_dir = dir.join("upper");
        let mut view = View::new(meta.base, meta.root, meta.generation);

        if !meta.readonly {
            if !upper_dir
                .symlink_metadata()
                .map_err(|e| io::Error::new(e.kind(), format!("cannot open upper directory: {e}")))?
                .is_dir()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing or invalid upper directory",
                ));
            }
            #[cfg(unix)]
            exchange::recover(&dir)?;
            // Scan upper tree on disk to rebuild in-memory upper index (cleanup leftover temp files).
            fn scan_upper(base: &Path, rel: &[u8], view: &mut View) -> io::Result<()> {
                let mut cur = crate::sys::join_git_rel(base, rel);
                #[cfg(target_os = "linux")]
                let _hold = if longpath::needs_dirfd(base, rel) {
                    let root = longpath::open_dir_fd(base)?;
                    let (hold, parent, leaf) = longpath::resolve_parent(root.as_raw_fd(), rel)?;
                    use std::os::unix::ffi::OsStrExt;
                    cur = PathBuf::from(format!("/proc/self/fd/{parent}"))
                        .join(std::ffi::OsStr::from_bytes(leaf.to_bytes()));
                    Some((root, hold))
                } else {
                    None
                };
                for entry in fs::read_dir(&cur)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let nb_cow = crate::sys::os_str_to_bytes(&name);
                    let nb = nb_cow.as_ref();
                    if nb.starts_with(HIDDEN) {
                        let _ = fs::remove_file(entry.path());
                        continue;
                    }
                    let child = join(rel, nb);
                    let is_dir = entry.file_type()?.is_dir();
                    view.add_upper(&child, is_dir);
                    if is_dir {
                        scan_upper(base, &child, view)?;
                    }
                }
                Ok(())
            }
            scan_upper(&upper_dir, b"", &mut view)?;

            load_whiteouts(&dir.join("white.log"), &mut view)?;
        }

        // Load times log.
        let mut times = HashMap::new();
        let mut times_lines = 0u64;
        let times_path = dir.join("times.log");
        if !meta.readonly && times_path.exists() {
            if let Ok(text) = fs::read_to_string(&times_path) {
                for line in text.lines() {
                    times_lines += 1;
                    if let Some((k, v)) = line.split_once(' ') {
                        if let (Ok(key), Ok(ts)) = (u64::from_str_radix(k, 16), v.parse::<u64>()) {
                            times.insert(key, ts);
                        }
                    }
                }
            }
        }

        #[cfg(unix)]
        let inventory = if !meta.readonly {
            inventory::Inventory::open(&dir, &mut view, meta.upper_inventory)?
        } else {
            inventory::Inventory::default()
        };
        let migrate_inventory = !meta.readonly && !meta.upper_inventory;
        let staged = read_optional_json(&dir, "staged.json")?.unwrap_or_default();
        let conflicts = read_optional_json(&dir, "conflicts.json")?.unwrap_or_default();
        let auto_snaps = read_optional_json(&dir, "auto_snaps.json")?.unwrap_or_default();
        if let Some(sp) = read_optional_json::<SparseSpec>(&dir, "sparse.json")? {
            let norm = sp.normalized();
            if norm.is_active() {
                view.sparse = Some(norm);
            }
        }

        let mut generated_token = false;
        let token = match meta.token.filter(|t| !t.is_empty()) {
            Some(t) => t,
            None => {
                generated_token = true;
                generate_token(&meta.name, slot)
            }
        };
        let marker_bytes = marker_fn(&meta.name, meta.readonly, meta.human, &token);
        #[cfg(unix)]
        let upper_fd = if !meta.readonly {
            UpperDir::open(&upper_dir).unwrap_or_default()
        } else {
            UpperDir::default()
        };
        let ws = Workspace {
            #[cfg(unix)]
            inventory: Mutex::new(inventory),
            name: meta.name,
            slot,
            dir,
            upper_dir,
            #[cfg(unix)]
            upper_fd: RwLock::new(upper_fd),
            readonly: meta.readonly,
            human: meta.human,
            persist: true,
            token,
            marker_bytes,
            view: RwLock::new(view),
            nodes: Mutex::new(Nodes::new(slot, paths)),
            times: RwLock::new(times),
            times_log_lines: AtomicU64::new(times_lines),
            change_id: RwLock::new(meta.change_id),
            snapshot_id: RwLock::new(meta.snapshot_id),
            target_ref: RwLock::new(meta.target_ref),
            staged: RwLock::new(staged),
            conflicts: RwLock::new(conflicts),
            auto_snaps: RwLock::new(auto_snaps),
            dirty_epoch: AtomicU64::new(0),
            last_write_ts: AtomicU64::new(0),
            last_snapped_epoch: AtomicU64::new(0),
            trace_enabled: AtomicBool::new(false),
            trace: Mutex::new(TraceAccumulator::default()),
            gate: RwLock::new(()),
            copy: Mutex::new(()),
            commit_lock: Mutex::new(()),
            writeback_error: Mutex::new(None),
            gone: AtomicBool::new(false),
            recovery_required: AtomicBool::new(false),
        };
        if generated_token || migrate_inventory {
            ws.save(&ws.view.read().unwrap())?;
        }
        Ok(ws)
    }

    pub fn root_id(&self) -> u64 {
        self.slot << HASH_BITS
    }

    pub fn real(&self, path: &[u8]) -> PathBuf {
        crate::sys::join_git_rel(&self.upper_dir, path)
    }

    // Keep the parent open through metadata, readlink and the no-follow read.
    // The state prefix can put an otherwise valid mount path over PATH_MAX.
    pub fn upper_path(&self, path: &[u8]) -> io::Result<(PathBuf, Option<File>)> {
        #[cfg(target_os = "linux")]
        if longpath::needs_dirfd(&self.upper_dir, path) {
            use std::os::unix::ffi::OsStrExt;
            let upper = self.upper_fd();
            if let Some(root) = upper.file {
                let (hold, _, leaf) = longpath::resolve_parent(root.as_raw_fd(), path)?;
                let parent = match hold {
                    Some(parent) => File::from(parent),
                    None => root.try_clone()?,
                };
                let dir = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()));
                return Ok((dir.join(std::ffi::OsStr::from_bytes(leaf.to_bytes())), Some(parent)));
            }
        }
        Ok((self.real(path), None))
    }

    fn inspect_upper(&self, path: &[u8]) -> io::Result<(PathBuf, Option<File>, fs::Metadata)> {
        let inspect = || {
            let (real, hold) = self.upper_path(path)?;
            let meta = fs::symlink_metadata(&real)?;
            Ok((real, hold, meta))
        };
        inspect().map_err(|e: io::Error| {
            io::Error::new(
                e.kind(),
                format!("cannot inspect upper file {:?}: {e}", String::from_utf8_lossy(path)),
            )
        })
    }

    fn worktree_lfs_rules(
        &self,
        ctx: &ReadCtx<'_>,
        view: &View,
        case: gix::glob::pattern::Case,
    ) -> io::Result<Arc<lfs::LfsRules>> {
        let path = b".gitattributes";
        match view.find_shallow(ctx, path)? {
            Some(Found::Upper { dir: false, .. }) => {
                let (real, _hold, meta) = self.inspect_upper(path)?;
                if meta.is_file() {
                    let mut data = Vec::new();
                    crate::sys::open_read_nofollow(&real)?.read_to_end(&mut data)?;
                    return Ok(Arc::new(lfs::LfsRules::from_attributes_bytes(&data).with_case(case)));
                }
            }
            Some(Found::Lower(_)) => return ctx.lfs.rules_for_tree_with_case(ctx.store, &view.root, Some(case)),
            _ => {}
        }
        Ok(Arc::new(lfs::LfsRules::empty()))
    }

    #[cfg(unix)]
    #[inline]
    pub fn upper_fd(&self) -> UpperDir {
        self.upper_fd.read().unwrap().clone()
    }

    pub fn orphan_rel(&self, id: u64) -> Vec<u8> {
        format!(".giv-tmp-orphan-{id:x}").into_bytes()
    }

    pub fn orphan_path(&self, id: u64) -> PathBuf {
        self.upper_dir.join(format!(".giv-tmp-orphan-{id:x}"))
    }

    // Unlink and clean share the same open-inode contract. Do not change aliases
    // before the backing operation succeeds, and retain an orphan for open fds.
    #[cfg(unix)]
    pub(crate) fn unlink_upper_file(&self, view: &mut View, path: &[u8]) -> io::Result<Option<u64>> {
        self.check_upper_dir(view, split(path).0)?;
        let upper = self.upper_fd();
        let mut nodes = self.nodes.lock().unwrap();
        let id = nodes.peek(path);
        if nodes.has_other_alias(path) {
            self.remove_upper_recorded(path, || longpath::unlink(&self.upper_dir, upper.raw(), path))?;
            nodes.unlink_alias(path);
        } else if let Some(id) = id {
            self.remove_upper_recorded(path, || {
                longpath::rename_rel(&self.upper_dir, upper.raw(), path, &self.orphan_rel(id), 0)
            })?;
            nodes.orphan(path, Orphan::File(Arc::new(self.orphan_path(id))));
        } else {
            self.remove_upper_recorded(path, || longpath::unlink(&self.upper_dir, upper.raw(), path))?;
        }
        view.remove_upper(path);
        Ok(id)
    }

    pub fn modified(&self, path: &[u8]) -> u64 {
        self.times
            .read()
            .unwrap()
            .get(&natural(path))
            .copied()
            .unwrap_or(FILE_NANOS)
    }

    pub fn retime(&self, updates: &[(u64, u64)]) -> io::Result<()> {
        if updates.is_empty() || self.readonly {
            return Ok(());
        }
        let compact_snapshot = {
            let mut times = self.times.write().unwrap();
            for &(k, v) in updates {
                times.insert(k, v);
            }
            let total_lines = self
                .times_log_lines
                .fetch_add(updates.len() as u64, Ordering::Relaxed)
                + updates.len() as u64;
            if total_lines > (times.len() as u64 * 4).max(2048) {
                Some(times.iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>())
            } else {
                None
            }
        };
        if let Some(all) = compact_snapshot {
            let mut buf = String::with_capacity(all.len() * 32);
            for (k, v) in &all {
                buf.push_str(&format!("{k:x} {v}\n"));
            }
            write_whole(&self.dir.join("times.log"), buf.as_bytes())?;
            self.times_log_lines.store(all.len() as u64, Ordering::Relaxed);
            return Ok(());
        }
        let mut buf = String::new();
        for &(k, v) in updates {
            buf.push_str(&format!("{k:x} {v}\n"));
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("times.log"))?;
        f.write_all(buf.as_bytes())?;
        Ok(())
    }

    pub fn save(&self, view: &View) -> io::Result<()> {
        self.save_head(
            view.base,
            view.root,
            view.generation,
            self.target_ref.read().unwrap().clone(),
        )
    }

    pub(crate) fn save_head(
        &self,
        base: Oid,
        root: Oid,
        generation: u64,
        target_ref: Option<String>,
    ) -> io::Result<()> {
        if !self.persist {
            return Ok(());
        }
        let meta = WorkspaceMeta {
            name: self.name.clone(),
            base,
            root,
            generation,
            readonly: self.readonly,
            human: self.human,
            change_id: self.change_id.read().unwrap().clone(),
            snapshot_id: self.snapshot_id.read().unwrap().clone(),
            target_ref,
            token: Some(self.token.clone()),
            upper_inventory: !self.readonly,
        };
        let bytes = serde_json::to_vec(&meta).map_err(io::Error::other)?;
        self.write_state_record(&self.dir.join("meta.json"), &bytes)
    }

    // Opening successfully is a durability boundary too: a preceding process
    // may have stopped after rename but before its parent-directory fsync.
    pub(crate) fn sync_state(&self) -> io::Result<()> {
        if !self.persist {
            return Ok(());
        }
        for name in ["meta.json", "staged.json", "conflicts.json", "sparse.json", "white.log"] {
            match fs::File::open(self.dir.join(name)) {
                Ok(file) => file.sync_all()?,
                Err(e) if e.kind() == io::ErrorKind::NotFound && name != "meta.json" => {}
                Err(e) => return Err(e),
            }
        }
        if !self.readonly {
            crate::transaction::sync_dir(&self.upper_dir)?;
        }
        crate::transaction::sync_dir(&self.dir)?;
        if let Some(parent) = self.dir.parent() {
            crate::transaction::sync_dir(parent)?;
        }
        Ok(())
    }

    pub(crate) fn cleanup_state_temps(&self) -> io::Result<()> {
        let mut removed = false;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(".giv-tmp-w-")) else {
                continue;
            };
            let Some((pid, seq)) = suffix.split_once('-') else {
                continue;
            };
            if pid.parse::<u32>().is_ok() && seq.parse::<u64>().is_ok() && entry.file_type()?.is_file() {
                fs::remove_file(entry.path())?;
                removed = true;
            }
        }
        if removed {
            crate::transaction::sync_dir(&self.dir)?;
        }
        Ok(())
    }

    // Once the journal is visible a failed sync must stop installation.
    // Ordinary writers still rely on errors occurring before replacement.
    fn write_state_record(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        if self.recovery_required.load(Ordering::Acquire) {
            return crate::transaction::write_record(path, bytes);
        }
        write_whole(path, bytes)
    }

    pub fn save_sparse(&self, spec: Option<&SparseSpec>) -> io::Result<()> {
        if !self.persist {
            return Ok(());
        }
        let path = self.dir.join("sparse.json");
        match spec {
            Some(sp) if sp.is_active() => {
                let raw = serde_json::to_vec_pretty(sp).map_err(io::Error::other)?;
                write_whole(&path, &raw)
            }
            _ => match fs::remove_file(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            },
        }
    }

    #[cfg(unix)]
    pub fn record_writeback_error(&self, id: u64, error: impl std::fmt::Debug) {
        let name = self
            .nodes
            .lock()
            .unwrap()
            .at(id)
            .map(|(p, _)| String::from_utf8_lossy(&p).into_owned())
            .unwrap_or_else(|| format!("inode {id}"));
        self.writeback_error.lock().unwrap().get_or_insert_with(|| {
            format!("writeback failed for {name:?}: {error:?}. Verify and rewrite affected data before retrying")
        });
    }

    pub fn check_writeback(&self, acknowledge: bool) -> io::Result<()> {
        let mut pending = self.writeback_error.lock().unwrap();
        if let Some(error) = pending.as_ref() {
            let err = io::Error::other(error.clone());
            if acknowledge {
                pending.take();
            }
            return Err(err);
        }
        Ok(())
    }

    pub fn mark_dirty(&self) {
        self.dirty_epoch.fetch_add(1, Ordering::Relaxed);
        let ts = now_unix().max(0) as u64;
        self.last_write_ts.store(ts, Ordering::Relaxed);
    }

    pub fn enable_trace(&self, enable: bool, reset: bool) {
        if reset {
            let mut tr = self.trace.lock().unwrap();
            tr.read_files.clear();
            tr.listed_dirs.clear();
            tr.missing_paths.clear();
            tr.created_paths.clear();
            tr.removed_paths.clear();
            tr.truncated = false;
        }
        self.trace_enabled.store(enable, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_read_file(&self, path: &[u8]) {
        if !self.trace_enabled.load(Ordering::Relaxed) || path.is_empty() || is_trace_ignored_path(path) {
            return;
        }
        let mut tr = self.trace.lock().unwrap();
        if tr.read_files.contains(path) {
            return;
        }
        if tr.read_files.len() >= MAX_TRACE_PATHS {
            tr.truncated = true;
            return;
        }
        tr.read_files.insert(path.to_vec());
    }

    #[inline]
    pub fn record_listed_dir(&self, path: &[u8]) {
        if !self.trace_enabled.load(Ordering::Relaxed) || is_trace_ignored_path(path) {
            return;
        }
        let mut tr = self.trace.lock().unwrap();
        if tr.listed_dirs.contains(path) {
            return;
        }
        if tr.listed_dirs.len() >= MAX_TRACE_PATHS {
            tr.truncated = true;
            return;
        }
        tr.listed_dirs.insert(path.to_vec());
    }

    #[inline]
    pub fn record_missing_path(&self, path: &[u8]) {
        if !self.trace_enabled.load(Ordering::Relaxed) || path.is_empty() || is_trace_ignored_path(path) {
            return;
        }
        let mut tr = self.trace.lock().unwrap();
        if tr.missing_paths.contains(path) {
            return;
        }
        if tr.missing_paths.len() >= MAX_TRACE_PATHS {
            tr.truncated = true;
            return;
        }
        tr.missing_paths.insert(path.to_vec());
    }

    #[inline]
    pub fn record_created_path(&self, path: &[u8]) {
        if !self.trace_enabled.load(Ordering::Relaxed) || path.is_empty() || is_trace_ignored_path(path) {
            return;
        }
        let mut tr = self.trace.lock().unwrap();
        if tr.created_paths.len() < MAX_TRACE_PATHS {
            tr.created_paths.insert(path.to_vec());
        }
    }

    #[inline]
    pub fn record_removed_path(&self, path: &[u8]) {
        if !self.trace_enabled.load(Ordering::Relaxed) || path.is_empty() || is_trace_ignored_path(path) {
            return;
        }
        let mut tr = self.trace.lock().unwrap();
        if tr.created_paths.contains(path) && tr.removed_paths.len() < MAX_TRACE_PATHS {
            tr.removed_paths.insert(path.to_vec());
        }
    }

    /// Exports the normalized, repo-tree-filtered FUSE read trace for this workspace:
    /// - `read_files`: only files present in `root` (excludes scratch build artifacts in `upper/`).
    /// - `listed_dirs`: `""` or directories present in `root`.
    /// - `missing_paths`: paths absent from `root` whose immediate parent exists in `root`
    ///   (excludes scratch-created-and-removed ephemeral temp files and probes inside scratch dirs).
    pub fn take_trace(&self, store: &ObjectStore, root: &Oid, reset: bool) -> io::Result<ReadTrace> {
        let (raw_reads, raw_dirs, raw_missing, raw_ephemeral, truncated) = {
            let mut tr = self.trace.lock().unwrap();
            let out = if reset {
                let created = std::mem::take(&mut tr.created_paths);
                let removed = std::mem::take(&mut tr.removed_paths);
                let ephemeral: HashSet<Vec<u8>> = removed.into_iter().filter(|p| created.contains(p)).collect();
                (
                    std::mem::take(&mut tr.read_files),
                    std::mem::take(&mut tr.listed_dirs),
                    std::mem::take(&mut tr.missing_paths),
                    ephemeral,
                    std::mem::replace(&mut tr.truncated, false),
                )
            } else {
                let ephemeral: HashSet<Vec<u8>> = tr
                    .removed_paths
                    .iter()
                    .filter(|p| tr.created_paths.contains(*p))
                    .cloned()
                    .collect();
                (
                    tr.read_files.clone(),
                    tr.listed_dirs.clone(),
                    tr.missing_paths.clone(),
                    ephemeral,
                    tr.truncated,
                )
            };
            out
        };

        let mut read_files = Vec::new();
        for p in raw_reads {
            if let Some(e) = store.lookup_path_shallow(root, &p)? {
                if !e.kind.is_dir() {
                    if let Ok(s) = String::from_utf8(p) {
                        read_files.push(s);
                    }
                }
            }
        }
        read_files.sort();
        read_files.dedup();

        let mut listed_dirs = Vec::new();
        for d in raw_dirs {
            let valid = if d.is_empty() {
                true
            } else {
                store.lookup_path_shallow(root, &d)?.is_some_and(|e| e.kind.is_dir())
            };
            if valid {
                if let Ok(s) = String::from_utf8(d) {
                    listed_dirs.push(s);
                }
            }
        }
        listed_dirs.sort();
        listed_dirs.dedup();

        let mut missing_paths = Vec::new();
        for m in raw_missing {
            if raw_ephemeral.contains(&m) {
                continue;
            }
            if store.lookup_path_shallow(root, &m)?.is_some() {
                continue;
            }
            let parent = split(&m).0;
            let parent_in_root = if parent.is_empty() {
                true
            } else {
                store
                    .lookup_path_shallow(root, parent)?
                    .is_some_and(|e| e.kind.is_dir())
            };
            if parent_in_root {
                if let Ok(s) = String::from_utf8(m) {
                    missing_paths.push(s);
                }
            }
        }
        missing_paths.sort();
        missing_paths.dedup();

        Ok(ReadTrace {
            read_files,
            listed_dirs,
            missing_paths,
            truncated,
        })
    }

    pub fn record_auto_snap(&self, entry: AutoSnapEntry) -> io::Result<AutoSnapEntry> {
        let mut ring = self.auto_snaps.write().unwrap();
        let next_seq = ring.last().map_or(1, |e| e.seq + 1);
        let mut rec = entry;
        rec.seq = next_seq;
        // The last entry is also the deduplication key. Publishing it before
        // the file is installed would let a retry skip a failed checkpoint.
        let mut next = ring[ring.len().saturating_sub(AUTO_SNAP_CAP - 1)..].to_vec();
        next.push(rec.clone());
        if self.persist && !self.readonly {
            let raw = serde_json::to_vec_pretty(&next).map_err(io::Error::other)?;
            let path = self.dir.join("auto_snaps.json");
            #[cfg(unix)]
            crate::transaction::write_record(&path, &raw)?;
            #[cfg(not(unix))]
            write_whole(&path, &raw)?;
        }
        *ring = next;
        Ok(rec)
    }

    pub fn list_auto_snaps(&self) -> Vec<AutoSnapEntry> {
        self.auto_snaps.read().unwrap().clone()
    }

    pub fn save_staged(&self) -> io::Result<()> {
        self.persist_index(&self.staged.read().unwrap())
    }

    fn fence_index_error(&self, mut error: IndexPersistError) -> IndexPersistError {
        if error.after_replacement() {
            self.recovery_required.store(true, Ordering::Release);
            error.error = io::Error::new(
                error.error.kind(),
                format!(
                    "{}; workspace index is visible but not confirmed durable, restart givd before writing",
                    error.error
                ),
            );
        }
        error
    }

    fn persist_index_inner(&self, staged: &BTreeMap<String, StagedEntry>) -> Result<(), IndexPersistError> {
        if !self.persist || self.readonly {
            return Ok(());
        }
        let path = self.dir.join("staged.json");
        #[cfg(unix)]
        if self.recovery_required.load(Ordering::Acquire) {
            if staged.is_empty() {
                return match fs::remove_file(&path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    result => result.map_err(IndexPersistError::before),
                };
            }
            let bytes = serde_json::to_vec(staged).map_err(|e| IndexPersistError::before(io::Error::other(e)))?;
            return crate::transaction::write_record(&path, &bytes).map_err(IndexPersistError::before);
        }
        if staged.is_empty() {
            return match fs::remove_file(&path) {
                Ok(()) => crate::transaction::sync_dir(&self.dir)
                    .map_err(|e| self.fence_index_error(IndexPersistError::after(e))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(IndexPersistError::before(e)),
            };
        }
        let bytes = serde_json::to_vec(staged).map_err(|e| IndexPersistError::before(io::Error::other(e)))?;
        replace_file(&path, &bytes, None).map_err(IndexPersistError::before)?;
        crate::transaction::sync_dir(&self.dir).map_err(|e| self.fence_index_error(IndexPersistError::after(e)))
    }

    pub(crate) fn persist_index(&self, staged: &BTreeMap<String, StagedEntry>) -> io::Result<()> {
        self.persist_index_inner(staged).map_err(io::Error::from)
    }

    // The caller holds the staged write lock. If rename/unlink succeeded but
    // its directory sync failed, adopt the visible index before fencing and
    // returning the error so live state cannot lag the persisted state.
    pub(crate) fn persist_index_update(
        &self,
        current: &mut BTreeMap<String, StagedEntry>,
        next: BTreeMap<String, StagedEntry>,
    ) -> io::Result<()> {
        match self.persist_index_inner(&next) {
            Ok(()) => {
                *current = next;
                Ok(())
            }
            Err(error) => {
                if error.after_replacement() {
                    *current = next;
                }
                Err(error.into())
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn clear_conflicts(&self) -> io::Result<()> {
        let mut current = self.conflicts.write().unwrap();
        self.persist_conflicts(&BTreeMap::new())?;
        current.clear();
        Ok(())
    }

    pub fn save_conflicts(&self) -> io::Result<()> {
        self.persist_conflicts(&self.conflicts.read().unwrap())
    }

    pub(crate) fn persist_conflicts(&self, conflicts: &BTreeMap<String, ConflictEntry>) -> io::Result<()> {
        if !self.persist || self.readonly {
            return Ok(());
        }
        let path = self.dir.join("conflicts.json");
        if conflicts.is_empty() {
            return match fs::remove_file(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        let bytes = serde_json::to_vec(conflicts).map_err(io::Error::other)?;
        self.write_state_record(&path, &bytes)
    }

    pub(crate) fn check_conflict_markers(&self, path: &str) -> io::Result<()> {
        let (real, _hold) = self.upper_path(path.as_bytes())?;
        let md = match real.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        if md.is_file() && has_conflict_markers(&fs::read(real)?) {
            return Err(io::Error::other(format!(
                "`{path}` still contains conflict markers; edit it first or pass --force / --ours / --theirs"
            )));
        }
        Ok(())
    }

    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.read().unwrap().is_empty()
    }

    pub fn list_conflicts(&self) -> Vec<ConflictEntry> {
        self.conflicts.read().unwrap().values().cloned().collect()
    }

    /// The live view can prove a missing directory contained only directories.
    /// Startup has no such evidence and must still reject missing persistent state.
    #[cfg(unix)]
    pub(crate) fn check_upper_dir(&self, view: &View, dir: &[u8]) -> io::Result<()> {
        if self.readonly {
            return Ok(());
        }
        {
            let upper = self.upper_fd.read().unwrap();
            if upper.exists(&self.upper_dir, b"")? && (dir.is_empty() || upper.exists(&self.upper_dir, dir)?) {
                return Ok(());
            }
        }
        self.rebuild_upper_dirs(view, dir)
    }

    #[cfg(unix)]
    fn rebuild_upper_dirs(&self, view: &View, dir: &[u8]) -> io::Result<()> {
        self.check_recovery()?;
        // Recheck under the exclusive lock. Status and FUSE lookup may race
        // with one another while holding shared locks on the same view.
        let mut upper = self.upper_fd.write().unwrap();
        let mut missing = dir;
        if !upper.exists(&self.upper_dir, b"")? {
            let removed = match &upper.file {
                #[cfg(target_os = "linux")]
                Some(file) => longpath::directory_removed(file)?,
                #[cfg(not(target_os = "linux"))]
                Some(file) => file.metadata()?.nlink() == 0,
                None => false,
            };
            if !self.dir.symlink_metadata()?.is_dir() || !removed {
                return Err(io::Error::other("upper directory was moved. Inspect workspace state"));
            }
            if self.persist {
                let meta = read_optional_json::<WorkspaceMeta>(&self.dir, "meta.json")?;
                if !meta.is_some_and(|m| m.name == self.name && m.token.as_ref() == Some(&self.token)) {
                    return Err(io::Error::other(
                        "cannot rebuild upper directory without matching workspace metadata",
                    ));
                }
            }
            missing = b"";
        } else {
            if dir.is_empty() || upper.exists(&self.upper_dir, dir)? {
                return Ok(());
            }
            while !split(missing).0.is_empty() && !upper.exists(&self.upper_dir, split(missing).0)? {
                missing = split(missing).0;
            }
        }
        if !view.has_dir(missing) {
            return Err(io::ErrorKind::NotFound.into());
        }
        let mut dirs = Vec::new();
        for (path, names) in &view.upper {
            if within(path, missing) {
                if names.values().any(|&is_dir| !is_dir) {
                    return Err(io::Error::other(format!(
                        "workspace {} lost upper files below {}. Restore the workspace from backup",
                        self.name,
                        self.real(missing).display()
                    )));
                }
                if !path.is_empty() {
                    dirs.push(path.as_ref());
                }
            }
        }
        if missing.is_empty() {
            fs::create_dir(&self.upper_dir)?;
            *upper = UpperDir::open(&self.upper_dir)?;
        }
        dirs.sort_unstable();
        for path in dirs {
            longpath::mkdir(&self.upper_dir, upper.raw(), path, 0o755)?;
        }
        log::warn!("rebuilt missing upper directory {}", self.real(missing).display());
        Ok(())
    }

    pub fn ensure_dirs(&self, dir: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            let view = self.view.read().unwrap();
            if view.has_dir(dir) {
                return self.check_upper_dir(&view, dir);
            }
        }
        self.ensure_dirs_locked(&mut self.view.write().unwrap(), dir)
    }

    pub(crate) fn ensure_dirs_locked(&self, view: &mut View, dir: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            let mut parent = dir;
            while !parent.is_empty() && !view.has_dir(parent) {
                parent = split(parent).0;
            }
            self.check_upper_dir(view, parent)?;
        }
        if dir.is_empty() {
            return Ok(());
        }
        let mut cur = Vec::new();
        #[cfg(unix)]
        let upper = self.upper_fd();
        for part in dir.split(|&b| b == b'/') {
            if !cur.is_empty() {
                cur.push(b'/');
            }
            cur.extend_from_slice(part);
            if !view.has_dir(&cur) {
                #[cfg(unix)]
                let mk = longpath::mkdir(&self.upper_dir, upper.raw(), &cur, 0o755);
                #[cfg(not(unix))]
                let mk = fs::create_dir(crate::sys::verbatim_path(&self.real(&cur)));
                match mk {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        let (real, _parent) = self.upper_path(&cur)?;
                        if !real.symlink_metadata()?.is_dir() {
                            return Err(io::ErrorKind::NotADirectory.into());
                        }
                    }
                    Err(e) => return Err(e),
                }
                view.add_upper(&cur, true);
            }
        }
        Ok(())
    }

    pub(crate) fn prepare_whiteouts<'a>(
        &self,
        first: Option<&'a [u8]>,
        second: Option<&'a [u8]>,
    ) -> io::Result<Whiteouts<'a>> {
        let mut pending = self.open_whiteouts([first, second])?;
        pending.append()?;
        Ok(pending)
    }

    fn open_whiteouts<'a>(&self, paths: [Option<&'a [u8]>; 2]) -> io::Result<Whiteouts<'a>> {
        let mut pending = Whiteouts { paths, rollback: None };
        if !self.readonly && paths.iter().any(Option::is_some) {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.dir.join("white.log"))?;
            let len = file.metadata()?.len();
            pending.rollback = Some((file, len));
        }
        Ok(pending)
    }

    pub fn rewrite_whites(&self, view: &View) -> io::Result<()> {
        if self.readonly {
            return Ok(());
        }
        let mut buf = Vec::new();
        for p in view.whites() {
            encode_whiteout(&mut buf, &p);
        }
        self.write_state_record(&self.dir.join("white.log"), &buf)
    }

    pub fn remove_dir(&self, path: &[u8]) -> io::Result<()> {
        if path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot prune the upper root",
            ));
        }
        #[cfg(unix)]
        {
            if longpath::needs_dirfd(&self.upper_dir, path) {
                return longpath::rmdir(&self.upper_dir, self.upper_fd().raw(), path);
            }
        }
        let real = crate::sys::verbatim_path(&self.real(path));
        // Clean any leftover hidden temp files before rmdir.
        if let Ok(rd) = fs::read_dir(&real) {
            for e in rd.flatten() {
                if crate::sys::os_str_to_bytes(&e.file_name()).starts_with(HIDDEN) {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        fs::remove_dir(&real)
    }

    pub fn materialize_rel(
        &self,
        ctx: &ReadCtx<'_>,
        low: &Low,
        rel: &[u8],
        writable: bool,
        mtime_nanos: u64,
    ) -> io::Result<()> {
        #[cfg(not(unix))]
        {
            return self.materialize(ctx, low, &self.real(rel), writable, mtime_nanos);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if !longpath::needs_dirfd(&self.upper_dir, rel) {
                return self.materialize(ctx, low, &self.real(rel), writable, mtime_nanos);
            }
            let upper = self.upper_fd();
            let ufd = upper.raw();
            let (parent, _leaf) = split(rel);
            let tmp_name = format!(
                ".giv-tmp-m-{}-{}",
                std::process::id(),
                TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let tmp_rel = join(parent, tmp_name.as_bytes());
            if low.kind == EntryKind::Link {
                let blob = ctx.blob(low.store_id, &low.oid)?;
                longpath::symlink(&self.upper_dir, ufd, &blob, &tmp_rel)?;
                longpath::rename_rel(&self.upper_dir, ufd, &tmp_rel, rel, 0)?;
                return Ok(());
            }
            let mode = match low.kind {
                EntryKind::Exec => 0o755,
                _ => 0o644,
            };
            {
                let mut f = longpath::open_file(
                    &self.upper_dir,
                    ufd,
                    &tmp_rel,
                    libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC,
                    mode,
                )?;
                if low.lfs {
                    let raw_ptr = ctx.blob(low.store_id, &low.oid)?;
                    if let Some(ptr) = lfs::parse_pointer(&raw_ptr) {
                        if let Some(src_path) = ctx.lfs.object_path(&ptr.sha256) {
                            let mut src = File::open(src_path)?;
                            io::copy(&mut src, &mut f)?;
                        } else {
                            f.write_all(&raw_ptr)?;
                        }
                    } else {
                        f.write_all(&raw_ptr)?;
                    }
                } else {
                    let blob = ctx.blob(low.store_id, &low.oid)?;
                    f.write_all(&blob)?;
                }
                f.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            let ts = libc::timespec {
                tv_sec: (mtime_nanos / 1_000_000_000) as libc::time_t,
                tv_nsec: (mtime_nanos % 1_000_000_000) as _,
            };
            let _ = longpath::utimens(&self.upper_dir, ufd, &tmp_rel, &[ts, ts]);
            // Once upper/ is published it is authoritative after restart.
            // Directory fsync alone does not persist the copied file bytes.
            longpath::open_file(&self.upper_dir, ufd, &tmp_rel, libc::O_RDONLY, 0)?.sync_all()?;
            longpath::rename_rel(&self.upper_dir, ufd, &tmp_rel, rel, 0)?;
            Ok(())
        }
    }

    pub fn materialize(
        &self,
        ctx: &ReadCtx<'_>,
        low: &Low,
        dest: &Path,
        writable: bool,
        mtime_nanos: u64,
    ) -> io::Result<()> {
        let tmp = dest.with_file_name(format!(
            ".giv-tmp-m-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if low.kind == EntryKind::Link {
            let blob = ctx.blob(low.store_id, &low.oid)?;
            let target = PathBuf::from(crate::sys::bytes_to_os_string(&blob));
            crate::sys::create_symlink(&target, &tmp, false)?;
            crate::sys::atomic_replace(&tmp, dest)?;
            return Ok(());
        }
        let mode = match low.kind {
            EntryKind::Exec => 0o755,
            _ => {
                if writable {
                    0o644
                } else {
                    0o644
                }
            }
        };
        {
            let mut f = crate::sys::create_file_with_mode(&tmp, mode)?;
            if low.lfs {
                let raw_ptr = ctx.blob(low.store_id, &low.oid)?;
                if let Some(ptr) = lfs::parse_pointer(&raw_ptr) {
                    if let Some(src_path) = ctx.lfs.object_path(&ptr.sha256) {
                        let mut src = File::open(src_path)?;
                        io::copy(&mut src, &mut f)?;
                    } else {
                        f.write_all(&raw_ptr)?;
                    }
                } else {
                    f.write_all(&raw_ptr)?;
                }
            } else {
                let blob = ctx.blob(low.store_id, &low.oid)?;
                f.write_all(&blob)?;
            }
        }
        // Explicitly set permissions so daemon process umask does not strip mode bits.
        crate::sys::set_permissions_mode(&tmp, mode)?;
        // Set mtime to match lower file timestamp.
        crate::sys::set_mtime_nanos(&tmp, mtime_nanos as i128);
        File::open(&tmp)?.sync_all()?;
        crate::sys::atomic_replace(&tmp, dest)?;
        Ok(())
    }

    /// Computes O(changed) workspace status directly from the in-memory overlay (`upper` + `white`).
    pub fn status(&self, ctx: &ReadCtx<'_>, include_ignored: bool) -> io::Result<Vec<StatusEntry>> {
        let _gate = self.gate.read().unwrap();
        self.status_locked(ctx, include_ignored)
    }

    /// Ignored Cargo configuration is deliberately not made part of a snapshot, but Cargo still reads it from the
    /// command's directory or any parent while commands run in the live workspace. Surface every ignored
    /// `.cargo/config(.toml)`, so a local file cannot silently change build behavior while status says the tree is clean.
    pub fn ignored_build_configs(&self, ctx: &ReadCtx<'_>) -> io::Result<Vec<String>> {
        if self.readonly {
            return Ok(Vec::new());
        }
        let view = self.view.read().unwrap();
        let ig = IgnoreRules::load_view(ctx.store, &view, Some(&self.upper_dir))?;
        let staged = self.staged.read().unwrap();
        let mut found = Vec::new();
        for (path, is_dir) in view.uppers() {
            if is_dir
                || ![
                    (b".cargo/config".as_slice(), b"/.cargo/config".as_slice()),
                    (b".cargo/config.toml".as_slice(), b"/.cargo/config.toml".as_slice()),
                ]
                .iter()
                .any(|(whole, nested)| path == *whole || path.ends_with(nested))
            {
                continue;
            }
            if ctx
                .store
                .lookup_path_shallow(&view.root, &path)?
                .is_some()
                || staged.contains_key(&checked_path(&path)?)
            {
                continue;
            }
            let rel = checked_path(&path)?;
            if ig.is_ignored(&rel, false) {
                found.push(rel.to_string());
            }
        }
        found.sort();
        found.dedup();
        Ok(found)
    }

    /// Like [`Self::status`], when the caller already holds `self.gate`.
    pub fn status_locked(&self, ctx: &ReadCtx<'_>, include_ignored: bool) -> io::Result<Vec<StatusEntry>> {
        self.check_writeback(false)?;
        let view = self.view.read().unwrap();
        #[cfg(unix)]
        self.check_upper_dir(&view, b"")?;
        if self.readonly {
            return Ok(Vec::new());
        }
        let store = ctx.store;
        let ig = IgnoreRules::load_view(store, &view, Some(&self.upper_dir))?;
        let lfs_rules = self.worktree_lfs_rules(ctx, &view, ig.path_case())?;
        let staged_map = self.staged.read().unwrap();
        let conflict_map = self.conflicts.read().unwrap();
        let mut entries: BTreeMap<String, StatusEntry> = BTreeMap::new();

        // 1. Deleted paths from whiteouts (if they existed in base tree).
        for wp in view.whites() {
            if !view.sparse_allows(&wp, false) && !view.sparse_allows(&wp, true) {
                continue;
            }
            if let Some((mod_path, mod_commit)) = ctx.submodules.find_enclosing_module(store, &view.root, &wp)? {
                if wp.len() > mod_path.len() {
                    let sub_rel = &wp[mod_path.len() + 1..];
                    if let Some((sub_id, sub_tree)) =
                        ctx.submodules.resolve_module_tree(store, &view.root, 0, &mod_path, mod_commit)?
                    {
                        if let Some(sub_store) = ctx.submodules.store(sub_id) {
                            if sub_store
                                .lookup_path_shallow(&sub_tree, sub_rel)?
                                .is_some()
                            {
                                let mp = checked_path(&mod_path)?;
                                entries.entry(mp.clone()).or_insert(StatusEntry {
                                    path: mp,
                                    kind: StatusKind::SubmoduleModified,
                                    executable: false,
                                    ignored: false,
                                    staged: false,
                                    conflicted: false,
                                    index_status: None,
                                    worktree_status: Some('M'),
                                });
                            }
                        }
                    }
                    continue;
                }
            }
            let Some(base_entry) = store.lookup_path_shallow(&view.root, &wp)? else {
                continue;
            };
            if base_entry.kind == EntryKind::Dir {
                let mut sub = Vec::new();
                store.list_files_shallow(&base_entry.oid, &wp, &mut sub)?;
                for (fp, _) in sub {
                    let s = checked_path(&fp)?;
                    let conflicted = conflict_map.contains_key(&s);
                    entries.insert(
                        s.clone(),
                        StatusEntry {
                            staged: false,
                            conflicted,
                            path: s,
                            kind: StatusKind::Deleted,
                            executable: false,
                            ignored: false,
                            index_status: if conflicted { Some('U') } else { None },
                            worktree_status: Some(if conflicted { 'U' } else { 'D' }),
                        },
                    );
                }
            } else {
                let s = checked_path(&wp)?;
                let conflicted = conflict_map.contains_key(&s);
                entries.insert(
                    s.clone(),
                    StatusEntry {
                        staged: false,
                        conflicted,
                        path: s,
                        kind: StatusKind::Deleted,
                        executable: false,
                        ignored: false,
                        index_status: if conflicted { Some('U') } else { None },
                        worktree_status: Some(if conflicted { 'U' } else { 'D' }),
                    },
                );
            }
        }

        // 2. Modified/added/untracked files in upper overlay.
        for (up_path, is_dir) in view.uppers() {
            if is_dir || !view.sparse_allows(&up_path, false) {
                continue;
            }
            let rel = checked_path(&up_path)?;
            let (real, _hold, meta) = self.inspect_upper(&up_path)?;
            if let Some((mod_path, mod_commit)) = ctx.submodules.find_enclosing_module(store, &view.root, &up_path)? {
                if up_path.len() > mod_path.len() {
                    let sub_rel = &up_path[mod_path.len() + 1..];
                    if let Some((sub_id, sub_tree)) =
                        ctx.submodules.resolve_module_tree(store, &view.root, 0, &mod_path, mod_commit)?
                    {
                        if let Some(sub_store) = ctx.submodules.store(sub_id) {
                            if let Some(mut sub_e) =
                                sub_store.lookup_path_shallow(&sub_tree, sub_rel)?
                            {
                                resolve_entry_size(&sub_store, &mut sub_e)?;
                                if !same_blob_content(&sub_store, &real, &meta, sub_e.kind, &sub_e.oid, sub_e.size)? {
                                    let mp = checked_path(&mod_path)?;
                                    entries.entry(mp.clone()).or_insert(StatusEntry {
                                        path: mp,
                                        kind: StatusKind::SubmoduleModified,
                                        executable: false,
                                        ignored: false,
                                        staged: false,
                                        conflicted: false,
                                        index_status: None,
                                        worktree_status: Some('M'),
                                    });
                                }
                            }
                        }
                    }
                    // Untracked/build files inside a read-only submodule stay local and never pollute parent status.
                    continue;
                }
            }
            let mut base_entry = store
                .lookup_path_shallow(&view.root, &up_path)?
                .filter(|e| !e.kind.is_dir());
            if let Some(entry) = base_entry.as_mut() {
                resolve_entry_size(store, entry)?;
            }
            let tracked = base_entry.is_some();
            let is_ignored = !tracked && !staged_map.contains_key(&rel) && ig.is_ignored(&rel, false);
            if is_ignored && !include_ignored {
                continue;
            }
            let conflicted = conflict_map.contains_key(&rel);
            if meta.file_type().is_symlink() {
                if let Some(base_e) = &base_entry {
                    if !conflicted && same_blob_content(store, &real, &meta, base_e.kind, &base_e.oid, base_e.size)? {
                        entries.remove(&rel);
                        continue;
                    }
                }
                let is_typechange = base_entry
                    .as_ref()
                    .is_some_and(|b| b.kind != EntryKind::Link);
                entries.insert(
                    rel.clone(),
                    StatusEntry {
                        staged: false,
                        conflicted,
                        path: rel,
                        kind: if tracked {
                            StatusKind::Modified
                        } else {
                            StatusKind::Untracked
                        },
                        executable: false,
                        ignored: is_ignored,
                        index_status: if conflicted {
                            Some('U')
                        } else if !tracked {
                            Some('?')
                        } else {
                            None
                        },
                        worktree_status: Some(if conflicted {
                            'U'
                        } else if is_typechange {
                            'T'
                        } else if tracked {
                            'M'
                        } else {
                            '?'
                        }),
                    },
                );
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let executable = crate::sys::is_executable(&meta);
            if let Some(base_e) = base_entry {
                let is_lfs = lfs_rules.matches(&up_path);
                if !conflicted
                    && same_blob_content_with_lfs(
                        store,
                        &real,
                        &meta,
                        base_e.kind,
                        &base_e.oid,
                        base_e.size,
                        is_lfs,
                    )?
                {
                    entries.remove(&rel);
                    continue;
                }
                let is_typechange = base_e.kind == EntryKind::Link;
                entries.insert(
                    rel.clone(),
                    StatusEntry {
                        staged: false,
                        conflicted,
                        path: rel,
                        kind: StatusKind::Modified,
                        executable,
                        ignored: false,
                        index_status: if conflicted { Some('U') } else { None },
                        worktree_status: Some(if conflicted {
                            'U'
                        } else if is_typechange {
                            'T'
                        } else {
                            'M'
                        }),
                    },
                );
            } else {
                entries.insert(
                    rel.clone(),
                    StatusEntry {
                        staged: false,
                        conflicted,
                        path: rel,
                        kind: StatusKind::Untracked,
                        executable,
                        ignored: is_ignored,
                        index_status: if conflicted { Some('U') } else { Some('?') },
                        worktree_status: Some(if conflicted { 'U' } else { '?' }),
                    },
                );
            }
        }

        // 3. Reconcile content-addressed staged entries (O(staged), zero cost when empty).
        if !staged_map.is_empty() {
            for (rel, se) in staged_map.iter() {
                let pb = rel.as_bytes();
                let base_e = store
                    .lookup_path_shallow(&view.root, pb)?
                    .filter(|e| !e.kind.is_dir());
                let mut idx_ch = match se {
                    // Intent after a staged deletion keeps the deletion in the index.
                    StagedEntry::Intent { .. } | StagedEntry::Delete => base_e.as_ref().map(|_| 'D'),
                    StagedEntry::Set { oid, .. } => {
                        let sk = se.kind().unwrap_or(EntryKind::File);
                        match &base_e {
                            None => Some('A'),
                            Some(b) if (b.kind == EntryKind::Link) != (sk == EntryKind::Link) => Some('T'),
                            Some(b) if b.kind != sk || b.oid != *oid => Some('M'),
                            _ => None,
                        }
                    }
                };

                let ignored_replacement = matches!(se, StagedEntry::Delete) && ig.is_ignored(rel, false);
                let replacement_status = (include_ignored || !ignored_replacement).then_some('?');
                let (mut wt_ch, executable) = match view.find_shallow(ctx, pb)? {
                    None | Some(Found::GivMarker) | Some(Found::GivVirtual { .. }) | Some(Found::Upper { dir: true, .. }) => match se {
                        StagedEntry::Delete => (None, false),
                        StagedEntry::Intent { executable, .. } | StagedEntry::Set { executable, .. } => {
                            (Some('D'), *executable)
                        }
                    },
                    Some(Found::Upper { dir: false, .. }) => {
                        let (real, _hold, meta) = self.inspect_upper(pb)?;
                        {
                            let exec = meta.is_file() && crate::sys::is_executable(&meta);
                            match se {
                                StagedEntry::Delete => (replacement_status, exec),
                                StagedEntry::Intent { .. } => (Some('A'), exec),
                                StagedEntry::Set { oid, size, .. } => {
                                    let sk = se.kind().unwrap_or(EntryKind::File);
                                    if meta.file_type().is_symlink() != (sk == EntryKind::Link) {
                                        (Some('T'), exec)
                                    } else {
                                        let is_lfs = lfs_rules.matches(pb);
                                        let same = same_blob_content_with_lfs(
                                            store, &real, &meta, sk, oid, *size, is_lfs,
                                        )?;
                                        (if same { None } else { Some('M') }, exec)
                                    }
                                }
                            }
                        }
                    }
                    Some(Found::Lower(low)) => {
                        let exec = low.kind == EntryKind::Exec;
                        match se {
                            StagedEntry::Delete => (replacement_status, exec),
                            StagedEntry::Intent { .. } => (Some('A'), exec),
                            StagedEntry::Set { oid, .. } => {
                                let sk = se.kind().unwrap_or(EntryKind::File);
                                if (low.kind == EntryKind::Link) != (sk == EntryKind::Link) {
                                    (Some('T'), exec)
                                } else if low.kind == sk && low.oid == *oid {
                                    (None, exec)
                                } else {
                                    (Some('M'), exec)
                                }
                            }
                        }
                    }
                };

                let conflicted = conflict_map.contains_key(rel);
                if conflicted {
                    idx_ch = Some('U');
                    wt_ch = Some('U');
                }
                if idx_ch.is_none() && wt_ch.is_none() {
                    entries.remove(rel);
                    continue;
                }
                let kind = match (idx_ch, wt_ch) {
                    (Some('A'), _) => StatusKind::Added,
                    (Some('D'), None) | (None, Some('D')) => StatusKind::Deleted,
                    (None, Some('?')) | (Some('?'), Some('?')) => StatusKind::Untracked,
                    _ => StatusKind::Modified,
                };
                entries.insert(
                    rel.clone(),
                    StatusEntry {
                        path: rel.clone(),
                        kind,
                        executable,
                        ignored: ignored_replacement && wt_ch == Some('?'),
                        staged: idx_ch.is_some(),
                        conflicted,
                        index_status: idx_ch,
                        worktree_status: wt_ch,
                    },
                );
            }
        }

        // 4. Ensure every unresolved conflict entry appears in status with Git-accurate XY codes,
        // even if its overlay file was not written (e.g., file/directory or delete/delete conflicts).
        for (rel, ce) in conflict_map.iter() {
            let (ix, wy) = ce.porcelain_xy();
            entries
                .entry(rel.clone())
                .and_modify(|e| {
                    e.conflicted = true;
                    e.index_status = Some(ix);
                    e.worktree_status = Some(wy);
                })
                .or_insert_with(|| StatusEntry {
                    path: rel.clone(),
                    kind: StatusKind::Modified,
                    executable: false,
                    ignored: false,
                    staged: false,
                    conflicted: true,
                    index_status: Some(ix),
                    worktree_status: Some(wy),
                });
        }

        Ok(entries.into_values().collect())
    }

    /// Commit -a uses a temporary index. The caller owns the commit lock,
    /// the store write transaction and rollback of that temporary index.
    pub(crate) fn stage_tracked_for_commit(&self, ctx: &ReadCtx<'_>) -> io::Result<()> {
        let _gate = self.gate.write().unwrap();
        let plan = self.plan_stage_locked(ctx, false, true, &[], StageOptions::default())?;
        if let Some(index) = plan.index {
            *self.staged.write().unwrap() = index;
        }
        Ok(())
    }

    // Capture manual resolutions with the same mode, LFS and attribute checks
    // as add. The caller journals the proposed index with the conflict removal.
    #[cfg(unix)]
    pub(crate) fn plan_manual_resolution(
        &self,
        ctx: &ReadCtx<'_>,
        paths: &[String],
        force: bool,
        stage: bool,
    ) -> io::Result<Option<BTreeMap<String, StagedEntry>>> {
        let _gate = self.gate.write().unwrap();
        if !force {
            for path in paths {
                self.check_conflict_markers(path)?;
            }
        }
        if !stage {
            return Ok(None);
        }
        let options = StageOptions {
            resolve: true,
            ..Default::default()
        };
        Ok(self.plan_stage_locked(ctx, false, false, paths, options)?.index)
    }

    // The caller holds the exclusive workspace gate and decides whether
    // the index is temporary, standalone or paired with conflict removal.
    pub(crate) fn plan_stage_locked(
        &self,
        ctx: &ReadCtx<'_>,
        all: bool,
        update_only: bool,
        paths: &[String],
        options: StageOptions,
    ) -> io::Result<StagePlan> {
        let StageOptions {
            force,
            intent,
            git_paths,
            resolve,
            dry_run,
        } = options;
        let filter = crate::pathspec::Paths::query(paths, git_paths)?;
        let mut status_entries = self.status_locked(ctx, force)?;
        let view = self.view.read().unwrap();
        let store = ctx.store;
        let ig = IgnoreRules::load_view(store, &view, Some(&self.upper_dir))?;
        let lfs_rules = self.worktree_lfs_rules(ctx, &view, ig.path_case())?;
        let matches_path = |p: &str| filter.matches(p);
        let mut resolved = BTreeSet::new();
        let ignored = if git_paths {
            // A staged deletion with no visible replacement belongs in status,
            // but cannot match an add pathspec or become a staging candidate.
            status_entries.retain(|e| e.conflicted || e.index_status != Some('D') || e.worktree_status.is_some());
            let index = self.staged.read().unwrap();
            view.validate_git_add(
                ctx,
                paths,
                &status_entries,
                (!force).then_some(&ig),
                &index,
                update_only,
            )?
        } else {
            Vec::new()
        };
        let mut candidates: BTreeSet<String> = BTreeSet::new();
        for e in &status_entries {
            if e.kind == StatusKind::SubmoduleModified {
                continue;
            }
            if update_only {
                if e.kind == StatusKind::Untracked && !e.staged && !e.conflicted {
                    continue;
                }
                if !paths.is_empty() && !matches_path(&e.path) {
                    continue;
                }
                candidates.insert(e.path.clone());
            } else if all || matches_path(&e.path) {
                candidates.insert(e.path.clone());
            }
        }
        // Also allow explicitly naming a path (e.g. a reverted file that is still staged) or an ignored file with `-f`.
        if !all && !update_only && !git_paths {
            let cur_staged = self.staged.read().unwrap();
            for p in cur_staged.keys() {
                if matches_path(p) {
                    candidates.insert(p.clone());
                }
            }
            let mut ignored_rejected: Vec<String> = Vec::new();
            for raw in paths {
                let clean = raw.trim_matches('/');
                if clean.is_empty() || clean == "." {
                    continue;
                }
                if let Some(Found::Upper { dir: false, .. }) = view.find_shallow(ctx, clean.as_bytes())? {
                    let tracked = store
                        .lookup_path_shallow(&view.root, clean.as_bytes())?
                        .is_some()
                        || cur_staged.contains_key(clean);
                    if !tracked && ig.is_ignored(clean, false) {
                        if force {
                            candidates.insert(clean.to_string());
                        } else {
                            ignored_rejected.push(clean.to_string());
                        }
                    } else {
                        candidates.insert(clean.to_string());
                    }
                }
            }
            drop(cur_staged);
            if !ignored_rejected.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "The following paths are ignored by one of your .gitignore files:\n{}\nhint: Use -f if you really want to add them.",
                        ignored_rejected.join("\n")
                    ),
                ));
            }
        }

        if resolve {
            for entry in &status_entries {
                if entry.conflicted && candidates.contains(&entry.path) {
                    if git_paths {
                        self.check_conflict_markers(&entry.path)?;
                    }
                    resolved.insert(entry.path.clone());
                }
            }
        }
        if dry_run {
            return Ok(StagePlan {
                added: candidates.into_iter().collect(),
                ignored,
                index: None,
                resolved,
            });
        }
        let mut touched = Vec::new();
        let mut staged = self.staged.read().unwrap().clone();
        for rel in candidates {
            // A new file at a staged deletion is untracked, even if HEAD
            // still contains the old name. Neither -u nor commit -a adds it.
            if update_only && matches!(staged.get(&rel), Some(StagedEntry::Delete)) && !resolved.contains(&rel) {
                continue;
            }
            let pb = rel.as_bytes();
            if let Some((mod_path, _)) = ctx.submodules.find_enclosing_module(store, &view.root, pb)? {
                if pb.len() > mod_path.len() {
                    continue;
                }
            }
            let mut base_e = store
                .lookup_path_shallow(&view.root, pb)?
                .filter(|e| !e.kind.is_dir());
            if let Some(entry) = base_e.as_mut() {
                resolve_entry_size(store, entry)?;
            }
            if intent {
                // -N only affects additions. Tracked paths that disappeared
                // must still be removed from the index.
                if base_e.is_some()
                    && !matches!(staged.get(&rel), Some(StagedEntry::Delete))
                    && matches!(view.find_shallow(ctx, pb)?, None | Some(Found::Upper { dir: true, .. }))
                {
                    staged.insert(rel.clone(), StagedEntry::Delete);
                    touched.push(rel);
                    continue;
                }
                if (base_e.is_none() && !staged.contains_key(&rel))
                    || matches!(staged.get(&rel), Some(StagedEntry::Delete))
                {
                    let (executable, symlink) = match view.find_shallow(ctx, pb)? {
                        Some(Found::Upper { dir: false, .. }) => {
                            let (_, _hold, meta) = self.inspect_upper(pb)?;
                            (
                                meta.is_file() && crate::sys::is_executable(&meta),
                                meta.file_type().is_symlink(),
                            )
                        }
                        Some(Found::Lower(low)) if !low.kind.is_dir() => {
                            (low.kind == EntryKind::Exec, low.kind == EntryKind::Link)
                        }
                        _ => continue,
                    };
                    staged.insert(rel.clone(), StagedEntry::Intent { executable, symlink });
                    touched.push(rel);
                }
                continue;
            }
            match view.find_shallow(ctx, pb)? {
                None
                | Some(Found::GivMarker)
                | Some(Found::GivVirtual { .. })
                | Some(Found::Upper { dir: true, .. }) => {
                    if base_e.is_some() {
                        staged.insert(rel.clone(), StagedEntry::Delete);
                        touched.push(rel);
                    } else if staged.remove(&rel).is_some() {
                        touched.push(rel);
                    }
                }
                Some(Found::Lower(_)) => {
                    // Matches HEAD cleanly -> remove any stale staged entry.
                    if staged.remove(&rel).is_some() {
                        touched.push(rel);
                    }
                }
                Some(Found::Upper { dir: false, .. }) => {
                    let (real, _hold, meta) = self.inspect_upper(pb)?;
                    if meta.file_type().is_symlink() {
                        if let Some(ref b) = base_e {
                            if same_blob_content(store, &real, &meta, b.kind, &b.oid, b.size)? {
                                staged.remove(&rel);
                                touched.push(rel);
                                continue;
                            }
                        }
                        let target = fs::read_link(&real)?;
                        let tb_cow = crate::sys::os_str_to_bytes(target.as_os_str());
                        let tb = tb_cow.as_ref();
                        let oid = store.write_blob(tb)?;
                        staged.insert(
                            rel.clone(),
                            StagedEntry::Set {
                                oid,
                                size: tb.len() as u64,
                                executable: false,
                                symlink: true,
                            },
                        );
                        touched.push(rel);
                        continue;
                    }
                    if !meta.is_file() {
                        continue;
                    }
                    let executable = crate::sys::is_executable(&meta);
                    let is_lfs = lfs_rules.matches(pb);
                    if let Some(ref b) = base_e {
                        if same_blob_content_with_lfs(store, &real, &meta, b.kind, &b.oid, b.size, is_lfs)? {
                            staged.remove(&rel);
                            touched.push(rel);
                            continue;
                        }
                    }
                    let (oid, size) = if is_lfs {
                        let ptr = ctx.lfs.store_file(&real)?;
                        let ptr_bytes = lfs::format_pointer(&ptr.sha256, ptr.size);
                        let oid = store.write_blob(&ptr_bytes)?;
                        (oid, ptr_bytes.len() as u64)
                    } else {
                        let mut f = crate::sys::open_read_nofollow(&real)?;
                        if !f.metadata()?.file_type().is_file() {
                            continue;
                        }
                        let mut bytes = Vec::with_capacity(meta.len() as usize);
                        f.read_to_end(&mut bytes)?;
                        if pb.ends_with(b"/.gitattributes") || pb == b".gitattributes" {
                            let violations = admission::check_attributes_bytes(&rel, &bytes);
                            if !violations.is_empty() {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    format!("admission rejected: {}: {}", violations[0].path, violations[0].reason),
                                ));
                            }
                        }
                        let oid = store.write_blob_with_base(&bytes, base_e.as_ref().map(|b| &b.oid))?;
                        (oid, bytes.len() as u64)
                    };
                    staged.insert(
                        rel.clone(),
                        StagedEntry::Set {
                            oid,
                            size,
                            executable,
                            symlink: false,
                        },
                    );
                    touched.push(rel);
                }
            }
        }
        StagedEntry::reconcile_files(store, &view.root, &mut staged, touched.iter().map(String::as_str))?;
        Ok(StagePlan {
            added: touched,
            ignored,
            index: Some(staged),
            resolved,
        })
    }

    /// Stages deletion of tracked paths from the index without removing them from the working tree
    /// (matches `git rm --cached <path...>`).
    pub fn stage_delete_cached(&self, ctx: &ReadCtx<'_>, paths: &[String]) -> io::Result<Vec<String>> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "workspace is read-only"));
        }
        let _gate = self.gate.read().unwrap();
        let view = self.view.read().unwrap();
        let store = ctx.store;
        let mut index = self.staged.write().unwrap();
        let mut staged = index.clone();
        let mut removed = Vec::new();
        for raw in paths {
            let clean = raw.trim_matches('/');
            if clean.is_empty() || clean == "." {
                continue;
            }
            let mut matched = false;
            match store.lookup_path_shallow(&view.root, clean.as_bytes())? {
                Some(e) if e.kind == EntryKind::Dir => {
                    let mut sub = Vec::new();
                    store.list_files_shallow(&e.oid, clean.as_bytes(), &mut sub)?;
                    for (fp, _) in sub {
                        let s = checked_path(&fp)?;
                        staged.insert(s.clone(), StagedEntry::Delete);
                        removed.push(s);
                        matched = true;
                    }
                }
                Some(_) => {
                    staged.insert(clean.to_string(), StagedEntry::Delete);
                    removed.push(clean.to_string());
                    matched = true;
                }
                None => {}
            }
            // Also remove newly staged (uncommitted) entries matching `clean`.
            let prefix = format!("{clean}/");
            let staged_new: Vec<String> = staged
                .keys()
                .filter(|k| (*k == clean || k.starts_with(&prefix)) && !removed.contains(*k))
                .cloned()
                .collect();
            for k in staged_new {
                if store.lookup_path_shallow(&view.root, k.as_bytes())?.is_none() {
                    staged.remove(&k);
                    removed.push(k);
                    matched = true;
                }
            }
            if !matched {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("pathspec '{clean}' did not match any files"),
                ));
            }
        }
        self.persist_index_update(&mut index, staged)?;
        Ok(removed)
    }

    /// Builds an immutable `Snapshot` strictly from `HEAD` patched with `self.staged` content blobs,
    /// leaving any newer unstaged edits in `upper/` completely untouched.
    pub fn snapshot_staged_in_tx(
        &self,
        ctx: &ReadCtx<'_>,
        meta_store: &MetaStore,
        label: Option<String>,
    ) -> io::Result<Snapshot> {
        let snap = self.build_snapshot_staged_in_tx(ctx, label)?;
        ctx.store.sync_slab()?;
        meta_store.put_snapshot(snap)
    }

    /// Builds a staged `Snapshot` in-memory/slab without syncing the slab or publishing to `MetaStore` yet,
    /// so `op_ws_commit` can coalesce blob/tree/commit slab fsync and snapshot+change metadata fsync.
    pub fn build_snapshot_staged_in_tx(&self, ctx: &ReadCtx<'_>, label: Option<String>) -> io::Result<Snapshot> {
        self.check_writeback(false)?;
        let _gate = self.gate.read().unwrap();
        let view = self.view.read().unwrap();
        #[cfg(unix)]
        self.check_upper_dir(&view, b"")?;
        let base_commit = view.base;
        let base_tree = view.root;
        let store = ctx.store;
        let staged = self.staged.read().unwrap();

        let mut changes = Vec::new();
        let mut patches = Vec::new();
        for (rel, se) in staged.iter() {
            let pb = rel.as_bytes();
            let base_e = store.lookup_path_shallow(&base_tree, pb)?;
            match se {
                StagedEntry::Intent { .. } | StagedEntry::Delete => {
                    if base_e.is_some() {
                        changes.push(SnapshotDelta::Delete { path: rel.clone() });
                        patches.push(TreePatch::Delete { path: pb.to_vec() });
                    }
                }
                StagedEntry::Set {
                    oid,
                    size,
                    executable,
                    symlink,
                } => {
                    // A stale index must never publish a tree with a dangling blob.
                    let header = store.object_header(oid).map_err(|e| {
                        io::Error::new(e.kind(), format!("cannot read staged blob {oid} for {rel}: {e}"))
                    })?;
                    if header != (crate::oid::ObjKind::Blob, *size) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid staged blob {oid} for {rel}: expected {size} bytes, got {header:?}"),
                        ));
                    }
                    let kind = se.kind().unwrap_or(EntryKind::File);
                    if base_e.as_ref().is_some_and(|b| b.kind == kind && b.oid == *oid) {
                        continue;
                    }
                    changes.push(SnapshotDelta::Set {
                        path: rel.clone(),
                        executable: *executable,
                        symlink: *symlink,
                        oid: *oid,
                        size: *size,
                    });
                    patches.push(TreePatch::Set {
                        path: pb.to_vec(),
                        kind,
                        oid: *oid,
                        size: *size,
                    });
                }
            }
        }
        let tree_oid = if patches.is_empty() {
            base_tree
        } else {
            store.patch_tree(base_tree, &patches)?
        };
        let mut snap = Snapshot {
            id: String::new(),
            base_commit,
            base_tree,
            tree_oid: Some(tree_oid),
            changes,
            workspace: self.name.clone(),
            label,
            created_at: now_unix(),
        };
        MetaStore::assign_snapshot_id(&mut snap);
        Ok(snap)
    }

    /// Creates an immutable CitC-style `Snapshot` from the workspace's O(changed) overlay.
    /// Acquires `gate.write()` so concurrent FUSE edits cannot produce a torn snapshot, and pins
    /// newly written blobs via `store.begin_write_tx()` until `meta_store.put_snapshot()` publishes.
    pub fn snapshot(
        &self,
        ctx: &ReadCtx<'_>,
        meta_store: &MetaStore,
        label: Option<String>,
        compute_tree: bool,
    ) -> io::Result<Snapshot> {
        let _tx = ctx.store.begin_write_tx();
        self.snapshot_filtered_in_tx(ctx, meta_store, label, compute_tree, None, true)
    }

    /// Like [`Self::snapshot`], when the caller already holds an active `store.begin_write_tx()`.
    /// Supports optional `path_filter` (for partial / staged-only commits) and submodule safety checks.
    pub fn snapshot_filtered_in_tx(
        &self,
        ctx: &ReadCtx<'_>,
        meta_store: &MetaStore,
        label: Option<String>,
        compute_tree: bool,
        path_filter: Option<&[String]>,
        ignore_submodules: bool,
    ) -> io::Result<Snapshot> {
        let snap = self.build_snapshot_filtered_in_tx(
            ctx,
            label,
            compute_tree,
            path_filter.map(SnapshotPaths::Prefixes),
            ignore_submodules,
        )?;
        ctx.store.sync_slab()?;
        meta_store.put_snapshot(snap)
    }

    /// Builds a filtered workspace `Snapshot` without syncing the slab or writing `events.jsonl` yet.
    pub(crate) fn build_snapshot_filtered_in_tx(
        &self,
        ctx: &ReadCtx<'_>,
        label: Option<String>,
        compute_tree: bool,
        path_filter: Option<SnapshotPaths<'_>>,
        ignore_submodules: bool,
    ) -> io::Result<Snapshot> {
        self.check_writeback(false)?;
        let _gate = self.gate.write().unwrap();
        let view = self.view.read().unwrap();
        #[cfg(unix)]
        self.check_upper_dir(&view, b"")?;
        let base_commit = view.base;
        let base_tree = view.root;
        let store = ctx.store;

        if self.readonly {
            let mut snap = Snapshot {
                id: String::new(),
                base_commit,
                base_tree,
                tree_oid: Some(base_tree),
                changes: Vec::new(),
                workspace: self.name.clone(),
                label,
                created_at: now_unix(),
            };
            MetaStore::assign_snapshot_id(&mut snap);
            return Ok(snap);
        }

        // The Git shim already expanded the pathspecs to tracked leaves.
        // A replacement directory must never pull its untracked children
        // into the commit. Check the shape under the same gate as capture.
        // Stash can represent a parent deletion and tracked children together.
        if let Some(SnapshotPaths::CommitFiles(files)) = &path_filter {
            if let Some(path) = files.iter().find(|path| view.has_dir(path.as_bytes())) {
                return Err(io::Error::other(format!("cannot index directory '{path}' as a file")));
            }
        }
        let matches_filter = |rel: &str| match &path_filter {
            None => true,
            Some(SnapshotPaths::CommitFiles(files) | SnapshotPaths::TrackedChanges(files)) => files.contains(rel),
            Some(SnapshotPaths::Prefixes(filters)) => filters.iter().any(|f| {
                let c = f.trim_matches('/');
                c.is_empty() || c == "." || rel == c || rel.starts_with(&format!("{c}/"))
            }),
        };

        let ig = IgnoreRules::load_view(store, &view, Some(&self.upper_dir))?;
        let lfs_rules = if matches_filter(".gitattributes") {
            self.worktree_lfs_rules(ctx, &view, ig.path_case())?
        } else {
            ctx.lfs
                .rules_for_tree_with_case(store, &base_tree, Some(ig.path_case()))?
        };
        let mut delta_map: BTreeMap<String, SnapshotDelta> = BTreeMap::new();
        let mut patches: Vec<TreePatch> = Vec::new();
        let mut dirty_submodules: BTreeSet<String> = BTreeSet::new();

        // Collect deletions.
        for wp in view.whites() {
            if let Some((mod_path, mod_commit)) = ctx.submodules.find_enclosing_module(store, &base_tree, &wp)? {
                if wp.len() > mod_path.len() {
                    if !ignore_submodules {
                        let sub_rel = &wp[mod_path.len() + 1..];
                        if let Some((sub_id, sub_tree)) =
                            ctx.submodules.resolve_module_tree(store, &base_tree, 0, &mod_path, mod_commit)?
                        {
                            if ctx
                                .submodules
                                .store(sub_id)
                                .is_some_and(|s| {
                                    s.lookup_path_shallow(&sub_tree, sub_rel)
                                        .ok()
                                        .flatten()
                                        .is_some()
                                })
                            {
                                let mp = checked_path(&mod_path)?;
                                if matches_filter(&mp) {
                                    dirty_submodules.insert(mp);
                                }
                            }
                        }
                    }
                    continue;
                }
            }
            let Some(base_e) = store.lookup_path_shallow(&base_tree, &wp)? else {
                continue;
            };
            if base_e.kind == EntryKind::Dir {
                let mut sub = Vec::new();
                store.list_files_shallow(&base_e.oid, &wp, &mut sub)?;
                for (fp, _) in sub {
                    let s = checked_path(&fp)?;
                    if matches_filter(&s) {
                        delta_map.insert(s.clone(), SnapshotDelta::Delete { path: s });
                    }
                }
            } else {
                let s = checked_path(&wp)?;
                if matches_filter(&s) {
                    delta_map.insert(s.clone(), SnapshotDelta::Delete { path: s });
                }
            }
        }

        // Freeze ordinary file contents under the gate, then hash and encode
        // outside it. Bound the extra memory even for very large overlays.
        let mut frozen = Vec::new();
        let mut remaining = 32u64 << 20;
        // Collect modified/added files (including tracked symlinks & LFS objects) from upper.
        for (up_path, is_dir) in view.uppers() {
            if is_dir {
                continue;
            }
            let rel = checked_path(&up_path)?;
            if let Some((mod_path, mod_commit)) = ctx.submodules.find_enclosing_module(store, &base_tree, &up_path)? {
                if up_path.len() > mod_path.len() {
                    if !ignore_submodules {
                        let (real, _hold, meta) = self.inspect_upper(&up_path)?;
                        {
                            let sub_rel = &up_path[mod_path.len() + 1..];
                            if let Some((sub_id, sub_tree)) =
                                ctx.submodules.resolve_module_tree(store, &base_tree, 0, &mod_path, mod_commit)?
                            {
                                if let Some(sub_store) = ctx.submodules.store(sub_id) {
                                    if let Some(mut sub_e) =
                                        sub_store.lookup_path_shallow(&sub_tree, sub_rel)?
                                    {
                                        resolve_entry_size(&sub_store, &mut sub_e)?;
                                        if !same_blob_content(
                                            &sub_store, &real, &meta, sub_e.kind, &sub_e.oid, sub_e.size,
                                        )? {
                                            let mp = checked_path(&mod_path)?;
                                            if matches_filter(&mp) {
                                                dirty_submodules.insert(mp);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Never patch files inside a 160000 submodule directory into the parent repo tree!
                    continue;
                }
            }
            if !matches_filter(&rel) {
                continue;
            }
            let (real, _hold, meta) = self.inspect_upper(&up_path)?;
            let mut base_entry = store.lookup_path_shallow(&base_tree, &up_path)?;
            if let Some(entry) = base_entry.as_mut() {
                resolve_entry_size(store, entry)?;
            }
            let tracked = base_entry.is_some();
            if !tracked && ig.is_ignored(&rel, false) && !self.staged.read().unwrap().contains_key(&rel) {
                continue;
            }
            if meta.file_type().is_symlink() {
                if let Some(base_e) = &base_entry {
                    if same_blob_content(store, &real, &meta, base_e.kind, &base_e.oid, base_e.size)? {
                        delta_map.remove(&rel);
                        continue;
                    }
                }
                let target = fs::read_link(&real)?;
                let tb_cow = crate::sys::os_str_to_bytes(target.as_os_str());
                let target_bytes = tb_cow.as_ref();
                let blob_oid = store.write_blob(target_bytes)?;
                let size = target_bytes.len() as u64;
                delta_map.insert(
                    rel.clone(),
                    SnapshotDelta::Set {
                        path: rel,
                        executable: false,
                        symlink: true,
                        oid: blob_oid,
                        size,
                    },
                );
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let executable = crate::sys::is_executable(&meta);
            let is_lfs = lfs_rules.matches(&up_path);
            let attributes = up_path.ends_with(b"/.gitattributes") || up_path == b".gitattributes";
            let defer = !is_lfs && !attributes && frozen.len() < 4096 && meta.len() <= remaining;
            if let Some(base_e) = base_entry.as_ref().filter(|_| !defer) {
                if same_blob_content_with_lfs(
                    store,
                    &real,
                    &meta,
                    base_e.kind,
                    &base_e.oid,
                    base_e.size,
                    is_lfs,
                )? {
                    delta_map.remove(&rel);
                    continue;
                }
            }
            let (blob_oid, size) = if is_lfs {
                let ptr = ctx.lfs.store_file(&real)?;
                let ptr_bytes = lfs::format_pointer(&ptr.sha256, ptr.size);
                let oid = store.write_blob(&ptr_bytes)?;
                (oid, ptr_bytes.len() as u64)
            } else {
                let mut f = crate::sys::open_read_nofollow(&real)?;
                if !f.metadata()?.file_type().is_file() {
                    continue;
                }
                let mut bytes = Vec::with_capacity(meta.len() as usize);
                f.read_to_end(&mut bytes)?;
                if defer {
                    remaining = remaining.saturating_sub(bytes.len() as u64);
                    frozen.push((rel, executable, base_entry, bytes));
                    continue;
                }
                if attributes {
                    let violations = admission::check_attributes_bytes(&rel, &bytes);
                    if !violations.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("admission rejected: {}: {}", violations[0].path, violations[0].reason),
                        ));
                    }
                }
                let oid = store.write_blob_with_base(&bytes, base_entry.as_ref().map(|entry| &entry.oid))?;
                (oid, bytes.len() as u64)
            };
            delta_map.insert(
                rel.clone(),
                SnapshotDelta::Set {
                    path: rel,
                    executable,
                    symlink: false,
                    oid: blob_oid,
                    size,
                },
            );
        }

        if !dirty_submodules.is_empty() {
            let list: Vec<String> = dirty_submodules.into_iter().collect();
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "read-only submodule(s) have modified tracked files: {} (revert them, commit inside the submodule repo, or pass --ignore-submodules / specific parent paths)",
                    list.join(", ")
                ),
            ));
        }

        drop(view);
        drop(_gate);
        for (path, executable, base, bytes) in frozen {
            let oid = store.write_blob_with_base(&bytes, base.as_ref().map(|entry| &entry.oid))?;
            let kind = if executable { EntryKind::Exec } else { EntryKind::File };
            if base.is_some_and(|entry| entry.oid == oid && entry.kind == kind) {
                delta_map.remove(&path);
                continue;
            }
            delta_map.insert(
                path.clone(),
                SnapshotDelta::Set {
                    path,
                    executable,
                    symlink: false,
                    oid,
                    size: bytes.len() as u64,
                },
            );
        }
        let changes: Vec<SnapshotDelta> = delta_map.into_values().collect();
        let tree_oid = if compute_tree {
            for d in &changes {
                match d {
                    SnapshotDelta::Set {
                        path,
                        executable,
                        symlink,
                        oid,
                        size,
                    } => patches.push(TreePatch::Set {
                        path: path.as_bytes().to_vec(),
                        kind: if *symlink {
                            EntryKind::Link
                        } else if *executable {
                            EntryKind::Exec
                        } else {
                            EntryKind::File
                        },
                        oid: *oid,
                        size: *size,
                    }),
                    SnapshotDelta::Delete { path } => patches.push(TreePatch::Delete {
                        path: path.as_bytes().to_vec(),
                    }),
                }
            }
            Some(store.patch_tree(base_tree, &patches)?)
        } else {
            None
        };

        let mut snap = Snapshot {
            id: String::new(),
            base_commit,
            base_tree,
            tree_oid,
            changes,
            workspace: self.name.clone(),
            label,
            created_at: now_unix(),
        };
        MetaStore::assign_snapshot_id(&mut snap);
        Ok(snap)
    }
}

pub fn same_blob_content(
    store: &ObjectStore,
    real: &Path,
    meta: &fs::Metadata,
    kind: EntryKind,
    oid: &Oid,
    size: u64,
) -> io::Result<bool> {
    same_blob_content_with_lfs(store, real, meta, kind, oid, size, false)
}

fn resolve_entry_size(store: &ObjectStore, entry: &mut TreeEntry) -> io::Result<()> {
    if !entry.kind.is_dir() && entry.size == u64::MAX {
        entry.size = store.object_size(&entry.oid)?;
    }
    Ok(())
}

pub fn same_blob_content_with_lfs(
    store: &ObjectStore,
    real: &Path,
    meta: &fs::Metadata,
    kind: EntryKind,
    oid: &Oid,
    size: u64,
    is_lfs: bool,
) -> io::Result<bool> {
    if kind == EntryKind::Link {
        if !meta.file_type().is_symlink() {
            return Ok(false);
        }
        let target = fs::read_link(real)?;
        let tb_cow = crate::sys::os_str_to_bytes(target.as_os_str());
        let tb = tb_cow.as_ref();
        if tb.len() as u64 != size {
            return Ok(false);
        }
        let mut hash = Sha1::new();
        hash.update(format!("blob {}\0", tb.len()).as_bytes());
        hash.update(tb);
        return Ok(hash.finalize()[..] == oid.as_bytes()[..]);
    }
    if !matches!(kind, EntryKind::File | EntryKind::Exec) || !meta.is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        let exec = crate::sys::is_executable(meta);
        if exec != (kind == EntryKind::Exec) {
            return Ok(false);
        }
    }
    if is_lfs && (64..=1024).contains(&size) {
        if let Ok(raw) = store.blob(oid) {
            if let Some(ptr) = lfs::parse_pointer(&raw) {
                if meta.len() != ptr.size {
                    return Ok(false);
                }
                let (actual_sha, _) = lfs::sha256_file(real)?;
                return Ok(actual_sha == ptr.sha256);
            }
        }
    }
    if meta.len() != size {
        return Ok(false);
    }
    let mut hash = Sha1::new();
    hash.update(format!("blob {}\0", meta.len()).as_bytes());
    let mut f = crate::sys::open_read_nofollow(real)?;
    if !f.metadata()?.file_type().is_file() {
        return Ok(false);
    }
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize()[..] == oid.as_bytes()[..])
}

/// Materializes an immutable tree into `dest` in parallel (for remote HFAI / hermetic builds),
/// expanding initialized submodules and local LFS objects transparently when present.
pub fn materialize_tree_with_ctx(
    ctx: &ReadCtx<'_>,
    root_tree: &Oid,
    dest: &Path,
    threads: usize,
) -> io::Result<usize> {
    materialize_tree_rec(ctx, 0, root_tree, dest, threads)
}

fn materialize_tree_rec(
    ctx: &ReadCtx<'_>,
    store_id: u16,
    root_tree: &Oid,
    dest: &Path,
    threads: usize,
) -> io::Result<usize> {
    fs::create_dir_all(dest)?;
    let sub_arc = if store_id == 0 {
        None
    } else {
        ctx.submodules.store(store_id)
    };
    let store: &ObjectStore = sub_arc.as_deref().unwrap_or(ctx.store);
    let mut files = Vec::new();
    store.list_files(root_tree, b"", &mut files)?;

    let mut dirs: HashSet<Vec<u8>> = HashSet::new();
    let mut modules: Vec<(Vec<u8>, Oid)> = Vec::new();
    for (path, entry) in &files {
        let parent = split(path).0;
        if !parent.is_empty() {
            dirs.insert(parent.to_vec());
        }
        if entry.kind == EntryKind::Module {
            modules.push((path.clone(), entry.oid));
        }
    }
    for d in &dirs {
        let dir_path = crate::sys::join_git_rel(dest, d);
        fs::create_dir_all(crate::sys::verbatim_path(&dir_path))?;
    }

    let lfs_rules = if store_id == 0 {
        ctx.lfs.rules_for_tree(store, root_tree)?
    } else {
        Arc::new(lfs::LfsRules::empty())
    };
    let lfs_active = lfs_rules.is_active();

    let workers = threads.clamp(1, 32).min(files.len().max(1));
    let chunk = files.len().div_ceil(workers).max(1);
    let results: Vec<io::Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = files
            .chunks(chunk)
            .map(|part| {
                let lfs_rules_ref = &lfs_rules;
                scope.spawn(move || {
                    for (path, entry) in part {
                        let out = crate::sys::join_git_rel(dest, path);
                        if entry.kind == EntryKind::Module {
                            make_dir(&crate::sys::verbatim_path(&out), true)?;
                            continue;
                        }
                        if entry.kind == EntryKind::Link {
                            let data = store.blob(&entry.oid)?;
                            let target = PathBuf::from(crate::sys::bytes_to_os_string(&data));
                            crate::sys::create_symlink(&target, &out, false)?;
                            continue;
                        }
                        let mode = if entry.kind == EntryKind::Exec { 0o755 } else { 0o644 };
                        if lfs_active && lfs_rules_ref.matches(path) {
                            if let Some(ptr) = ctx.lfs.resolve_pointer(store, root_tree, path, &entry.oid, entry.size) {
                                if let Some(src_path) = ctx.lfs.object_path(&ptr.sha256) {
                                    let mut src = File::open(src_path)?;
                                    let mut f = crate::sys::create_file_with_mode(&out, mode)?;
                                    io::copy(&mut src, &mut f)?;
                                    drop(f);
                                    crate::sys::set_permissions_mode(&out, mode)?;
                                    continue;
                                }
                            }
                        }
                        let data = store.blob(&entry.oid)?;
                        let mut f = crate::sys::create_file_with_mode(&out, mode)?;
                        f.write_all(&data)?;
                        drop(f);
                        crate::sys::set_permissions_mode(&out, mode)?;
                    }
                    Ok(())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err(io::Error::other("materialize worker panicked"))))
            .collect()
    });
    for r in results {
        r?;
    }

    let mut total = files.len();
    for (mod_path, mod_commit) in modules {
        if let Some((child_id, child_tree)) =
            ctx.submodules.resolve_module_tree(ctx.store, root_tree, store_id, &mod_path, mod_commit)?
        {
            let sub_dest = crate::sys::join_git_rel(dest, &mod_path);
            total += materialize_tree_rec(ctx, child_id, &child_tree, &sub_dest, threads)?;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::ObjKind;

    #[test]
    fn nodes_drop_releases_paths_and_non_natural_key_survives_release() {
        let paths = Arc::new(Paths::default());
        {
            let mut n1 = Nodes::new(1, paths.clone());
            let id_a = n1.enter(b"src/alpha.rs");
            // Orphan the natural key for `src/alpha.rs`, then re-insert `src/alpha.rs` so linear probing assigns a non-natural key!
            n1.set_orphan(id_a, Orphan::Blob(Low::main(EntryKind::File, Oid::ZERO, 0)));
            let id_a2 = n1.enter(b"src/alpha.rs");
            assert_ne!(id_a, id_a2);
            assert_eq!(n1.peek(b"src/alpha.rs"), Some(id_a2));
            // Forgetting the earlier orphaned natural key releases its Paths slot; peek must STILL find `id_a2` via `by_path`!
            assert!(n1.forget(id_a, 1).is_some());
            assert_eq!(n1.peek(b"src/alpha.rs"), Some(id_a2));
            assert_eq!(n1.at(id_a2).unwrap().0, b"src/alpha.rs");
        }
        // Dropping `Nodes` must release every remaining path ref in `Paths` (0 leaked entries).
        assert_eq!(paths.len(), 0);
    }

    #[test]
    fn shallow_lookup_and_listing_do_not_resolve_file_sizes() {
        let tmp = std::env::temp_dir().join(format!("giv-shallow-view-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();
        let missing_blob = Oid::from_bytes(&[0x33; 20]).unwrap();
        let dir_tree = Tree::from_entries(vec![TreeEntry {
            name: b"file.txt".to_vec().into_boxed_slice(),
            kind: EntryKind::File,
            oid: missing_blob,
            size: 0,
        }]);
        let dir_oid = store.put_object(ObjKind::Tree, &dir_tree.encode_git()).unwrap();
        let root_tree = Tree::from_entries(vec![TreeEntry {
            name: b"dir".to_vec().into_boxed_slice(),
            kind: EntryKind::Dir,
            oid: dir_oid,
            size: 0,
        }]);
        let root_oid = store.put_object(ObjKind::Tree, &root_tree.encode_git()).unwrap();
        let view = View::new(Oid::ZERO, root_oid, 0);
        let submodules = SubmoduleRegistry::empty();
        let lfs = LfsStore::open(None, None);
        let ctx = ReadCtx {
            store: &store,
            submodules: &submodules,
            lfs: &lfs,
        };

        let dir_found = view.find_shallow(&ctx, b"dir").unwrap().unwrap();
        let listing = view.list_shallow(&ctx, b"dir", &dir_found).unwrap().unwrap();
        assert_eq!(listing.len(), 1);
        let file_found = view.find_shallow(&ctx, b"dir/file.txt").unwrap().unwrap();
        assert!(matches!(
            file_found,
            Found::Lower(Low { size: u64::MAX, .. })
        ));

        assert!(view.find(&ctx, b"dir/file.txt").is_err());
        assert!(view.list(&ctx, b"dir", &dir_found).is_err());

        drop(view);
        drop(store);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn sparse_spec_filters_files_and_keeps_ancestor_dirs() {
        let sp = SparseSpec {
            include: vec!["packages/giv/".into(), "docs/readme.md".into()],
            exclude: vec!["packages/giv/tests".into()],
        }
        .normalized();
        assert!(sp.is_active());
        assert!(sp.allows_path(b"packages", true));
        assert!(!sp.allows_path(b"packages", false));
        assert!(sp.allows_path(b"packages/giv", true));
        assert!(sp.allows_path(b"packages/giv/src/fs.rs", false));
        assert!(!sp.allows_path(b"packages/giv/tests", true));
        assert!(!sp.allows_path(b"packages/giv/tests/smoke.sh", false));
        assert!(!sp.allows_path(b"packages/other", true));
        assert!(sp.allows_path(b"docs", true));
        assert!(sp.allows_path(b"docs/readme.md", false));
        assert!(!sp.allows_path(b"docs/other.md", false));
    }

    #[test]
    fn nodes_hard_link_aliases_preserve_survivor_on_unlink() {
        let paths = Arc::new(Paths::default());
        {
            let mut n = Nodes::new(1, paths.clone());
            let id = n.enter(b"a.txt");
            assert!(n.link_path(id, b"b.txt").is_some());
            assert_eq!(n.peek(b"a.txt"), Some(id));
            assert_eq!(n.peek(b"b.txt"), Some(id));
            assert!(n.unlink_alias(b"a.txt"));
            assert_eq!(n.peek(b"a.txt"), None);
            assert_eq!(n.peek(b"b.txt"), Some(id));
            assert_eq!(n.at(id).unwrap().0, b"b.txt");
            assert!(!n.unlink_alias(b"b.txt"));
        }
        assert_eq!(paths.len(), 0);
    }

    #[test]
    fn nodes_hard_link_rename_updates_aliases_and_exchange_swaps_paths() {
        let paths = Arc::new(Paths::default());
        {
            let mut n = Nodes::new(1, paths.clone());
            let id = n.enter(b"a.txt");
            assert!(n.link_path(id, b"b.txt").is_some());
            // Renaming one hardlink alias must update the alias table so the sibling stays intact.
            n.rename(b"a.txt", b"c.txt");
            assert_eq!(n.peek(b"a.txt"), None);
            assert_eq!(n.peek(b"b.txt"), Some(id));
            assert_eq!(n.peek(b"c.txt"), Some(id));
            // Unlinking the renamed alias leaves `b.txt` alive as primary path.
            assert!(n.unlink_alias(b"c.txt"));
            assert_eq!(n.peek(b"c.txt"), None);
            assert_eq!(n.peek(b"b.txt"), Some(id));
            assert_eq!(n.at(id).unwrap().0, b"b.txt");

            // RENAME_EXCHANGE between two distinct nodes swaps both path mappings cleanly.
            let id2 = n.enter(b"other.txt");
            assert_ne!(id, id2);
            n.exchange(b"b.txt", false, b"other.txt", false);
            assert_eq!(n.peek(b"b.txt"), Some(id2));
            assert_eq!(n.peek(b"other.txt"), Some(id));
            assert_eq!(n.at(id).unwrap().0, b"other.txt");
            assert_eq!(n.at(id2).unwrap().0, b"b.txt");
        }
        assert_eq!(paths.len(), 0);
    }
}
