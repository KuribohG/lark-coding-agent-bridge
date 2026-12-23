//! Transparent Git LFS object reader & writer (`filter=lfs` in `.gitattributes`).
//!
//! For ordinary reads, a single root `.gitattributes` check per
//! `root_tree` caches `LfsRules::empty()` (`is_active() == false`), so non-LFS repositories
//! never inspect blobs or hit disk for LFS.
//!
//! For LFS repositories (such as `3fs-vnext` with `*.parquet filter=lfs`):
//! - Reads stream directly via `pread` from `<repo>/lfs/objects` or `<base_git>/lfs/objects`
//!   without loading multi-hundred-MB files into the in-memory blob cache.
//! - Writes hash the file with SHA-256, store the payload atomically under `<repo>/lfs/objects`,
//!   and commit the canonical Git LFS v1 pointer blob into the Git tree.

use crate::oid::Oid;
use crate::store::{EntryKind, ObjectStore};
use crate::submodule::resolve_git_dirs;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const MAX_POINTER_BYTES: u64 = 1024;
const MIN_POINTER_BYTES: u64 = 64;
const OPEN_LFS_CACHE_CAP: usize = 64;

static LFS_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LfsPointer {
    pub sha256: String,
    pub size: u64,
}

#[derive(Default)]
pub struct LfsExport {
    pub copied: usize,
    pub required: Vec<LfsPointer>,
}

impl LfsPointer {
    pub fn verify_in(&self, common_dir: &Path) -> io::Result<()> {
        self.verify(&self.path_in(&common_dir.join("lfs/objects")))
    }

    fn path_in(&self, root: &Path) -> PathBuf {
        root.join(&self.sha256[..2]).join(&self.sha256[2..4]).join(&self.sha256)
    }

