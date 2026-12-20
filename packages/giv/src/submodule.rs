//! Read-only Git submodule mount-through registry.
//!
//! Zero-overhead on repositories without `.gitmodules`: a single root-tree lookup for
//! `.gitmodules` caches an empty module list per `root_tree`, so agent hot paths pay zero
//! extra disk I/O or tree traversal.
//!
//! For repositories with submodules (such as `3fs-vnext`), resolves `160000` gitlink entries
//! against `<base_git>/modules/<name>` or `<worktree>/<path>/.git` (read-only, via `pread`),
//! caching `(store_id, commit_oid) -> tree_oid` in memory.

#![cfg_attr(not(unix), allow(dead_code))]

use crate::oid::Oid;
use crate::store::{EntryKind, ObjectStore};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmoduleSpec {
    pub name: String,
    pub path: String,
    pub url: Option<String>,
}

/// Parses a Git `.gitmodules` file into submodule `(name, path, url)` records.
pub fn parse_gitmodules(data: &[u8]) -> Vec<SubmoduleSpec> {
    let text = String::from_utf8_lossy(data);
    let mut specs = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_path: Option<String> = None;
    let mut cur_url: Option<String> = None;

    let flush = |specs: &mut Vec<SubmoduleSpec>,
                 name: &mut Option<String>,
                 path: &mut Option<String>,
                 url: &mut Option<String>| {
        if let (Some(n), Some(p)) = (name.take(), path.take()) {
            let trimmed = p.trim_matches('/').to_string();
            if !trimmed.is_empty() {
                specs.push(SubmoduleSpec {
                    name: n,
                    path: trimmed,
                    url: url.take(),
                });
                return;
            }
        }
        *url = None;
    };

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush(&mut specs, &mut cur_name, &mut cur_path, &mut cur_url);
            let inner = line[1..line.len() - 1].trim();
            if let Some(rest) = inner.strip_prefix("submodule") {
                let rest = rest.trim();
                if let Some(quoted) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                    cur_name = Some(quoted.replace("\\\"", "\"").replace("\\\\", "\\"));
                } else if !rest.is_empty() {
                    cur_name = Some(rest.to_string());
                }
            }
            continue;
        }
        if cur_name.is_none() {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').to_string();
            match key.as_str() {
                "path" => cur_path = Some(val),
                "url" => cur_url = Some(val),
                _ => {}
            }
        }
    }
    flush(&mut specs, &mut cur_name, &mut cur_path, &mut cur_url);
    specs
}

/// Resolves `(common_git_dir, worktree_root)` from a Git repo path (working tree, linked worktree, or bare dir).
pub fn resolve_git_dirs(git_path: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let dotgit = git_path.join(".git");
    if dotgit.is_dir() {
        let common = resolve_commondir(&dotgit);
        return (Some(common), Some(git_path.to_path_buf()));
    }
    if dotgit.is_file() {
        if let Some(actual) = parse_gitdir_file(&dotgit, git_path) {
            let common = resolve_commondir(&actual);
            return (Some(common), Some(git_path.to_path_buf()));
        }
    }
    if git_path.join("HEAD").is_file() {
        let common = resolve_commondir(git_path);
        let parent_wt = if git_path.file_name().and_then(|s| s.to_str()) == Some(".git") {
            git_path.parent().map(Path::to_path_buf)
        } else {
            None
        };
        return (Some(common), parent_wt);
    }
    (None, None)
}

fn parse_gitdir_file(file: &Path, base: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(file).ok()?;
    let line = text.lines().next()?.trim();
    let target = line.strip_prefix("gitdir:")?.trim();
    let p = Path::new(target);
    let resolved = if p.is_absolute() { p.to_path_buf() } else { base.join(p) };
    Some(fs::canonicalize(&resolved).unwrap_or(resolved))
}

