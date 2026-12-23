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

#[derive(PartialEq, Eq, Hash)]
struct StoreKey {
    git_dir: PathBuf,
    // A repository can be replaced in place while its old commit trees are still cached.
    objects_id: (u64, u64),
}

impl StoreKey {
    fn locate(path: &Path) -> Option<Self> {
        let git_dir = fs::canonicalize(path).ok()?;
        let objects = fs::metadata(resolve_commondir(&git_dir).join("objects")).ok()?;
        Some(Self {
            git_dir,
            objects_id: crate::sys::file_identity(&objects),
        })
    }
}

struct SubStoreEntry {
    git_dir: PathBuf,
    store: Arc<ObjectStore>,
}

#[derive(Default)]
struct RegistryState {
    /// Indexed by `store_id - 1` (`store_id == 0` is always the main repository store).
    stores: Vec<SubStoreEntry>,
    /// Share only successfully opened stores. The same path can resolve differently in each parent tree.
    by_git_dir: HashMap<StoreKey, u16>,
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

    fn locate_submodule_git_dir(
        &self,
        parent_store_id: u16,
        rel_path: &[u8],
        name_hint: Option<&str>,
    ) -> Option<StoreKey> {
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
                return StoreKey::locate(&cand);
            }
        }
        None
    }

    fn open_store(&self, key: StoreKey, rel_path: &[u8]) -> Option<u16> {
        if let Some(&id) = self.state.read().unwrap().by_git_dir.get(&key) {
            return Some(id);
        }

        // Open outside the registry lock. Another workspace may have opened the same store meanwhile.
        let store = match ObjectStore::open_git_readonly(&key.git_dir) {
            Ok(store) => Arc::new(store),
            Err(e) => {
                log::warn!(
                    "submodule `{}` at {} could not be opened: {e}",
                    String::from_utf8_lossy(rel_path),
                    key.git_dir.display()
                );
                return None;
            }
        };
        if StoreKey::locate(&key.git_dir)? != key {
            return None;
        }
        let mut st = self.state.write().unwrap();
        if let Some(&id) = st.by_git_dir.get(&key) {
            return Some(id);
        }
        if st.stores.len() >= (u16::MAX as usize - 1) {
            return None;
        }
        let id = (st.stores.len() + 1) as u16;
        st.stores.push(SubStoreEntry {
            git_dir: key.git_dir.clone(),
            store,
        });
        st.by_git_dir.insert(key, id);
        Some(id)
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
        // The parent tree selects the module name. Even for that same tree, initialization or a
        // changed .git file can redirect the path, so resolve it before consulting any store cache.
        let parent = self.store(parent_store_id);
        let gm = self.gitmodules_map(
            parent.as_deref().unwrap_or(main_store),
            parent_store_id,
            parent_root_tree,
        )?;
        let name = gm.get(rel_path).map(String::as_str);
        let Some(key) = self.locate_submodule_git_dir(parent_store_id, rel_path, name) else {
            return Ok(None);
        };
        let Some(sub_id) = self.open_store(key, rel_path) else {
            return Ok(None);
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
    use crate::lfs::LfsStore;
    use crate::store::{Tree, TreeEntry};
    use crate::workspace::{Found, ReadCtx, View};
    use gix::objs::{Kind, Write};

    fn with_repo(test: &str, run: impl FnOnce(&Path, &ObjectStore)) {
        let dir = std::env::temp_dir().join(format!("giv-submodule-{test}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        gix::init(&dir).unwrap();
        let main = ObjectStore::open(&dir.join("slab"), None).unwrap();
        run(&dir, &main);
        drop(main);
        fs::remove_dir_all(dir).unwrap();
    }

    fn init_module(path: &Path, contents: &[u8]) -> Oid {
        fs::create_dir_all(path).unwrap();
        let repo = gix::init_bare(path).unwrap();
        let blob = repo.write_blob(contents).unwrap();
        let mut raw = b"100644 file\0".to_vec();
        raw.extend_from_slice(blob.as_bytes());
        let tree = repo.objects.write_buf(Kind::Tree, &raw).unwrap();
        let who = "Test <test@example.com> 1234567890 +0000";
        let commit = format!("tree {tree}\nauthor {who}\ncommitter {who}\n\nfixture\n");
        let id = repo.objects.write_buf(Kind::Commit, commit.as_bytes()).unwrap();
        Oid::from_bytes(id.as_bytes()).unwrap()
    }

    fn parent_tree(main: &ObjectStore, name: &str, commit: Oid) -> Oid {
        let config = format!("[submodule \"{name}\"]\n\tpath = lib\n");
        main.write_tree(Tree::from_entries(vec![
            TreeEntry {
                name: b".gitmodules".to_vec().into_boxed_slice(),
                kind: EntryKind::File,
                oid: main.write_blob(config.as_bytes()).unwrap(),
                size: config.len() as u64,
            },
            TreeEntry {
                name: b"lib".to_vec().into_boxed_slice(),
                kind: EntryKind::Module,
                oid: commit,
                size: 0,
            },
        ]))
        .unwrap()
    }

    fn read_module(main: &ObjectStore, registry: &SubmoduleRegistry, root: Oid, expected: &[u8]) -> u16 {
        let ctx = ReadCtx {
            store: main,
            submodules: registry,
            lfs: &LfsStore::open(None, None),
        };
        let view = View::new(Oid::ZERO, root, 0);
        let Some(Found::Lower(file)) = view.find(&ctx, b"lib/file").unwrap() else {
            panic!("missing lib/file under {root}");
        };
        assert_eq!(ctx.blob(file.store_id, &file.oid).unwrap().as_slice(), expected);
        file.store_id
    }

    #[test]
    fn same_path_follows_each_parent_tree_across_switches_and_reopen() {
        with_repo("switch", |dir, main| {
            let modules = dir.join(".git/modules");
            let a = parent_tree(main, "first", init_module(&modules.join("first"), b"A"));
            let b = parent_tree(main, "second", init_module(&modules.join("second"), b"B"));
            for (first, second) in [((a, b"A"), (b, b"B")), ((b, b"B"), (a, b"A"))] {
                let registry = SubmoduleRegistry::open(None, Some(dir));
                let id = read_module(main, &registry, first.0, first.1);
                assert_ne!(read_module(main, &registry, second.0, second.1), id);
                assert_eq!(read_module(main, &registry, first.0, first.1), id);
                assert_eq!(registry.loaded_count(), 2);
            }
        });
    }

    fn check_late_init(incomplete: bool) {
        with_repo(if incomplete { "incomplete" } else { "late" }, |dir, main| {
            let staged = dir.join("staged");
            let commit = init_module(&staged, b"late");
            let root = parent_tree(main, "late", commit);
            let registry = SubmoduleRegistry::open(None, Some(dir));
            let target = dir.join(".git/modules/late");
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            if incomplete {
                fs::create_dir_all(target.join("objects")).unwrap();
                fs::write(target.join("HEAD"), "invalid").unwrap();
                assert!(ObjectStore::open_git_readonly(&target).is_err());
            }
            assert_eq!(
                registry.resolve_module_tree(main, &root, 0, b"lib", commit).unwrap(),
                None
            );
            if incomplete {
                fs::remove_dir_all(&target).unwrap();
            }
            fs::rename(staged, target).unwrap();
            read_module(main, &registry, root, b"late");
            assert_eq!(registry.loaded_count(), 1);
        });
    }

    #[test]
    fn missing_module_can_be_initialized_later() {
        check_late_init(false);
    }

    #[test]
    fn failed_open_can_be_retried() {
        check_late_init(true);
    }

    #[test]
    fn replacing_the_repository_at_the_same_path_invalidates_cached_commits() {
        with_repo("replace", |dir, main| {
            let path = dir.join(".git/modules/first");
            let commit = init_module(&path, b"before");
            let root = parent_tree(main, "first", commit);
            let registry = SubmoduleRegistry::open(None, Some(dir));
            let id = read_module(main, &registry, root, b"before");
            fs::rename(&path, dir.join("old")).unwrap();
            let after = parent_tree(main, "first", init_module(&path, b"after"));
            assert_eq!(
                registry.resolve_module_tree(main, &root, 0, b"lib", commit).unwrap(),
                None
            );
            assert_ne!(read_module(main, &registry, after, b"after"), id);
        });
    }

    #[test]
    fn same_parent_and_commit_follow_current_gitdir() {
        with_repo("gitdir", |dir, main| {
            let commit = init_module(&dir.join("one"), b"shared");
            assert_eq!(init_module(&dir.join("two"), b"shared"), commit);
            let root = parent_tree(main, "module", commit);
            let registry = SubmoduleRegistry::open(None, Some(dir));
            fs::create_dir(dir.join("lib")).unwrap();
            let pointer = dir.join("lib/.git");
            fs::write(&pointer, "gitdir: ../one\n").unwrap();
            let id = read_module(main, &registry, root, b"shared");
            fs::write(&pointer, "gitdir: ../two\n").unwrap();
            assert_ne!(read_module(main, &registry, root, b"shared"), id);
            fs::remove_file(&pointer).unwrap();
            assert_eq!(
                registry.resolve_module_tree(main, &root, 0, b"lib", commit).unwrap(),
                None
            );
            fs::write(&pointer, "gitdir: ../one\n").unwrap();
            assert_eq!(read_module(main, &registry, root, b"shared"), id);
            assert_eq!(registry.loaded_count(), 2);
        });
    }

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