    fn verify(&self, path: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_file() || meta.len() != self.size || sha256_file(path)? != (self.sha256.clone(), self.size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "LFS payload size or SHA-256 mismatch for {} at {}",
                    self.sha256,
                    path.display()
                ),
            ));
        }
        Ok(())
    }

    fn install(&self, src: &Path, dst: &Path) -> io::Result<()> {
        let dir = dst.parent().expect("LFS object always has a parent directory");
        #[cfg(unix)]
        crate::transaction::ensure_dir(dir)?;
        #[cfg(not(unix))]
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(
            ".lfs-tmp-{}-{}",
            std::process::id(),
            LFS_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut output = File::create_new(&tmp)?;
        let result = (|| {
            io::copy(&mut File::open(src)?, &mut output)?;
            output.sync_all()?;
            self.verify(&tmp)?;
            fs::rename(&tmp, dst)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        #[cfg(unix)]
        crate::transaction::sync_dir(dir)?;
        Ok(())
    }
}

/// Accept the current and legacy Git LFS v1 headers, including CRLF pointers.
pub fn parse_pointer(data: &[u8]) -> Option<LfsPointer> {
    if (data.len() as u64) > MAX_POINTER_BYTES {
        return None;
    }
    let mut lines = std::str::from_utf8(data).ok()?.trim().lines();
    match lines.next()? {
        "version https://git-lfs.github.com/spec/v1" | "version https://hawser.github.com/spec/v1" => {}
        _ => return None,
    }
    let mut sha256: Option<String> = None;
    let mut size: Option<u64> = None;
    for line in lines {
        if let Some(rest) = line.strip_prefix("oid sha256:") {
            let hex = rest.trim();
            if sha256.is_some() || hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return None;
            }
            sha256 = Some(hex.to_string());
        } else if let Some(rest) = line.strip_prefix("size ") {
            if size.is_some() {
                return None;
            }
            size = Some(rest.trim().parse::<u64>().ok()?);
        } else if !line.is_empty() && !line.starts_with("ext-") {
            // A document containing an example followed by prose is an ordinary Git blob.
            return None;
        }
    }
    Some(LfsPointer {
        sha256: sha256?,
        size: size?,
    })
}

/// Formats a canonical Git LFS v1 pointer blob.
pub fn format_pointer(sha256: &str, size: u64) -> Vec<u8> {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{sha256}\nsize {size}\n").into_bytes()
}

#[derive(Clone, Copy, Debug)]
enum Assignment {
    Filter(bool),
    Macro(usize, bool),
}

/// Parsed `filter=lfs` rules from `.gitattributes`.
#[derive(Clone, Debug, Default)]
pub struct LfsRules {
    case: gix::glob::pattern::Case,
    patterns: Vec<(gix::glob::Pattern, Vec<Assignment>)>,
    macros: Vec<Vec<Assignment>>,
}

impl LfsRules {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_attributes_bytes(data: &[u8]) -> Self {
        use crate::admission::AttributeTarget;
        let lines: Vec<_> = crate::admission::attribute_lines(data).collect();
        // Definitions apply throughout the file, including to earlier rules.
        let mut ids = HashMap::new();
        for (_, target, _) in &lines {
            if let AttributeTarget::Macro(name) = target {
                let next = ids.len();
                ids.entry(name.clone()).or_insert(next);
            }
        }
        let mut rules = Self {
            case: Default::default(),
            patterns: vec![],
            macros: vec![vec![]; ids.len()],
        };
        for (_, target, attrs) in lines {
            let mut assignments = Vec::new();
            for token in attrs.split(u8::is_ascii_whitespace).filter(|t| !t.is_empty()) {
                let name = token
                    .strip_prefix(b"-")
                    .or_else(|| token.strip_prefix(b"!"))
                    .unwrap_or(token);
                let name = name.split(|b| *b == b'=').next().unwrap();
                if name == b"filter" {
                    assignments.push(Assignment::Filter(token == b"filter=lfs"));
                } else if let Some(&id) = ids.get(name) {
                    assignments.push(Assignment::Macro(id, token == name));
                }
            }
            match target {
                AttributeTarget::Macro(name) => rules.macros[ids[&name]] = assignments,
                AttributeTarget::Pattern(pattern) if !assignments.is_empty() => {
                    rules.patterns.push((pattern, assignments))
                }
                _ => {}
            }
        }
        rules
    }

    pub fn with_case(mut self, case: gix::glob::pattern::Case) -> Self {
        self.case = case;
        self
    }

    pub fn is_active(&self) -> bool {
        self.patterns
            .iter()
            .map(|(_, attrs)| attrs)
            .chain(&self.macros)
            .flatten()
            .any(|a| matches!(a, Assignment::Filter(true)))
    }

    pub fn matches(&self, rel_path: &[u8]) -> bool {
        let basename = rel_path.iter().rposition(|b| *b == b'/').map(|p| p + 1);
        let mut seen = vec![false; self.macros.len()];
        let mut pending = Vec::new();
        for (pattern, attrs) in self.patterns.iter().rev() {
            if !pattern.matches_repo_relative_path(
                rel_path.into(),
                basename,
                Some(false),
                self.case,
                gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
            ) {
                continue;
            }
            // Git resolves each attribute once, last assignment first. An unset
            // macro suppresses earlier uses, and a cycle cannot recurse forever.
            pending.extend_from_slice(attrs);
            while let Some(assignment) = pending.pop() {
                match assignment {
                    Assignment::Filter(enabled) => return enabled,
                    Assignment::Macro(id, set) if !seen[id] => {
                        seen[id] = true;
                        if set {
                            pending.extend_from_slice(&self.macros[id]);
                        }
                    }
                    _ => {}
                }
            }
        }
        false
    }
}

/// Pure-Rust streaming SHA-256 (FIPS 180-4) so `giv` needs zero extra Cargo dependencies.
pub struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const INIT: [u32; 8] = [
        0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
        0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
        0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
        0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
        0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
        0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];

    pub fn new() -> Self {
        Self {
            h: Self::INIT,
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(Self::K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let add = [a, b, c, d, e, f, g, h];
        for i in 0..8 {
            self.h[i] = self.h[i].wrapping_add(add[i]);
        }
    }

    pub fn finalize_hex(mut self) -> String {
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&self.total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for word in self.h {
            for b in word.to_be_bytes() {
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
        out
    }
}

pub fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hasher.finalize_hex(), total))
}

/// Shared Git LFS store attached to `givd` / `materialize`.
pub struct LfsStore {
    write_root: Option<PathBuf>,
    read_roots: Vec<PathBuf>,
    rules_cache: RwLock<HashMap<Oid, Arc<LfsRules>>>,
    open_cache: Mutex<(HashMap<String, (Arc<File>, u64)>, u64)>,
}

impl LfsStore {
    pub fn empty() -> Self {
        Self {
            write_root: None,
            read_roots: Vec::new(),
            rules_cache: RwLock::new(HashMap::new()),
            open_cache: Mutex::new((HashMap::new(), 0)),
        }
    }

    pub fn open(repo_dir: Option<&Path>, base_git_dir: Option<&Path>) -> Self {
        let mut read_roots = Vec::new();
        let write_root = repo_dir.map(|r| r.join("lfs").join("objects"));
        if let Some(ref wr) = write_root {
            read_roots.push(wr.clone());
        }
        if let Some(bg) = base_git_dir {
            let (common, _) = resolve_git_dirs(bg);
            if let Some(cg) = common {
                let p = cg.join("lfs").join("objects");
                if !read_roots.contains(&p) {
                    read_roots.push(p);
                }
            }
        }
        Self {
            write_root,
            read_roots,
            rules_cache: RwLock::new(HashMap::new()),
            open_cache: Mutex::new((HashMap::new(), 0)),
        }
    }

    /// Loads & caches `.gitattributes` `filter=lfs` rules for `root_tree` (O(1) when absent).
    pub fn rules_for_tree(&self, store: &ObjectStore, root_tree: &Oid) -> io::Result<Arc<LfsRules>> {
        self.rules_for_tree_with_case(store, root_tree, None)
    }

    // Clean and status already have the current repository configuration.
    // Refresh stale cached rules there without rereading config on every stat.
    pub fn rules_for_tree_with_case(
        &self,
        store: &ObjectStore,
        root_tree: &Oid,
        case: Option<gix::glob::pattern::Case>,
    ) -> io::Result<Arc<LfsRules>> {
        if let Some(cached) = self.rules_cache.read().unwrap().get(root_tree) {
            if case.is_none_or(|case| cached.case == case || !cached.is_active()) {
                return Ok(cached.clone());
            }
        }
        let rules = match store.lookup_path_shallow(root_tree, b".gitattributes")? {
            Some(entry) if matches!(entry.kind, EntryKind::File | EntryKind::Exec) => {
                let bytes = store.blob(&entry.oid)?;
                let case = match case {
                    Some(case) => case,
                    None => crate::ignore::IgnoreRules::configured_case(store)?,
                };
                Arc::new(LfsRules::from_attributes_bytes(&bytes).with_case(case))
            }
            _ => Arc::new(LfsRules::empty()),
        };
        let mut cache = self.rules_cache.write().unwrap();
        if cache.len() > 4096 {
            cache.clear();
        }
        cache.insert(*root_tree, rules.clone());
        Ok(rules)
    }

    pub fn object_path(&self, sha256: &str) -> Option<PathBuf> {
        if sha256.len() != 64 {
            return None;
        }
        let a = &sha256[0..2];
        let b = &sha256[2..4];
        for root in &self.read_roots {
            let cand = root.join(a).join(b).join(sha256);
            if cand.is_file() {
                return Some(cand);
            }
        }
        None
    }

    /// Resolves an LFS pointer blob if `root_tree` uses `filter=lfs`, `rel_path` matches,
    /// the blob is a valid LFS pointer, AND the real LFS object is present locally.
    pub fn resolve_pointer(
        &self,
        store: &ObjectStore,
        root_tree: &Oid,
        rel_path: &[u8],
        blob_oid: &Oid,
        blob_size: u64,
    ) -> Option<LfsPointer> {
        if !(MIN_POINTER_BYTES..=MAX_POINTER_BYTES).contains(&blob_size) {
            return None;
        }
        let rules = self.rules_for_tree(store, root_tree).ok()?;
        if !rules.matches(rel_path) {
            return None;
        }
        let raw = store.blob(blob_oid).ok()?;
        let ptr = parse_pointer(&raw)?;
        self.object_path(&ptr.sha256)?;
        Some(ptr)
    }

    /// Opens a read-only handle to the backing LFS object file (cached in bounded LRU).
    pub fn open_object(&self, sha256: &str) -> io::Result<Arc<File>> {
        {
            let mut guard = self.open_cache.lock().unwrap();
            guard.1 += 1;
            let tick = guard.1;
            if let Some((f, used)) = guard.0.get_mut(sha256) {
                *used = tick;
                return Ok(f.clone());
            }
        }
        let path = self.object_path(sha256).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("LFS object sha256:{sha256} not found in local cache"),
            )
        })?;
        let file = Arc::new(File::open(path)?);
        let mut guard = self.open_cache.lock().unwrap();
        guard.1 += 1;
        let tick = guard.1;
        guard.0.insert(sha256.to_string(), (file.clone(), tick));
        if guard.0.len() > OPEN_LFS_CACHE_CAP {
            if let Some(oldest) = guard
                .0
                .iter()
                .filter(|(k, _)| k.as_str() != sha256)
                .min_by_key(|(_, (_, u))| *u)
                .map(|(k, _)| k.clone())
            {
                guard.0.remove(&oldest);
            }
        }
        Ok(file)
    }

    /// Stores a local file into `<repo>/lfs/objects/<aa>/<bb>/<sha256>` atomically and returns its pointer.
    pub fn store_file(&self, src_path: &Path) -> io::Result<LfsPointer> {
        let write_root = self.write_root.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "LFS store is read-only")
        })?;
        let (sha256, size) = sha256_file(src_path)?;
        let ptr = LfsPointer { sha256, size };
        if let Some(existing) = self.object_path(&ptr.sha256) {
            ptr.verify(&existing)?;
            #[cfg(unix)]
            crate::transaction::sync_dir(existing.parent().unwrap())?;
        } else {
            ptr.install(src_path, &ptr.path_in(write_root))?;
        }
        Ok(ptr)
    }

    /// Export only payloads required by the selected trees. A Git pack can already be present
    /// after a previous export, so checking for missing Git blobs alone is insufficient.
    pub fn copy_objects_to_git(
        &self,
        store: &ObjectStore,
        common_dir: &Path,
        roots: impl IntoIterator<Item = Oid>,
    ) -> io::Result<LfsExport> {
        let dst_root = common_dir.join("lfs/objects");
        // Like Git LFS, identify dependencies by pointer contents. A clean filter can
        // run before the final attributes are staged, and even the source payload
        // may have disappeared since then. Neither is evidence of a literal blob.
        let mut seen = HashSet::new();
        let mut export = LfsExport::default();
        let mut pending: Vec<_> = roots.into_iter().collect();
        while let Some(tree) = pending.pop() {
            if !seen.insert(tree) {
                continue;
            }
            for entry in &store.tree_shallow(&tree)?.entries {
                match entry.kind {
                    EntryKind::Dir => pending.push(entry.oid),
                    EntryKind::File | EntryKind::Exec if seen.insert(entry.oid) => {
                        if !(MIN_POINTER_BYTES..=MAX_POINTER_BYTES).contains(&store.object_size(&entry.oid)?) {
                            continue;
                        }
                        let Some(ptr) = parse_pointer(&store.blob(&entry.oid)?) else {
                            continue;
                        };
                        let installed = self.copy_object_to_git(&ptr, &dst_root).map_err(|e| {
                            io::Error::new(e.kind(), format!("cannot export LFS object sha256:{}: {e}", ptr.sha256))
                        })?;
                        export.copied += usize::from(installed);
                        export.required.push(ptr);
                    }
                    _ => {}
                }
            }
        }
        Ok(export)
    }

    fn copy_object_to_git(&self, ptr: &LfsPointer, dst_root: &Path) -> io::Result<bool> {
        let dst = ptr.path_in(dst_root);
        if dst.try_exists()? {
            ptr.verify(&dst)?;
            // Retry this barrier if a previous rename succeeded but its directory sync failed.
            #[cfg(unix)]
            crate::transaction::sync_dir(dst.parent().unwrap())?;
            return Ok(false);
        }

        let mut error = io::Error::new(io::ErrorKind::NotFound, "payload missing from local LFS storage");
        for root in &self.read_roots {
            let path = ptr.path_in(root);
            if path.try_exists()? {
                match ptr.install(&path, &dst) {
                    Ok(()) => return Ok(true),
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => error = e,
                    Err(e) => return Err(e),
                }
            }
        }
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        let h_empty = Sha256::new().finalize_hex();
        assert_eq!(h_empty, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");

        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            h.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn pointer_roundtrip_and_rules_matching() {
        let raw = format_pointer("2e61b44b0d9b849f4bdb557135776e9e0e2b18e9a86f338997fa5353ee485561", 46092832);
        let ptr = parse_pointer(&raw).expect("valid lfs pointer");
        assert_eq!(ptr.size, 46092832);
        assert_eq!(ptr.sha256, "2e61b44b0d9b849f4bdb557135776e9e0e2b18e9a86f338997fa5353ee485561");
        assert!(parse_pointer(b"hello world\n").is_none());

        let rules = LfsRules::from_attributes_bytes(b"*.parquet filter=lfs diff=lfs merge=lfs -text\n");
        assert!(rules.is_active());
        assert!(rules.matches(b"tools/kvcache_sim/data/raw_logs.parquet"));
        assert!(!rules.matches(b"src/main.cc"));
    }

    #[test]
    fn quoted_rules_keep_path_bytes_and_last_filter_assignment() {
        let data = br#""data/a b.bin" filter=lfs
"data/q\"uote.bin" filter=lfs
"data/\377.bin" filter=lfs
"data/*.dat" filter=lfs
"data/no way.dat" -filter
"data/again.dat" !filter filter=lfs
"contains ident here" diff
"#;
        assert!(crate::admission::check_attributes_bytes(".gitattributes", data).is_empty());
        assert!(crate::admission::has_lfs_attribute(data));
        assert!(!crate::admission::has_lfs_attribute(br#""not filter=lfs here" diff"#));
        let rules = LfsRules::from_attributes_bytes(data);
        assert!(rules.matches(b"data/a b.bin"));
        assert!(rules.matches(b"data/q\"uote.bin"));
        assert!(rules.matches(b"data/\xff.bin"));
        assert!(rules.matches(b"data/again.dat"));
        assert!(!rules.matches(b"data/no way.dat"));
        assert!(!rules.matches(b"data/sub/new.dat"));
    }

    #[test]
    fn attribute_names_and_filter_drivers_are_case_sensitive() {
        let custom = br#""a b" FILTER=lfs"#;
        assert!(!crate::admission::has_lfs_attribute(custom));
        assert!(!LfsRules::from_attributes_bytes(custom).matches(b"a b"));
        let driver = br#""a b" filter=LFS"#;
        assert!(!crate::admission::has_lfs_attribute(driver));
        assert!(!crate::admission::check_attributes_bytes(".gitattributes", driver).is_empty());
        assert!(!LfsRules::from_attributes_bytes(driver).matches(b"a b"));
        assert!(LfsRules::from_attributes_bytes(br#""a b" filter=lfs -FILTER"#).matches(b"a b"));
    }

    #[test]
    fn store_file_open_and_copy_to_git_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("giv-lfs-rt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let giv_repo = tmp.join("repo.giv");
        let git_repo = tmp.join("target.git");
        fs::create_dir_all(&giv_repo).unwrap();
        fs::create_dir_all(git_repo.join("objects")).unwrap();
        fs::write(git_repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let src_file = tmp.join("sample.parquet");
        let payload = b"PAR1binary-payload-0123456789PAR1";
        fs::write(&src_file, payload).unwrap();

        let lfs = LfsStore::open(Some(&giv_repo), None);
        let ptr = lfs.store_file(&src_file).unwrap();
        assert_eq!(ptr.size, payload.len() as u64);
        assert!(lfs.object_path(&ptr.sha256).is_some());

        let mut f = lfs.open_object(&ptr.sha256).unwrap();
        let mut read_back = Vec::new();
        f.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, payload);

        let dst_root = git_repo.join("lfs/objects");
        assert!(lfs.copy_object_to_git(&ptr, &dst_root).unwrap());
        assert!(!lfs.copy_object_to_git(&ptr, &dst_root).unwrap());
        let mut wrong_size = ptr.clone();
        wrong_size.size += 1;
        assert_eq!(
            lfs.copy_object_to_git(&wrong_size, &dst_root).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let exported = git_repo
            .join("lfs/objects")
            .join(&ptr.sha256[0..2])
            .join(&ptr.sha256[2..4])
            .join(&ptr.sha256);
        assert_eq!(fs::read(exported).unwrap(), payload);

        let _ = fs::remove_dir_all(&tmp);
    }
}