fn resolve_commondir(git_dir: &Path) -> PathBuf {
    let cd = git_dir.join("commondir");
    if let Ok(text) = fs::read_to_string(&cd) {
        let target = text.trim();
        if !target.is_empty() {
            let p = Path::new(target);
            let resolved = if p.is_absolute() { p.to_path_buf() } else { git_dir.join(p) };
            return fs::canonicalize(&resolved).unwrap_or(resolved);
        }
    }
    git_dir.to_path_buf()
}

struct SubStoreEntry {
    git_dir: PathBuf,
    store: Arc<ObjectStore>,
}

#[derive(Default)]
struct RegistryState {
    /// Indexed by `store_id - 1` (`store_id == 0` is always the main repository store).
    stores: Vec<SubStoreEntry>,
    /// Keyed by `(parent_store_id, rel_module_path)` -> `Some(store_id)` or negative cache `None`.
    by_path: HashMap<(u16, Vec<u8>), Option<u16>>,
    /// Maps `(store_id, commit_oid)` -> `root_tree_oid`.
    commit_trees: HashMap<(u16, Oid), Oid>,
    /// Cached `.gitmodules` map per `(store_id, root_tree)` -> `rel_path -> submodule_name`.
    gitmodules: HashMap<(u16, Oid), Arc<HashMap<Vec<u8>, String>>>,
    /// Cached `(rel_module_path, commit_oid)` entries for a main `root_tree`.
    /// Empty vec for repos without `.gitmodules` (O(1) fast path!).
    tree_modules: HashMap<Oid, Arc<Vec<(Vec<u8>, Oid)>>>,
}

/// Thread-safe read-only registry of submodule `ObjectStore`s shared across all workspaces on a `givd`.
pub struct SubmoduleRegistry {
    repo_dir: Option<PathBuf>,
    common_git_dir: Option<PathBuf>,
    worktree_root: Option<PathBuf>,
    state: RwLock<RegistryState>,
}

impl SubmoduleRegistry {
    pub fn empty() -> Self {
        Self {
            repo_dir: None,
            common_git_dir: None,
            worktree_root: None,
            state: RwLock::new(RegistryState::default()),
        }
    }

    pub fn open(repo_dir: Option<&Path>, base_git_dir: Option<&Path>) -> Self {
        let (common_git_dir, worktree_root) = match base_git_dir {
            Some(p) => resolve_git_dirs(p),
            None => (None, None),
        };
        Self {
            repo_dir: repo_dir.map(Path::to_path_buf),
            common_git_dir,
            worktree_root,
            state: RwLock::new(RegistryState::default()),
        }
    }

    pub fn loaded_count(&self) -> usize {
        self.state.read().unwrap().stores.len()
    }

    pub fn store(&self, store_id: u16) -> Option<Arc<ObjectStore>> {
        if store_id == 0 {
            return None;
        }
        let st = self.state.read().unwrap();
        st.stores.get((store_id - 1) as usize).map(|e| e.store.clone())
    }

    fn git_dir_for(&self, store_id: u16) -> Option<PathBuf> {
        if store_id == 0 {
            return self.common_git_dir.clone();
        }
        self.state
            .read()
            .unwrap()
            .stores
            .get((store_id - 1) as usize)
            .map(|e| e.git_dir.clone())
    }

    /// Returns the cached `rel_path -> submodule_name` table from `.gitmodules` in `(store_id, root_tree)`.
    /// Single `lookup_path(".gitmodules")` for repos without submodules -> returns empty map in O(1).
    fn gitmodules_map(
        &self,
        store: &ObjectStore,
        store_id: u16,
        root_tree: &Oid,
    ) -> io::Result<Arc<HashMap<Vec<u8>, String>>> {
        if let Some(cached) = self.state.read().unwrap().gitmodules.get(&(store_id, *root_tree)) {
            return Ok(cached.clone());
        }
        let mut map = HashMap::new();
        if let Some(entry) = store.lookup_path_shallow(root_tree, b".gitmodules")? {
            if matches!(entry.kind, EntryKind::File | EntryKind::Exec) {
                let bytes = store.blob(&entry.oid)?;
                for spec in parse_gitmodules(&bytes) {
                    map.insert(spec.path.into_bytes(), spec.name);
                }
            }
        }
        let arc = Arc::new(map);
        let mut st = self.state.write().unwrap();
        if st.gitmodules.len() > 4096 {
            st.gitmodules.clear();
        }
        st.gitmodules.insert((store_id, *root_tree), arc.clone());
        Ok(arc)
    }

    /// Returns all `(module_rel_path, commit_oid)` entries present in main `root_tree`.
    /// O(1) root lookup when `.gitmodules` is absent!
    pub fn module_paths_for_tree(
        &self,
        main_store: &ObjectStore,
        root_tree: &Oid,
    ) -> io::Result<Arc<Vec<(Vec<u8>, Oid)>>> {
        if let Some(cached) = self.state.read().unwrap().tree_modules.get(root_tree) {
            return Ok(cached.clone());
        }
        let gm = self.gitmodules_map(main_store, 0, root_tree)?;
        let mut list = Vec::new();
        if !gm.is_empty() {
            for mod_path in gm.keys() {
                if let Some(e) = main_store.lookup_path_shallow(root_tree, mod_path)? {
                    if e.kind == EntryKind::Module {
                        list.push((mod_path.clone(), e.oid));
                    }
                }
            }
            list.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let arc = Arc::new(list);
        let mut st = self.state.write().unwrap();
        if st.tree_modules.len() > 4096 {
            st.tree_modules.clear();
        }
        st.tree_modules.insert(*root_tree, arc.clone());
        Ok(arc)
    }

    /// If `path` is equal to or inside any submodule in `root_tree`, returns `Some((mod_path, mod_commit_oid))`.
    pub fn find_enclosing_module(
        &self,
        main_store: &ObjectStore,
        root_tree: &Oid,
        path: &[u8],
    ) -> io::Result<Option<(Vec<u8>, Oid)>> {
        let mods = self.module_paths_for_tree(main_store, root_tree)?;
        if mods.is_empty() {
            return Ok(None);
        }
        for (mp, oid) in mods.iter() {
            if path.len() >= mp.len()
                && path.starts_with(mp)
                && (path.len() == mp.len() || path[mp.len()] == b'/')
            {
                return Ok(Some((mp.clone(), *oid)));
            }
        }
        Ok(None)
    }

    fn locate_submodule_git_dir(&self, parent_store_id: u16, rel_path: &[u8], name_hint: Option<&str>) -> Option<PathBuf> {
        let rel_str = String::from_utf8_lossy(rel_path);
        let mut candidates: Vec<PathBuf> = Vec::new();

        if let Some(parent_git) = self.git_dir_for(parent_store_id) {
            if let Some(name) = name_hint {
                candidates.push(parent_git.join("modules").join(name));
            }
            candidates.push(parent_git.join("modules").join(rel_str.as_ref()));
        }
        if parent_store_id == 0 {
            if let Some(ref repo_dir) = self.repo_dir {
                if let Some(name) = name_hint {
                    candidates.push(repo_dir.join("submodules").join(name));
                }
                candidates.push(repo_dir.join("submodules").join(rel_str.as_ref()));
            }
            if let Some(ref wt) = self.worktree_root {
                let sub_wt = wt.join(rel_str.as_ref());
                let sub_dotgit = sub_wt.join(".git");
                if sub_dotgit.is_dir() {
                    candidates.push(sub_dotgit);
                } else if sub_dotgit.is_file() {
                    if let Some(actual) = parse_gitdir_file(&sub_dotgit, &sub_wt) {
                        candidates.push(actual);
                    }
                }
            }
        }

        for cand in candidates {
            if cand.join("HEAD").is_file() || cand.join("objects").is_dir() {
                return Some(fs::canonicalize(&cand).unwrap_or(cand));
            }
        }
        None
    }

    /// Resolves a `160000` gitlink entry `(parent_store_id, rel_path, commit_oid)` to `(sub_store_id, sub_root_tree)`.
    /// Returns `Ok(None)` cleanly if the submodule ODB is not initialized locally (falls back to empty dir).
    pub fn resolve_module_tree(
        &self,
        main_store: &ObjectStore,
        parent_root_tree: &Oid,
        parent_store_id: u16,
        rel_path: &[u8],
        commit_oid: Oid,
    ) -> io::Result<Option<(u16, Oid)>> {
        let key = (parent_store_id, rel_path.to_vec());
        let sub_id_opt = {
            let st = self.state.read().unwrap();
            st.by_path.get(&key).copied()
        };

        let sub_id = match sub_id_opt {
            Some(Some(id)) => id,
            Some(None) => return Ok(None),
            None => {
                let parent_store_arc = if parent_store_id == 0 {
                    None
                } else {
                    self.store(parent_store_id)
                };
                let parent_store: &ObjectStore = parent_store_arc.as_deref().unwrap_or(main_store);
                let gm = self.gitmodules_map(parent_store, parent_store_id, parent_root_tree)?;
                let name_hint = gm.get(rel_path).map(String::as_str);

                let loaded = self
                    .locate_submodule_git_dir(parent_store_id, rel_path, name_hint)
                    .and_then(|git_dir| match ObjectStore::open_git_readonly(&git_dir) {
                        Ok(s) => Some((git_dir, Arc::new(s))),
                        Err(e) => {
                            log::warn!(
                                "submodule `{}` at {} could not be opened: {e}",
                                String::from_utf8_lossy(rel_path),
                                git_dir.display()
                            );
                            None
                        }
                    });

                let mut st = self.state.write().unwrap();
                if let Some(existing) = st.by_path.get(&key).copied() {
                    match existing {
                        Some(id) => id,
                        None => return Ok(None),
                    }
                } else if let Some((git_dir, store)) = loaded {
                    if st.stores.len() >= (u16::MAX as usize - 1) {
                        st.by_path.insert(key, None);
                        return Ok(None);
                    }
                    let id = (st.stores.len() + 1) as u16;
                    st.stores.push(SubStoreEntry { git_dir, store });
                    st.by_path.insert(key, Some(id));
                    id
                } else {
                    st.by_path.insert(key, None);
                    return Ok(None);
                }
            }
        };

        if let Some(&tree_oid) = self.state.read().unwrap().commit_trees.get(&(sub_id, commit_oid)) {
            return Ok(Some((sub_id, tree_oid)));
        }
        let Some(sub_store) = self.store(sub_id) else {
            return Ok(None);
        };
        match sub_store.commit_tree(&commit_oid) {
            Ok(tree_oid) => {
                let mut st = self.state.write().unwrap();
                if st.commit_trees.len() > 8192 {
                    st.commit_trees.clear();
                }
                st.commit_trees.insert((sub_id, commit_oid), tree_oid);
                Ok(Some((sub_id, tree_oid)))
            }
            Err(e) => {
                log::warn!(
                    "submodule `{}` commit {} not found in local ODB: {e}",
                    String::from_utf8_lossy(rel_path),
                    commit_oid.short(12)
                );
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_gitmodules() {
        let raw = br#"
[submodule "third_party/folly"]
	path = third_party/folly
	url = https://gitlab.example.com/3fs/folly.git
[submodule "chunk"]
	path = src/storage/chunk_engine
	url = https://gitlab.example.com/3fs/chunk_engine.git
"#;
        let specs = parse_gitmodules(raw);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "third_party/folly");
        assert_eq!(specs[0].path, "third_party/folly");
        assert_eq!(specs[1].name, "chunk");
        assert_eq!(specs[1].path, "src/storage/chunk_engine");
    }
}
