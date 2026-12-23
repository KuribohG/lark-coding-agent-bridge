//! Pack-only append-only object store with 100% Git SHA-1 compatibility and zero loose object files.
//!
//! Layout under `<repo>/objects/`:
//!   seg-000001.gseg   append-only framed records (zlib-compressed Git payloads + CRC32)
//!   seg-000001.gidx   immutable 40-byte-per-object index written when a segment seals
//!
//! Reads use `pread` (never `mmap`), avoiding stale-mmap corruption on 3FS/Weka and requiring no
//! external locking. Optionally layers over an immutable read-only Git ODB for instant zero-copy
//! onboarding of multi-GB repositories while directing all writes strictly to giv segments.

#![cfg_attr(not(unix), allow(dead_code))]

use crate::oid::{ObjKind, Oid};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use gix::objs::tree::EntryKind as GixEntryKind;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomOrd};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

const RECORD_MAGIC: [u8; 4] = *b"GIVO";
const RECORD_HEADER_LEN: usize = 40;
const IDX_MAGIC: [u8; 4] = *b"GIVI";
const IDX_V2_MAGIC: [u8; 4] = *b"GIV2";
const IDX_V2_HEADER_LEN: usize = 4 + 4 + 8 + 256 * 4;
const IDX_ENTRY_LEN: usize = 40;
const FLAG_ZLIB: u8 = 1;
const FLAG_DELTA: u8 = 2;
const MAX_DELTA_CHAIN: usize = 16;
const DELTA_WINDOW: usize = 8;
const DELTA_MAX_OBJ_BYTES: usize = 4 << 20;
pub(crate) const BLOCK_BLOB_MIN: usize = DELTA_MAX_OBJ_BYTES + 1;
const COMPRESS_MIN_BYTES: usize = 64;
const SEGMENT_ROTATE_BYTES: u64 = 64 << 20;
const BLOB_CACHE_BYTES: usize = 64 << 20;
const SIZES_GEN_CAP: usize = 250_000;
const INDEX_CACHE_CAP: usize = 65_536;
const TREES_CAP: usize = 250_000;
/// Default upper bound on eagerly preloaded directory trees during `ws_create` / `set_base`.
/// Small/medium repos stay 100% eagerly warmed; million-file monorepos stay O(1) at creation
/// and decode deeper subtrees lazily on demand via `ObjectStore::tree`.
pub const DEFAULT_PRELOAD_TREES: usize = 256;

/// Reads `GIV_PRELOAD_TREES` (`0`/`false` => root-only 1, `all`/`full`/`true` => unlimited,
/// `<N>` => cap at `N.max(1)`, unset => `DEFAULT_PRELOAD_TREES`).
pub fn configured_preload_trees() -> usize {
    match std::env::var("GIV_PRELOAD_TREES") {
        Ok(raw) => {
            let s = raw.trim();
            if s.is_empty() {
                DEFAULT_PRELOAD_TREES
            } else if s.eq_ignore_ascii_case("all")
                || s.eq_ignore_ascii_case("full")
                || s.eq_ignore_ascii_case("true")
                || s.eq_ignore_ascii_case("yes")
            {
                usize::MAX
            } else if s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("no") || s == "0" {
                1
            } else if let Ok(n) = s.parse::<usize>() {
                n.max(1)
            } else {
                DEFAULT_PRELOAD_TREES
            }
        }
        Err(_) => DEFAULT_PRELOAD_TREES,
    }
}
const COMMITS_CAP: usize = 65_536;
const GITIGNORE_CACHE_CAP: usize = 16_384;
/// Minimum ODB index slots for layered `base_git` (~128 KiB in gix-odb).
const DEFAULT_MIN_ODB_SLOTS: usize = 4096;
/// Hard cap enforced by gix-odb (`PackId::max_indices()`).
const MAX_ODB_SLOTS: usize = (1 << 15) - 1;

static STORE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum EntryKind {
    File,
    Exec,
    Link,
    Dir,
    Module,
}

impl EntryKind {
    pub fn git_mode(self) -> u32 {
        match self {
            EntryKind::File => 0o100644,
            EntryKind::Exec => 0o100755,
            EntryKind::Link => 0o120000,
            EntryKind::Dir => 0o040000,
            EntryKind::Module => 0o160000,
        }
    }

    pub fn git_mode_bytes(self) -> &'static [u8] {
        match self {
            EntryKind::File => b"100644",
            EntryKind::Exec => b"100755",
            EntryKind::Link => b"120000",
            EntryKind::Dir => b"40000",
            EntryKind::Module => b"160000",
        }
    }

    pub fn from_git_mode(mode: &[u8]) -> io::Result<EntryKind> {
        match mode {
            b"100644" => Ok(EntryKind::File),
            b"100755" => Ok(EntryKind::Exec),
            b"120000" => Ok(EntryKind::Link),
            b"40000" | b"040000" => Ok(EntryKind::Dir),
            b"160000" => Ok(EntryKind::Module),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported git tree mode {:?}", String::from_utf8_lossy(mode)),
            )),
        }
    }

    pub fn is_dir(self) -> bool {
        matches!(self, EntryKind::Dir | EntryKind::Module)
    }
}

/// Canonical Git tree ordering (`base_name_compare` in Git: directories sort as if followed by `/`).
pub fn git_tree_cmp(a_name: &[u8], a_dir: bool, b_name: &[u8], b_dir: bool) -> Ordering {
    let min_len = a_name.len().min(b_name.len());
    match a_name[..min_len].cmp(&b_name[..min_len]) {
        Ordering::Equal => {
            let a_next = a_name.get(min_len).copied().or(if a_dir { Some(b'/') } else { None });
            let b_next = b_name.get(min_len).copied().or(if b_dir { Some(b'/') } else { None });
            a_next.cmp(&b_next)
        }
        ord => ord,
    }
}

#[derive(Clone, Debug)]
pub struct TreeEntry {
    pub name: Box<[u8]>,
    pub kind: EntryKind,
    pub oid: Oid,
    /// Uncompressed size for blobs/links; 0 for directories/modules, `u64::MAX` while shallow.
    pub size: u64,
}

pub struct Tree {
    /// Entries in canonical Git tree order.
    pub entries: Vec<TreeEntry>,
    /// Indices into `entries`, sorted by raw name for O(log N) lookup.
    by_name: Vec<u32>,
    pub subdirs: u32,
    /// True once every file-like entry has a known uncompressed size.
    sizes_complete: bool,
}

impl Tree {
    pub fn from_entries(mut entries: Vec<TreeEntry>) -> Tree {
        entries.sort_by(|a, b| git_tree_cmp(&a.name, a.kind == EntryKind::Dir, &b.name, b.kind == EntryKind::Dir));
        let mut by_name: Vec<u32> = (0..entries.len() as u32).collect();
        by_name.sort_by(|&a, &b| entries[a as usize].name.cmp(&entries[b as usize].name));
        let subdirs = entries.iter().filter(|e| e.kind.is_dir()).count() as u32;
        let sizes_complete = entries.iter().all(|e| e.kind.is_dir() || e.size != u64::MAX);
        Tree {
            entries,
            by_name,
            subdirs,
            sizes_complete,
        }
    }

    pub fn get(&self, name: &[u8]) -> Option<&TreeEntry> {
        self.by_name
            .binary_search_by(|&at| self.entries[at as usize].name.as_ref().cmp(name))
            .ok()
            .map(|at| &self.entries[self.by_name[at] as usize])
    }

    pub fn sizes_complete(&self) -> bool {
        self.sizes_complete
    }

    pub fn encode_git(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.entries.len() * 36);
        for e in &self.entries {
            out.extend_from_slice(e.kind.git_mode_bytes());
            out.push(b' ');
            out.extend_from_slice(&e.name);
            out.push(0);
            out.extend_from_slice(e.oid.as_bytes());
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct CommitObj {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub author: String,
    pub committer: String,
    pub message: String,
    /// Extra header lines (e.g. gpgsig/encoding) preserved verbatim on round-trip.
    pub extra_headers: Vec<String>,
}

impl CommitObj {
    pub fn parse(raw: &[u8]) -> io::Result<CommitObj> {
        let text = String::from_utf8_lossy(raw);
        let (hdrs, msg) = text
            .split_once("\n\n")
            .unwrap_or((text.as_ref(), ""));
        let mut tree = None;
        let mut parents = Vec::new();
        let mut author = String::new();
        let mut committer = String::new();
        let mut extra_headers = Vec::new();
        for line in hdrs.lines() {
            if let Some(rest) = line.strip_prefix("tree ") {
                tree = Some(Oid::from_hex(rest.trim())?);
            } else if let Some(rest) = line.strip_prefix("parent ") {
                parents.push(Oid::from_hex(rest.trim())?);
            } else if let Some(rest) = line.strip_prefix("author ") {
                author = rest.to_string();
            } else if let Some(rest) = line.strip_prefix("committer ") {
                committer = rest.to_string();
            } else {
                extra_headers.push(line.to_string());
            }
        }
        let tree = tree.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "commit missing tree header"))?;
        Ok(CommitObj {
            tree,
            parents,
            author,
            committer,
            message: msg.to_string(),
            extra_headers,
        })
    }

    pub fn encode_git(&self) -> Vec<u8> {
        let mut out = String::new();
        out.push_str(&format!("tree {}\n", self.tree));
        for p in &self.parents {
            out.push_str(&format!("parent {p}\n"));
        }
        out.push_str(&format!("author {}\n", self.author));
        out.push_str(&format!("committer {}\n", self.committer));
        for h in &self.extra_headers {
            out.push_str(h);
            out.push('\n');
        }
        out.push('\n');
        out.push_str(&self.message);
        out.into_bytes()
    }

    pub fn subject(&self) -> &str {
        self.message.lines().next().unwrap_or("")
    }
}

#[derive(Clone, Debug)]
pub enum TreePatch {
    Set { path: Vec<u8>, kind: EntryKind, oid: Oid, size: u64 },
    Delete { path: Vec<u8> },
}

#[derive(Clone, Copy, Debug)]
struct ObjLoc {
    seg_id: u32,
    /// Offset of the payload bytes inside `seg-<seg_id>.gseg`.
    payload_offset: u64,
    stored_len: u32,
    raw_len: u32,
    kind: ObjKind,
    flags: u8,
}

struct ActiveWriter {
    seg_id: u32,
    file: File,
    offset: u64,
    records: Vec<(Oid, ObjLoc)>,
}

struct BlobCacheState {
    map: HashMap<Oid, (Arc<Vec<u8>>, u64)>,
    bytes: usize,
    clock: u64,
}

impl Default for BlobCacheState {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            bytes: 0,
            clock: 0,
        }
    }
}

#[derive(Default)]
struct SizeCache {
    cur: HashMap<Oid, u64>,
    prev: HashMap<Oid, u64>,
}

/// Bounded 2-generation cache fronting disk-backed `.gidx` v2 fanout lookups.
#[derive(Default)]
struct IndexCache {
    cur: HashMap<Oid, ObjLoc>,
    prev: HashMap<Oid, ObjLoc>,
}

impl IndexCache {
    fn get(&self, oid: &Oid) -> Option<ObjLoc> {
        self.cur.get(oid).or_else(|| self.prev.get(oid)).copied()
    }

    fn insert(&mut self, oid: Oid, loc: ObjLoc) {
        if self.cur.len() >= INDEX_CACHE_CAP {
            self.prev = std::mem::take(&mut self.cur);
        }
        self.cur.insert(oid, loc);
    }

    fn clear(&mut self) {
        self.cur.clear();
        self.prev.clear();
    }
}

/// Disk-backed OID-sorted `.gidx` v2 fanout index (~1.1 KiB RAM per sealed segment).
///
/// Format (`GIV2`):
///   [0..4]     magic `GIV2`
///   [4..8]     u32 LE record count
///   [8..16]    u64 LE max end offset in corresponding `.gseg`
///   [16..1040] 256 x u32 LE cumulative fanout table indexed by `oid[0]`
///   [1040..]   `count` sorted 40-byte entries (`oid[20] | payload_offset:u64 | stored_len:u32 | raw_len:u32 | kind:u8 | flags:u8 | pad[2]`)
struct SealedIndex {
    seg_id: u32,
    file: Arc<File>,
    count: u32,
    max_end: u64,
    fanout: [u32; 256],
}

impl SealedIndex {
    fn open(path: &Path, seg_id: u32) -> io::Result<SealedIndex> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len < IDX_V2_HEADER_LEN as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated GIV2 header"));
        }
        let mut hdr = [0u8; IDX_V2_HEADER_LEN];
        crate::sys::read_exact_at(&file, &mut hdr, 0)?;
        if &hdr[0..4] != IDX_V2_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a GIV2 index"));
        }
        let count = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let max_end = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        let expected_len = IDX_V2_HEADER_LEN as u64 + u64::from(count) * IDX_ENTRY_LEN as u64;
        if len != expected_len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated GIV2 body"));
        }
        let mut fanout = [0u32; 256];
        for (i, slot) in fanout.iter_mut().enumerate() {
            let off = 16 + i * 4;
            *slot = u32::from_le_bytes(hdr[off..off + 4].try_into().unwrap());
        }
        if fanout[255] != count {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "corrupt GIV2 fanout"));
        }
        Ok(SealedIndex {
            seg_id,
            file: Arc::new(file),
            count,
            max_end,
            fanout,
        })
    }

    fn parse_entry(seg_id: u32, raw: &[u8]) -> io::Result<(Oid, ObjLoc)> {
        let oid = Oid::from_bytes(&raw[0..20])?;
        let payload_offset = u64::from_le_bytes(raw[20..28].try_into().unwrap());
        let stored_len = u32::from_le_bytes(raw[28..32].try_into().unwrap());
        let raw_len = u32::from_le_bytes(raw[32..36].try_into().unwrap());
        let kind = ObjKind::from_u8(raw[36])?;
        let flags = raw[37];
        Ok((
            oid,
            ObjLoc {
                seg_id,
                payload_offset,
                stored_len,
                raw_len,
                kind,
                flags,
            },
        ))
    }

    fn lookup(&self, target: &Oid) -> io::Result<Option<ObjLoc>> {
        let b0 = target.as_bytes()[0] as usize;
        let mut lo = if b0 == 0 { 0 } else { self.fanout[b0 - 1] };
        let mut hi = self.fanout[b0];
        if lo >= hi {
            return Ok(None);
        }
        let target_bytes = target.as_bytes();
        // Narrow via binary search until the remaining span fits in a single <= 2.5 KiB pread.
        let mut probe = [0u8; IDX_ENTRY_LEN];
        while hi - lo > 64 {
            let mid = lo + (hi - lo) / 2;
            let off = IDX_V2_HEADER_LEN as u64 + u64::from(mid) * IDX_ENTRY_LEN as u64;
            crate::sys::read_exact_at(&self.file, &mut probe, off)?;
            match probe[0..20].cmp(target_bytes) {
                Ordering::Equal => return Ok(Some(Self::parse_entry(self.seg_id, &probe)?.1)),
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
            }
        }
        let span = (hi - lo) as usize;
        if span == 0 {
            return Ok(None);
        }
        let mut buf = vec![0u8; span * IDX_ENTRY_LEN];
        let off = IDX_V2_HEADER_LEN as u64 + u64::from(lo) * IDX_ENTRY_LEN as u64;
        crate::sys::read_exact_at(&self.file, &mut buf, off)?;
        let (mut l, mut r) = (0usize, span);
        while l < r {
            let m = l + (r - l) / 2;
            let e = &buf[m * IDX_ENTRY_LEN..(m + 1) * IDX_ENTRY_LEN];
            match e[0..20].cmp(target_bytes) {
                Ordering::Equal => return Ok(Some(Self::parse_entry(self.seg_id, e)?.1)),
                Ordering::Less => l = m + 1,
                Ordering::Greater => r = m,
            }
        }
        Ok(None)
    }

    fn lookup_prefix(&self, lower_hex: &[u8]) -> io::Result<Vec<Oid>> {
        if lower_hex.len() < 2 {
            return Ok(Vec::new());
        }
        let b0 = ((hex_nibble(lower_hex[0]) << 4) | hex_nibble(lower_hex[1])) as usize;
        let lo = if b0 == 0 { 0 } else { self.fanout[b0 - 1] };
        let hi = self.fanout[b0];
        if lo >= hi {
            return Ok(Vec::new());
        }
        let span = (hi - lo) as usize;
        let mut buf = vec![0u8; span * IDX_ENTRY_LEN];
        let off = IDX_V2_HEADER_LEN as u64 + u64::from(lo) * IDX_ENTRY_LEN as u64;
        crate::sys::read_exact_at(&self.file, &mut buf, off)?;
        let mut hits = Vec::new();
        for i in 0..span {
            let e = &buf[i * IDX_ENTRY_LEN..(i + 1) * IDX_ENTRY_LEN];
            let oid = Oid::from_bytes(&e[0..20])?;
            if oid_matches_hex_prefix(&oid, lower_hex) {
                hits.push(oid);
                if hits.len() >= 2 {
                    break;
                }
            }
        }
        Ok(hits)
    }

    fn iter_all(&self) -> io::Result<Vec<(Oid, ObjLoc)>> {
        let count = self.count as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; count * IDX_ENTRY_LEN];
        crate::sys::read_exact_at(&self.file, &mut buf, IDX_V2_HEADER_LEN as u64)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let e = &buf[i * IDX_ENTRY_LEN..(i + 1) * IDX_ENTRY_LEN];
            out.push(Self::parse_entry(self.seg_id, e)?);
        }
        Ok(out)
    }
}

impl SizeCache {
    fn get(&self, oid: &Oid) -> Option<u64> {
        self.cur.get(oid).or_else(|| self.prev.get(oid)).copied()
    }

    fn insert(&mut self, oid: Oid, size: u64) {
        if self.cur.len() >= SIZES_GEN_CAP {
            self.prev = std::mem::take(&mut self.cur);
        }
        self.cur.insert(oid, size);
    }

    fn extend(&mut self, items: Vec<(Oid, u64)>) {
        for (oid, sz) in items {
            self.insert(oid, sz);
        }
    }
}

// A repack can atomically replace a multi-pack index with the same mtime.
// Check for that only on read misses; the write-side dedup pool never refreshes.
#[derive(PartialEq, Eq)]
struct PackStamp {
    dir_modified: Option<std::time::SystemTime>,
    midx_size: Option<u64>,
    #[cfg(unix)]
    midx_inode: Option<u64>,
}

impl PackStamp {
    fn read(objects: &Path) -> io::Result<Self> {
        fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
            match fs::metadata(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                result => result.map(Some),
            }
        }

        let pack = objects.join("pack");
        let midx = metadata(&pack.join("multi-pack-index"))?;
        Ok(Self {
            dir_modified: metadata(&pack)?.map(|m| m.modified()).transpose()?,
            midx_size: midx.as_ref().map(fs::Metadata::len),
            #[cfg(unix)]
            midx_inode: midx.as_ref().map(std::os::unix::fs::MetadataExt::ino),
        })
    }
}

struct BaseGitState {
    packs: PackStamp,
    epoch: u64,
    min_slots: usize,
    repo: gix::ThreadSafeRepository,
}

/// Self-healing wrapper around a layered Git ODB (`base_git`).
///
/// Opens with generous `AsNeededByDiskState` index slot headroom and transparently reopens if the
/// underlying Git repository grows past its fixed gix-odb slot count (e.g. after repeated exports or
/// loose-object packing). Keeps a separate `refresh_never()` handle pool for `put_object` dedup so
/// normal writes do not trigger `read_dir` disk consolidations on every miss.
struct BaseGit {
    path: PathBuf,
    epoch: AtomicU64,
    state: RwLock<BaseGitState>,
    reopen_lock: Mutex<()>,
    pool: Mutex<(u64, Vec<gix::Repository>)>,
    dedup_pool: Mutex<(u64, Vec<gix::Repository>)>,
}

fn is_odb_capacity_error(err: &io::Error) -> bool {
    let Some(err) = err.get_ref().and_then(|e| e.downcast_ref::<gix::Error>()) else {
        return false;
    };
    // gix-odb documents the slot counts on the cause, which may be wrapped in
    // additional context. A limit alone can also refer to an oversized multi-pack index.
    err.iter_errors().any(|e| {
        e.downcast_ref::<gix::error::Message>().is_some_and(|msg| {
            (msg.values.contains_key("current") && msg.values.contains_key("needed"))
                || msg.message == "Cannot advance the object database generation"
        })
    })
}

fn slots_for_min(min_slots: usize) -> gix::odb::store::init::Slots {
    if min_slots > MAX_ODB_SLOTS / 2 {
        gix::odb::store::init::Slots::Given(MAX_ODB_SLOTS as u16)
    } else {
        gix::odb::store::init::Slots::AsNeededByDiskState {
            multiplier: 2.0,
            minimum: min_slots.max(1),
        }
    }
}

fn open_gix_repo(path: &Path, slots: gix::odb::store::init::Slots) -> io::Result<gix::Repository> {
    let opts = gix::open::Options::default()
        .config_overrides(["core.deltaBaseCacheLimit=0"])
        .object_store_slots(slots);
    let repo = gix::open_opts(path, opts).map_err(io::Error::other)?;
    if repo.object_hash() != gix::hash::Kind::Sha1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unsupported base_git object hash {:?} (giv requires SHA-1)",
                repo.object_hash()
            ),
        ));
    }
    Ok(repo)
}

impl BaseGit {
    fn open(path: &Path, slots: gix::odb::store::init::Slots, min_slots: usize) -> io::Result<(Self, PathBuf)> {
        let repo = open_gix_repo(path, slots)?;
        let excl = repo.common_dir().join("info/exclude");
        let sync = repo.into_sync();
        Ok((
            BaseGit {
                path: path.to_path_buf(),
                epoch: AtomicU64::new(1),
                state: RwLock::new(BaseGitState {
                    packs: PackStamp::read(sync.objects_dir())?,
                    epoch: 1,
                    min_slots,
                    repo: sync,
                }),
                reopen_lock: Mutex::new(()),
                pool: Mutex::new((1, Vec::new())),
                dedup_pool: Mutex::new((1, Vec::new())),
            },
            excl,
        ))
    }

    fn checkout(&self, no_refresh: bool) -> (u64, gix::Repository) {
        let pool_lock = if no_refresh { &self.dedup_pool } else { &self.pool };
        {
            let mut pool = pool_lock.lock().unwrap();
            let cur_epoch = self.epoch.load(AtomOrd::Acquire);
            if cur_epoch > pool.0 {
                pool.1.clear();
                pool.0 = cur_epoch;
            }
            if let Some(repo) = pool.1.pop() {
                return (pool.0, repo);
            }
        }
        let st = self.state.read().unwrap();
        let mut r = st.repo.to_thread_local();
        r.object_cache_size(0);
        if no_refresh {
            r.objects.refresh_never();
        }
        (st.epoch, r)
    }

    fn checkin(&self, epoch: u64, repo: gix::Repository, no_refresh: bool) {
        let pool_lock = if no_refresh { &self.dedup_pool } else { &self.pool };
        let mut pool = pool_lock.lock().unwrap();
        let cur_epoch = self.epoch.load(AtomOrd::Acquire);
        if cur_epoch != epoch {
            return;
        }
        if cur_epoch > pool.0 {
            pool.1.clear();
            pool.0 = cur_epoch;
        }
        if pool.0 == epoch && pool.1.len() < 8 {
            pool.1.push(repo);
        }
    }

    fn reopen(&self, failed_epoch: u64, grow: bool) -> io::Result<()> {
        let _guard = self.reopen_lock.lock().unwrap();
        if self.epoch.load(AtomOrd::Acquire) != failed_epoch {
            return Ok(());
        }
        let prev_slots = self.state.read().unwrap().min_slots;
        let next_slots = if !grow {
            prev_slots
        } else if prev_slots >= DEFAULT_MIN_ODB_SLOTS {
            MAX_ODB_SLOTS
        } else {
            prev_slots
                .saturating_mul(2)
                .clamp(DEFAULT_MIN_ODB_SLOTS, MAX_ODB_SLOTS)
        };
        let new_repo = open_gix_repo(&self.path, slots_for_min(next_slots))?.into_sync();
        let packs = PackStamp::read(new_repo.objects_dir())?;
        let new_epoch = failed_epoch + 1;
        {
            let mut st = self.state.write().unwrap();
            st.repo = new_repo;
            st.packs = packs;
            st.min_slots = next_slots;
            st.epoch = new_epoch;
        }
        self.epoch.store(new_epoch, AtomOrd::Release);
        {
            let mut pool = self.pool.lock().unwrap();
            pool.1.clear();
            pool.0 = new_epoch;
        }
        {
            let mut dpool = self.dedup_pool.lock().unwrap();
            dpool.1.clear();
            dpool.0 = new_epoch;
        }
        log::log!(
            if grow { log::Level::Warn } else { log::Level::Debug },
            "reopened base_git ODB for {} (epoch={}, min_slots={}, grow={})",
            self.path.display(),
            new_epoch,
            next_slots,
            grow
        );
        Ok(())
    }

    fn with_repo_retry<T>(
        &self,
        mut f: impl FnMut(&gix::Repository) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        let (ep, repo) = self.checkout(false);
        let res = f(&repo);
        let grow = matches!(&res, Err(e) if is_odb_capacity_error(e));
        let stale = matches!(res, Ok(None)) && {
            let packs = PackStamp::read(repo.objects.store_ref().path())?;
            let state = self.state.read().unwrap();
            state.epoch != ep || state.packs != packs
        };
        if !grow && !stale {
            self.checkin(ep, repo, false);
            return res;
        }
        drop(repo);
        self.reopen(ep, grow)?;
        let (ep, repo) = self.checkout(false);
        let res = f(&repo);
        self.checkin(ep, repo, false);
        res
    }

    fn with_dedup_repo<R>(&self, f: impl FnOnce(&gix::Repository) -> R) -> R {
        let (ep, repo) = self.checkout(true);
        let res = f(&repo);
        self.checkin(ep, repo, true);
        res
    }

    fn trim_pools(&self) {
        self.pool.lock().unwrap().1.truncate(1);
        self.dedup_pool.lock().unwrap().1.truncate(1);
    }
}

/// RAII guard held by multi-step writers (writing slab objects and then publishing roots to MetaStore /
/// ephemeral_roots). `gc_tx` fences scan start, while `gc_publish` makes compaction wait for the root
/// publication and blocks a new transaction once compaction has frozen the root set.
pub struct WriteTxGuard<'a> {
    _guard: RwLockReadGuard<'a, ()>,
    /// Shared side of the GC root-publisher barrier. Compaction acquires its
    /// exclusive side before collecting roots so existing objects adopted by a
    /// transaction are visible to the scan instead of escaping gc_inflight.
    _publisher_guard: RwLockReadGuard<'a, ()>,
}

/// RAII guard pinning objects written during a GC reachability scan so concurrent writers cannot lose
/// freshly written objects to a racing `compact_guarded` pass. It also owns the optional exclusive
/// publisher fence used while collecting and compacting a frozen root set.
pub struct GcScanGuard<'a> {
    store: &'a ObjectStore,
    _gc_lock: MutexGuard<'a, ()>,
    publisher_fence: Option<RwLockWriteGuard<'a, ()>>,
}

impl<'a> GcScanGuard<'a> {
    /// Wait for root publishers that began during the scan, then block new
    /// publishers until this scan guard is dropped. Call this before the root
    /// traversal that produces the compaction keep-set.
    pub fn freeze_publishers(&mut self) {
        if self.publisher_fence.is_none() {
            self.publisher_fence = Some(self.store.gc_publish.write().unwrap());
        }
    }
}

impl Drop for GcScanGuard<'_> {
    fn drop(&mut self) {
        let mut inflight = self.store.gc_inflight.lock().unwrap();
        if self.store.gc_scans.fetch_sub(1, AtomOrd::AcqRel) == 1 {
            inflight.clear();
        }
    }
}

struct WriterLock(File);

impl Drop for WriterLock {
    fn drop(&mut self) {
        // A forked child may still hold a duplicate until exec. Unlock even
        // when initialization failed before an ObjectStore was constructed.
        crate::sys::unlock_file(&self.0);
    }
}

pub struct ObjectStore {
    objects_dir: PathBuf,
    readonly: bool,
    _writer_lock: Option<WriterLock>,
    base_git: Option<BaseGit>,
    base_git_exclude: Option<PathBuf>,
    /// In-memory index for active (unsealed) segment, unindexed WAL tails, and legacy v1 `.gidx`.
    index: RwLock<HashMap<Oid, ObjLoc>>,
    /// Disk-backed sorted `.gidx` v2 fanout indices (newest-first, ~1.1 KiB RAM per segment).
    sealed_indices: RwLock<Vec<Arc<SealedIndex>>>,
    /// Bounded 2-generation lookup cache fronting `sealed_indices`.
    idx_cache: RwLock<IndexCache>,
    segments: RwLock<HashMap<u32, Arc<File>>>,
    seg_scanned: Mutex<HashMap<u32, u64>>,
    manifest_gen: AtomicU64,
    writer: Mutex<Option<ActiveWriter>>,
    gc_lock: Mutex<()>,
    gc_tx: RwLock<()>,
    gc_publish: RwLock<()>,
    gc_scans: AtomicUsize,
    gc_inflight: Mutex<Vec<Oid>>,
    cache_clock: AtomicU64,
    commits: RwLock<HashMap<Oid, (Arc<CommitObj>, AtomicU64)>>,
    trees: RwLock<HashMap<Oid, (Arc<Tree>, AtomicU64)>>,
    gitignores: RwLock<HashMap<Oid, Arc<Vec<(String, Oid)>>>>,
    sizes: RwLock<SizeCache>,
    blobs: Mutex<BlobCacheState>,
    large_blob: Mutex<Option<(Oid, Arc<Vec<u8>>)>>,
    written_objects: AtomicU64,
    written_bytes: AtomicU64,
}

fn seg_path(dir: &Path, seg_id: u32) -> PathBuf {
    dir.join(format!("seg-{seg_id:06}.gseg"))
}

fn idx_path(dir: &Path, seg_id: u32) -> PathBuf {
    dir.join(format!("seg-{seg_id:06}.gidx"))
}

fn manifest_path(dir: &Path) -> PathBuf {
    dir.join("manifest.json")
}

fn legacy_retired_path(dir: &Path) -> PathBuf {
    dir.join("retired.json")
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct RetiredSegment {
    seg_id: u32,
    retire_after: i64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct SegmentManifest {
    version: u32,
    generation: u64,
    segments: Vec<u32>,
    #[serde(default)]
    retired: Vec<RetiredSegment>,
}

// Best effort for cache users. Repository publication must use transaction::sync_dir.
pub(crate) fn sync_dir(dir: &Path) {
    let _ = crate::transaction::sync_dir(dir);
}

fn acquire_writer_lock(objects_dir: &Path) -> io::Result<WriterLock> {
    let lock_path = objects_dir.join(".writer.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    if !crate::sys::try_lock_exclusive(&file)? {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "repository {} is locked by another writable giv process (use --control <sock> if givd is running)",
                objects_dir.display()
            ),
        ));
    }
    Ok(WriterLock(file))
}

fn remove_file_ok(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(e) => {
            log::warn!("failed to unlink {}: {e}", path.display());
            false
        }
    }
}

fn read_manifest_result(dir: &Path) -> io::Result<Option<SegmentManifest>> {
    match fs::read(manifest_path(dir)) {
        Ok(bytes) => {
            let m = serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("corrupt manifest.json: {e}")))?;
            Ok(Some(m))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_manifest(dir: &Path) -> Option<SegmentManifest> {
    read_manifest_result(dir).ok().flatten()
}

fn read_legacy_retired(dir: &Path) -> Vec<RetiredSegment> {
    let Ok(bytes) = fs::read(legacy_retired_path(dir)) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_manifest(dir: &Path, manifest: &SegmentManifest) -> io::Result<()> {
    if let Some(error) = install_manifest(dir, manifest)? {
        return Err(error);
    }
    sync_manifest(dir)
}

// After replacement the new generation is visible. Its files must survive
// even if the following directory sync fails.
fn install_manifest(dir: &Path, manifest: &SegmentManifest) -> io::Result<Option<io::Error>> {
    let data = serde_json::to_vec_pretty(manifest).map_err(io::Error::other)?;
    let seq = STORE_TMP_SEQ.fetch_add(1, AtomOrd::Relaxed);
    let tmp = dir.join(format!(".manifest.json.tmp.{}.{seq}", std::process::id()));
    {
        let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    crate::transaction::replace_publication(&tmp, &manifest_path(dir))
}

fn sync_manifest(dir: &Path) -> io::Result<()> {
    crate::transaction::sync_dir(dir)?;
    let _ = fs::remove_file(legacy_retired_path(dir));
    Ok(())
}

fn scan_dir_segments(dir: &Path, skip: &HashSet<u32>) -> io::Result<Vec<u32>> {
    let mut seg_ids = Vec::new();
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if let Some(rest) = s.strip_prefix("seg-").and_then(|x| x.strip_suffix(".gseg")) {
                if let Ok(id) = rest.parse::<u32>() {
                    if !skip.contains(&id) {
                        seg_ids.push(id);
                    }
                }
            }
        }
    }
    seg_ids.sort_unstable();
    Ok(seg_ids)
}

fn evict_oldest_atomic<V>(map: &mut HashMap<Oid, (Arc<V>, AtomicU64)>, drop_count: usize) {
    if drop_count == 0 || map.is_empty() {
        return;
    }
    if drop_count >= map.len() {
        map.clear();
        return;
    }
    let mut ranked: Vec<(Oid, u64)> = map
        .iter()
        .map(|(&k, (_, t))| (k, t.load(AtomOrd::Relaxed)))
        .collect();
    ranked.select_nth_unstable_by_key(drop_count, |&(_, t)| t);
    for (k, _) in ranked.into_iter().take(drop_count) {
        map.remove(&k);
    }
}

fn evict_blobs_to(state: &mut BlobCacheState, target_bytes: usize) {
    if state.bytes <= target_bytes || state.map.is_empty() {
        return;
    }
    let mut ranked: Vec<(Oid, u64)> = state.map.iter().map(|(&k, (_, t))| (k, *t)).collect();
    ranked.sort_unstable_by_key(|&(_, t)| t);
    for (k, _) in ranked {
        if state.bytes <= target_bytes {
            break;
        }
        if let Some((buf, _)) = state.map.remove(&k) {
            state.bytes = state.bytes.saturating_sub(buf.len());
        }
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0xff,
    }
}

fn oid_matches_hex_prefix(oid: &Oid, lower_hex: &[u8]) -> bool {
    let bytes = oid.as_bytes();
    for (i, &ch) in lower_hex.iter().enumerate() {
        let want = hex_nibble(ch);
        let got = if i % 2 == 0 {
            bytes[i / 2] >> 4
        } else {
            bytes[i / 2] & 0x0f
        };
        if got != want {
            return false;
        }
    }
    true
}

fn record_crc(kind: u8, flags: u8, oid: &Oid, raw_len: u32, stored_len: u32, payload: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(&[kind, flags]);
    h.update(oid.as_bytes());
    h.update(&raw_len.to_le_bytes());
    h.update(&stored_len.to_le_bytes());
    h.update(payload);
    h.finalize()
}

fn write_idx_file(dir: &Path, seg_id: u32, records: &[(Oid, ObjLoc)]) -> io::Result<Arc<SealedIndex>> {
    let sealed = install_idx_file(dir, seg_id, records)?;
    crate::transaction::sync_dir(dir)?;
    Ok(sealed)
}

fn install_idx_file(dir: &Path, seg_id: u32, records: &[(Oid, ObjLoc)]) -> io::Result<Arc<SealedIndex>> {
    // Deduplicate (keeping latest offset per OID) and sort lexicographically by 20-byte OID.
    let mut dedup: HashMap<Oid, ObjLoc> = HashMap::with_capacity(records.len());
    let mut max_end = 0u64;
    for &(oid, loc) in records {
        let end = loc.payload_offset.saturating_add(u64::from(loc.stored_len));
        if end > max_end {
            max_end = end;
        }
        dedup.insert(oid, loc);
    }
    let mut sorted: Vec<(Oid, ObjLoc)> = dedup.into_iter().collect();
    sorted.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut fanout = [0u32; 256];
    for (oid, _) in &sorted {
        fanout[oid.as_bytes()[0] as usize] += 1;
    }
    let mut acc = 0u32;
    for slot in &mut fanout {
        acc += *slot;
        *slot = acc;
    }

    let mut buf = Vec::with_capacity(IDX_V2_HEADER_LEN + sorted.len() * IDX_ENTRY_LEN);
    buf.extend_from_slice(&IDX_V2_MAGIC);
    buf.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    buf.extend_from_slice(&max_end.to_le_bytes());
    for f in &fanout {
        buf.extend_from_slice(&f.to_le_bytes());
    }
    for (oid, loc) in &sorted {
        buf.extend_from_slice(oid.as_bytes());
        buf.extend_from_slice(&loc.payload_offset.to_le_bytes());
        buf.extend_from_slice(&loc.stored_len.to_le_bytes());
        buf.extend_from_slice(&loc.raw_len.to_le_bytes());
        buf.push(loc.kind as u8);
        buf.push(loc.flags);
        buf.extend_from_slice(&[0u8; 2]);
    }
    let seq = STORE_TMP_SEQ.fetch_add(1, AtomOrd::Relaxed);
    let tmp = dir.join(format!(".seg-{seg_id:06}.gidx.tmp.{}.{seq}", std::process::id()));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    let final_path = idx_path(dir, seg_id);
    crate::sys::atomic_replace(&tmp, &final_path)?;
    let sealed = SealedIndex::open(&final_path, seg_id)?;
    Ok(Arc::new(sealed))
}

/// Loads either a v2 disk-backed `SealedIndex` (O(1) RAM) or legacy v1 `.gidx` into `out`.
enum LoadedIdx {
    V2(Arc<SealedIndex>),
    V1 { max_end: u64 },
}

fn open_or_load_idx(path: &Path, seg_id: u32, out: &mut HashMap<Oid, ObjLoc>) -> io::Result<LoadedIdx> {
    if let Ok(sealed) = SealedIndex::open(path, seg_id) {
        return Ok(LoadedIdx::V2(Arc::new(sealed)));
    }
    let (_, max_end) = load_idx_v1_file(path, seg_id, out)?;
    Ok(LoadedIdx::V1 { max_end })
}

/// Loads a legacy v1 `.gidx` (`GIVI`) file into `out`, returning `(record_count, max_end_offset_in_gseg)`.
fn load_idx_v1_file(path: &Path, seg_id: u32, out: &mut HashMap<Oid, ObjLoc>) -> io::Result<(usize, u64)> {
    let data = fs::read(path)?;
    if data.len() < 8 || &data[0..4] != IDX_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "corrupt .gidx header"));
    }
    let count = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    if data.len() != 8 + count * IDX_ENTRY_LEN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated .gidx file"));
    }
    let mut pos = 8;
    let mut max_end = 0u64;
    for _ in 0..count {
        let oid = Oid::from_bytes(&data[pos..pos + 20])?;
        let payload_offset = u64::from_le_bytes(data[pos + 20..pos + 28].try_into().unwrap());
        let stored_len = u32::from_le_bytes(data[pos + 28..pos + 32].try_into().unwrap());
        let raw_len = u32::from_le_bytes(data[pos + 32..pos + 36].try_into().unwrap());
        let kind = ObjKind::from_u8(data[pos + 36])?;
        let flags = data[pos + 37];
        let end = payload_offset.saturating_add(u64::from(stored_len));
        if end > max_end {
            max_end = end;
        }
        out.insert(
            oid,
            ObjLoc {
                seg_id,
                payload_offset,
                stored_len,
                raw_len,
                kind,
                flags,
            },
        );
        pos += IDX_ENTRY_LEN;
    }
    Ok((count, max_end))
}

/// Scans a `.gseg` WAL file from `start_offset`, verifying CRC32. Truncates torn tail only when writable.
fn scan_segment_from(
    path: &Path,
    seg_id: u32,
    start_offset: u64,
    truncate_torn: bool,
    index: &mut HashMap<Oid, ObjLoc>,
) -> io::Result<(u64, Vec<(Oid, ObjLoc)>)> {
    let mut file = if truncate_torn {
        OpenOptions::new().read(true).write(true).open(path)?
    } else {
        File::open(path)?
    };
    let file_len = file.metadata()?.len();
    let mut offset = start_offset;
    let mut records = Vec::new();
    let mut hdr = [0u8; RECORD_HEADER_LEN];
    let mut payload = Vec::new();

    while offset + RECORD_HEADER_LEN as u64 <= file_len {
        file.seek(SeekFrom::Start(offset))?;
        if file.read_exact(&mut hdr).is_err() {
            break;
        }
        if hdr[0..4] != RECORD_MAGIC {
            if truncate_torn {
                log::warn!("seg-{seg_id:06}: invalid magic at offset {offset}, truncating tail");
            }
            break;
        }
        let Ok(kind) = ObjKind::from_u8(hdr[4]) else {
            break;
        };
        let flags = hdr[5];
        let oid = Oid::from_bytes(&hdr[8..28]).unwrap();
        let raw_len = u32::from_le_bytes(hdr[28..32].try_into().unwrap());
        let stored_len = u32::from_le_bytes(hdr[32..36].try_into().unwrap());
        let expected_crc = u32::from_le_bytes(hdr[36..40].try_into().unwrap());
        let payload_offset = offset + RECORD_HEADER_LEN as u64;
        if payload_offset + u64::from(stored_len) > file_len {
            if truncate_torn {
                log::warn!("seg-{seg_id:06}: truncated record at offset {offset}, truncating tail");
            }
            break;
        }
        payload.resize(stored_len as usize, 0);
        if file.read_exact(&mut payload).is_err() {
            break;
        }
        let actual_crc = record_crc(kind as u8, flags, &oid, raw_len, stored_len, &payload);
        if actual_crc != expected_crc {
            if truncate_torn {
                log::warn!("seg-{seg_id:06}: CRC mismatch at offset {offset}, truncating tail");
            }
            break;
        }
        let loc = ObjLoc {
            seg_id,
            payload_offset,
            stored_len,
            raw_len,
            kind,
            flags,
        };
        index.insert(oid, loc);
        records.push((oid, loc));
        offset = payload_offset + u64::from(stored_len);
    }

    if truncate_torn && offset < file_len {
        file.set_len(offset)?;
        file.sync_all()?;
    }
    Ok((offset, records))
}

fn recover_segment(
    path: &Path,
    seg_id: u32,
    index: &mut HashMap<Oid, ObjLoc>,
) -> io::Result<(u64, Vec<(Oid, ObjLoc)>)> {
    scan_segment_from(path, seg_id, 0, true, index)
}

impl ObjectStore {
    pub fn open(objects_dir: &Path, base_git_dir: Option<&Path>) -> io::Result<ObjectStore> {
        Self::open_mode(objects_dir, base_git_dir, false)
    }

    /// Strict read-only open (for cross-node HFAI runners, `git archive`, `git grep`, and `givd --readonly`).
    pub fn open_readonly(objects_dir: &Path, base_git_dir: Option<&Path>) -> io::Result<ObjectStore> {
        Self::open_mode(objects_dir, base_git_dir, true)
    }

    /// Strict read-only open backed solely by an existing Git repository (used for read-only submodule ODBs).
    pub fn open_git_readonly(git_dir: &Path) -> io::Result<ObjectStore> {
        Self::open_mode_with_slots(
            Path::new(""),
            Some(git_dir),
            true,
            slots_for_min(128),
            128,
        )
    }

    fn open_mode(objects_dir: &Path, base_git_dir: Option<&Path>, readonly: bool) -> io::Result<ObjectStore> {
        Self::open_mode_with_slots(
            objects_dir,
            base_git_dir,
            readonly,
            slots_for_min(DEFAULT_MIN_ODB_SLOTS),
            DEFAULT_MIN_ODB_SLOTS,
        )
    }

    fn open_mode_with_slots(
        objects_dir: &Path,
        base_git_dir: Option<&Path>,
        readonly: bool,
        base_slots: gix::odb::store::init::Slots,
        base_min_slots: usize,
    ) -> io::Result<ObjectStore> {
        let writer_lock = if !readonly {
            fs::create_dir_all(objects_dir)?;
            Some(acquire_writer_lock(objects_dir)?)
        } else {
            None
        };
        Self::open_locked(objects_dir, base_git_dir, writer_lock, base_slots, base_min_slots)
    }

    // Check initialization preconditions under the very same lock used for
    // recovery. A rejected init must not even open or repair existing packs.
    pub(crate) fn open_new(repo_dir: &Path, base_git_dir: Option<&Path>) -> io::Result<Self> {
        let objects = repo_dir.join("objects");
        fs::create_dir_all(&objects)?;
        let lock = acquire_writer_lock(&objects)?;
        if repo_dir.join("config.json").try_exists()? || repo_dir.join("meta/events.jsonl").try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "repository {} already initialized; use import-git to update refs",
                    repo_dir.display()
                ),
            ));
        }
        Self::open_locked(
            &objects,
            base_git_dir,
            Some(lock),
            slots_for_min(DEFAULT_MIN_ODB_SLOTS),
            DEFAULT_MIN_ODB_SLOTS,
        )
    }

    fn open_locked(
        objects_dir: &Path,
        base_git_dir: Option<&Path>,
        writer_lock: Option<WriterLock>,
        base_slots: gix::odb::store::init::Slots,
        base_min_slots: usize,
    ) -> io::Result<ObjectStore> {
        let readonly = writer_lock.is_none();
        let (base_git, base_git_exclude) = match base_git_dir {
            Some(p) => {
                let (bg, excl) = BaseGit::open(p, base_slots, base_min_slots)?;
                (Some(bg), Some(excl))
            }
            None => (None, None),
        };

        // Load atomic manifest.json if present (fallback to directory scan + legacy retired.json).
        let existing_manifest = read_manifest_result(objects_dir)?;
        if !readonly && existing_manifest.is_some() {
            // A previous writer may have installed this generation without
            // confirming durability. Do not retire its predecessor yet.
            crate::transaction::sync_dir(objects_dir)?;
        }
        let mut manifest_gen = existing_manifest.as_ref().map_or(1, |m| m.generation);
        let mut retired = existing_manifest
            .as_ref()
            .map(|m| m.retired.clone())
            .unwrap_or_else(|| read_legacy_retired(objects_dir));
        let mut manifest_dirty = existing_manifest.is_none();

        if !readonly && !retired.is_empty() {
            let now = unix_now();
            let mut keep_ret = Vec::new();
            for r in retired {
                if r.retire_after <= now {
                    let seg_ok = remove_file_ok(&seg_path(objects_dir, r.seg_id));
                    let idx_ok = remove_file_ok(&idx_path(objects_dir, r.seg_id));
                    if seg_ok && idx_ok {
                        manifest_dirty = true;
                    } else {
                        keep_ret.push(r);
                    }
                } else {
                    keep_ret.push(r);
                }
            }
            retired = keep_ret;
        }
        let retired_ids: HashSet<u32> = retired.iter().map(|r| r.seg_id).collect();
        let max_retired_id = retired_ids.iter().copied().max().unwrap_or(0);

        let mut seg_ids = match &existing_manifest {
            Some(m) => {
                let mut ids: Vec<u32> = m
                    .segments
                    .iter()
                    .copied()
                    .filter(|id| !retired_ids.contains(id) && seg_path(objects_dir, *id).exists())
                    .collect();
                // Also include any higher segment created right before an unclean crash.
                let max_listed = ids.iter().copied().max().unwrap_or(0);
                for disk_id in scan_dir_segments(objects_dir, &retired_ids)? {
                    if disk_id > max_listed && !ids.contains(&disk_id) {
                        ids.push(disk_id);
                        manifest_dirty = true;
                    }
                }
                ids.sort_unstable();
                ids
            }
            None => scan_dir_segments(objects_dir, &retired_ids)?,
        };

        let mut index = HashMap::new();
        let mut sealed_indices: Vec<Arc<SealedIndex>> = Vec::new();
        let mut segments = HashMap::new();
        let mut seg_scanned = HashMap::new();
        let mut active_id = max_retired_id + 1;
        let mut active_offset = 0u64;
        let mut active_records = Vec::new();

        for (i, &seg_id) in seg_ids.iter().enumerate() {
            let sp = seg_path(objects_dir, seg_id);
            let ip = idx_path(objects_dir, seg_id);
            let is_last = i + 1 == seg_ids.len();
            let seg_len = fs::metadata(&sp)?.len();
            if readonly {
                if ip.exists() {
                    match open_or_load_idx(&ip, seg_id, &mut index) {
                        Ok(LoadedIdx::V2(sealed)) => {
                            let idx_end = sealed.max_end;
                            sealed_indices.push(sealed);
                            if seg_len > idx_end {
                                let (off, _) = scan_segment_from(&sp, seg_id, idx_end, false, &mut index)?;
                                seg_scanned.insert(seg_id, off);
                            } else {
                                seg_scanned.insert(seg_id, idx_end);
                            }
                        }
                        Ok(LoadedIdx::V1 { max_end: idx_end }) => {
                            if seg_len > idx_end {
                                let (off, _) = scan_segment_from(&sp, seg_id, idx_end, false, &mut index)?;
                                seg_scanned.insert(seg_id, off);
                            } else {
                                seg_scanned.insert(seg_id, idx_end);
                            }
                        }
                        Err(_) => {
                            let (off, _) = scan_segment_from(&sp, seg_id, 0, false, &mut index)?;
                            seg_scanned.insert(seg_id, off);
                        }
                    }
                } else {
                    let (off, _) = scan_segment_from(&sp, seg_id, 0, false, &mut index)?;
                    seg_scanned.insert(seg_id, off);
                }
            } else if ip.exists() {
                let mut need_rebuild = false;
                match open_or_load_idx(&ip, seg_id, &mut index) {
                    Ok(LoadedIdx::V2(sealed)) if seg_len <= sealed.max_end => {
                        sealed_indices.push(sealed);
                    }
                    Ok(LoadedIdx::V1 { max_end }) if seg_len <= max_end => {}
                    _ => {
                        need_rebuild = true;
                    }
                }
                if need_rebuild {
                    let mut rebuilt = HashMap::new();
                    let (_, recs) = recover_segment(&sp, seg_id, &mut rebuilt)?;
                    if let Ok(sealed) = install_idx_file(objects_dir, seg_id, &recs) {
                        crate::transaction::sync_dir(objects_dir)?;
                        sealed_indices.push(sealed);
                    } else {
                        index.extend(rebuilt);
                    }
                }
                if is_last {
                    active_id = seg_id.max(max_retired_id) + 1;
                }
            } else {
                let mut seg_map = HashMap::new();
                let (off, recs) = recover_segment(&sp, seg_id, &mut seg_map)?;
                if is_last {
                    index.extend(seg_map);
                    active_id = seg_id;
                    active_offset = off;
                    active_records = recs;
                } else if let Ok(sealed) = install_idx_file(objects_dir, seg_id, &recs) {
                    crate::transaction::sync_dir(objects_dir)?;
                    sealed_indices.push(sealed);
                } else {
                    index.extend(seg_map);
                }
            }
            segments.insert(seg_id, Arc::new(File::open(&sp)?));
        }
        // Probe newest sealed segments first.
        sealed_indices.sort_unstable_by(|a, b| b.seg_id.cmp(&a.seg_id));

        let writer = if readonly {
            None
        } else {
            let active_path = seg_path(objects_dir, active_id);
            let created_active = !active_path.exists();
            let mut active_file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&active_path)?;
            if created_active || manifest_dirty {
                crate::transaction::sync_dir(objects_dir)?;
            }
            active_file.seek(SeekFrom::Start(active_offset))?;
            if !segments.contains_key(&active_id) {
                segments.insert(active_id, Arc::new(File::open(&active_path)?));
            }
            if !seg_ids.contains(&active_id) {
                seg_ids.push(active_id);
                seg_ids.sort_unstable();
                manifest_dirty = true;
            }
            if manifest_dirty {
                manifest_gen = manifest_gen.max(1);
                write_manifest(
                    objects_dir,
                    &SegmentManifest {
                        version: 1,
                        generation: manifest_gen,
                        segments: seg_ids.clone(),
                        retired,
                    },
                )?;
            }
            Some(ActiveWriter {
                seg_id: active_id,
                file: active_file,
                offset: active_offset,
                records: active_records,
            })
        };

        Ok(ObjectStore {
            objects_dir: objects_dir.to_path_buf(),
            readonly,
            _writer_lock: writer_lock,
            base_git,
            base_git_exclude,
            index: RwLock::new(index),
            sealed_indices: RwLock::new(sealed_indices),
            idx_cache: RwLock::new(IndexCache::default()),
            segments: RwLock::new(segments),
            seg_scanned: Mutex::new(seg_scanned),
            manifest_gen: AtomicU64::new(manifest_gen),
            writer: Mutex::new(writer),
            gc_lock: Mutex::new(()),
            gc_tx: RwLock::new(()),
            gc_publish: RwLock::new(()),
            gc_scans: AtomicUsize::new(0),
            gc_inflight: Mutex::new(Vec::new()),
            cache_clock: AtomicU64::new(1),
            commits: RwLock::new(HashMap::new()),
            trees: RwLock::new(HashMap::new()),
            gitignores: RwLock::new(HashMap::new()),
            sizes: RwLock::new(SizeCache::default()),
            blobs: Mutex::new(BlobCacheState::default()),
            large_blob: Mutex::new(None),
            written_objects: AtomicU64::new(0),
            written_bytes: AtomicU64::new(0),
        })
    }

    /// Incrementally loads newly appended segments/records written by another node/primary givd
    /// on shared storage (3FS/Weka), and atomically switches to a new generation when primary compacts
    /// via `objects/manifest.json`. Safe for cross-node read-only clients.
    pub fn refresh(&self) -> io::Result<usize> {
        if !self.readonly || !self.objects_dir.exists() {
            return Ok(0);
        }
        // Serialize concurrent refreshes so generation transitions and segment scans never race or downgrade.
        let mut scanned = self.seg_scanned.lock().unwrap();

        for attempt in 0..3 {
            let manifest = read_manifest_result(&self.objects_dir)?;
            let prev_gen = self.manifest_gen.load(AtomOrd::Acquire);

            // Atomic generation switch: primary compacted segments; rebuild index cleanly from manifest.segments.
            if let Some(ref m) = manifest {
                if m.generation > prev_gen {
                    let mut new_index = HashMap::new();
                    let mut new_sealed: Vec<Arc<SealedIndex>> = Vec::new();
                    let mut new_segs = HashMap::new();
                    let mut new_scanned = HashMap::new();
                    let retired_ids: HashSet<u32> = m.retired.iter().map(|r| r.seg_id).collect();
                    let mut live_ids: Vec<u32> = m
                        .segments
                        .iter()
                        .copied()
                        .filter(|id| !retired_ids.contains(id))
                        .collect();
                    let max_listed = live_ids.iter().copied().max().unwrap_or(0);
                    if let Ok(disk_ids) = scan_dir_segments(&self.objects_dir, &retired_ids) {
                        for id in disk_ids {
                            if id > max_listed && !live_ids.contains(&id) {
                                live_ids.push(id);
                            }
                        }
                    }
                    live_ids.sort_unstable();
                    let mut missing_seg: Option<u32> = None;
                    for seg_id in live_ids {
                        let sp = seg_path(&self.objects_dir, seg_id);
                        let Ok(meta) = fs::metadata(&sp) else {
                            missing_seg = Some(seg_id);
                            break;
                        };
                        let Ok(f) = File::open(&sp) else {
                            missing_seg = Some(seg_id);
                            break;
                        };
                        let cur_len = meta.len();
                        let ip = idx_path(&self.objects_dir, seg_id);
                        let off = if ip.exists() {
                            match open_or_load_idx(&ip, seg_id, &mut new_index) {
                                Ok(LoadedIdx::V2(sealed)) => {
                                    let idx_end = sealed.max_end;
                                    new_sealed.push(sealed);
                                    if cur_len > idx_end {
                                        let (tail_off, _) =
                                            scan_segment_from(&sp, seg_id, idx_end, false, &mut new_index)?;
                                        tail_off
                                    } else {
                                        idx_end
                                    }
                                }
                                Ok(LoadedIdx::V1 { max_end: idx_end }) => {
                                    if cur_len > idx_end {
                                        let (tail_off, _) =
                                            scan_segment_from(&sp, seg_id, idx_end, false, &mut new_index)?;
                                        tail_off
                                    } else {
                                        idx_end
                                    }
                                }
                                Err(_) => {
                                    let (off, _) = scan_segment_from(&sp, seg_id, 0, false, &mut new_index)?;
                                    off
                                }
                            }
                        } else {
                            let (off, _) = scan_segment_from(&sp, seg_id, 0, false, &mut new_index)?;
                            off
                        };
                        new_segs.insert(seg_id, Arc::new(f));
                        new_scanned.insert(seg_id, off);
                    }
                    if let Some(seg_id) = missing_seg {
                        if attempt < 2 {
                            continue;
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!(
                                "manifest gen {} references missing segment seg-{seg_id:06}.gseg",
                                m.generation
                            ),
                        ));
                    }
                    new_sealed.sort_unstable_by(|a, b| b.seg_id.cmp(&a.seg_id));
                    let count = new_index.len()
                        + new_sealed.iter().map(|s| s.count as usize).sum::<usize>();
                    {
                        let mut segs = self.segments.write().unwrap();
                        *segs = new_segs;
                        *self.index.write().unwrap() = new_index;
                        *self.sealed_indices.write().unwrap() = new_sealed;
                        *scanned = new_scanned;
                        self.switch_index_generation(m.generation);
                    }
                    return Ok(count);
                }
            }

            let seg_ids = match &manifest {
                Some(m) => {
                    let retired_ids: HashSet<u32> = m.retired.iter().map(|r| r.seg_id).collect();
                    let mut ids: Vec<u32> = m
                        .segments
                        .iter()
                        .copied()
                        .filter(|id| !retired_ids.contains(id))
                        .collect();
                    let max_listed = ids.iter().copied().max().unwrap_or(0);
                    if let Ok(disk_ids) = scan_dir_segments(&self.objects_dir, &retired_ids) {
                        for id in disk_ids {
                            if id > max_listed && !ids.contains(&id) {
                                ids.push(id);
                            }
                        }
                    }
                    ids.sort_unstable();
                    ids
                }
                None => {
                    let retired_ids: HashSet<u32> = read_legacy_retired(&self.objects_dir)
                        .into_iter()
                        .map(|r| r.seg_id)
                        .collect();
                    scan_dir_segments(&self.objects_dir, &retired_ids)?
                }
            };

            let mut added = 0usize;
            for seg_id in seg_ids {
                let sp = seg_path(&self.objects_dir, seg_id);
                let Ok(meta) = fs::metadata(&sp) else { continue };
                let cur_len = meta.len();
                let prev_off = scanned.get(&seg_id).copied().unwrap_or(0);
                if cur_len <= prev_off && self.segments.read().unwrap().contains_key(&seg_id) {
                    continue;
                }
                let ip = idx_path(&self.objects_dir, seg_id);
                let mut batch = HashMap::new();
                let mut new_sealed_opt: Option<Arc<SealedIndex>> = None;
                let new_off = if prev_off == 0 && ip.exists() {
                    match open_or_load_idx(&ip, seg_id, &mut batch) {
                        Ok(LoadedIdx::V2(sealed)) => {
                            let idx_end = sealed.max_end;
                            added += sealed.count as usize;
                            new_sealed_opt = Some(sealed);
                            if cur_len > idx_end {
                                let (tail_off, _) = scan_segment_from(&sp, seg_id, idx_end, false, &mut batch)?;
                                tail_off
                            } else {
                                idx_end
                            }
                        }
                        Ok(LoadedIdx::V1 { max_end: idx_end }) => {
                            if cur_len > idx_end {
                                let (tail_off, _) = scan_segment_from(&sp, seg_id, idx_end, false, &mut batch)?;
                                tail_off
                            } else {
                                idx_end
                            }
                        }
                        Err(_) => {
                            let (off, _) = scan_segment_from(&sp, seg_id, prev_off, false, &mut batch)?;
                            off
                        }
                    }
                } else {
                    let (off, _) = scan_segment_from(&sp, seg_id, prev_off, false, &mut batch)?;
                    off
                };
                if !self.segments.read().unwrap().contains_key(&seg_id) {
                    if let Ok(f) = File::open(&sp) {
                        self.segments.write().unwrap().insert(seg_id, Arc::new(f));
                    } else {
                        continue;
                    }
                }
                if let Some(sealed) = new_sealed_opt {
                    let mut list = self.sealed_indices.write().unwrap();
                    list.retain(|s| s.seg_id != seg_id);
                    list.push(sealed);
                    list.sort_unstable_by(|a, b| b.seg_id.cmp(&a.seg_id));
                }
                if !batch.is_empty() {
                    added += batch.len();
                    self.index.write().unwrap().extend(batch);
                }
                scanned.insert(seg_id, new_off);
            }
            return Ok(added);
        }
        Ok(0)
    }

    fn with_base_git_retry<T>(
        &self,
        f: impl FnMut(&gix::Repository) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        match &self.base_git {
            Some(base) => base.with_repo_retry(f),
            None => Ok(None),
        }
    }

    /// Fast read-only membership check against already-loaded `base_git` pack indices (no disk refresh).
    /// Used by `put_object` to deduplicate against baseline packs without triggering `read_dir` on every miss.
    fn has_in_base_git_cached(&self, oid: &Oid) -> bool {
        let Some(base) = self.base_git.as_ref() else {
            return false;
        };
        base.with_dedup_repo(|repo| repo.try_find_header(gix::ObjectId::from(*oid)).ok().flatten().is_some())
    }

    // Serialize generation changes with the check and insertion. A reader
    // may finish using an old segment but must not repopulate the new index
    // cache with a location GC has retired.
    fn switch_index_generation(&self, generation: u64) {
        let mut cache = self.idx_cache.write().unwrap();
        cache.clear();
        self.manifest_gen.store(generation, AtomOrd::Release);
    }

    fn cache_sealed_location(&self, generation: u64, oid: Oid, loc: ObjLoc) {
        #[cfg(test)]
        publication_tests::before_cache_insert();
        let mut cache = self.idx_cache.write().unwrap();
        if self.manifest_gen.load(AtomOrd::Acquire) == generation {
            cache.insert(oid, loc);
        }
    }

    /// Resolves `oid` across active in-memory index, hot 2-gen cache, and disk-backed `.gidx` v2 fanout indices.
    fn lookup_slab_loc(&self, oid: &Oid) -> Option<ObjLoc> {
        if let Some(loc) = self.index.read().unwrap().get(oid).copied() {
            return Some(loc);
        }
        if let Some(loc) = self.idx_cache.read().unwrap().get(oid) {
            return Some(loc);
        }
        let gen = self.manifest_gen.load(AtomOrd::Acquire);
        let sealed_snapshot: Vec<Arc<SealedIndex>> = self.sealed_indices.read().unwrap().clone();
        for sealed in &sealed_snapshot {
            if let Ok(Some(loc)) = sealed.lookup(oid) {
                self.cache_sealed_location(gen, *oid, loc);
                return Some(loc);
            }
        }
        None
    }

    /// Atomically resolves `(ObjLoc, Arc<File>)` under `segments` read lock so compaction cannot
    /// drop the segment handle between index lookup and file-handle retrieval.
    fn lookup_slab_with_file(&self, oid: &Oid) -> Option<(ObjLoc, Arc<File>)> {
        let gen = self.manifest_gen.load(AtomOrd::Acquire);
        let segs = self.segments.read().unwrap();
        if let Some(loc) = self.index.read().unwrap().get(oid).copied() {
            return segs.get(&loc.seg_id).cloned().map(|f| (loc, f));
        }
        if let Some(loc) = self.idx_cache.read().unwrap().get(oid) {
            if let Some(f) = segs.get(&loc.seg_id).cloned() {
                return Some((loc, f));
            }
        }
        let found = {
            let sealed_list = self.sealed_indices.read().unwrap();
            let mut hit = None;
            for sealed in sealed_list.iter() {
                if let Ok(Some(loc)) = sealed.lookup(oid) {
                    if let Some(f) = segs.get(&loc.seg_id).cloned() {
                        hit = Some((loc, f));
                        break;
                    }
                }
            }
            hit
        };
        drop(segs);
        if let Some((loc, ref _f)) = found {
            self.cache_sealed_location(gen, *oid, loc);
        }
        found
    }

    pub fn has_in_slab(&self, oid: &Oid) -> bool {
        self.lookup_slab_loc(oid).is_some()
    }

    fn base_header(&self, oid: &Oid) -> io::Result<Option<gix::odb::find::Header>> {
        self.with_base_git_retry(|repo| {
            repo.try_find_header(gix::ObjectId::from(*oid))
                .map_err(io::Error::other)
        })
    }

    pub fn has_object(&self, oid: &Oid) -> io::Result<bool> {
        if self.has_in_slab(oid) {
            return Ok(true);
        }
        Ok(self.base_header(oid)?.is_some())
    }

    /// Computes delta chain depth for an existing slab object (0 for full/base_git objects).
    fn delta_chain_depth(&self, oid: &Oid) -> usize {
        let mut cur = *oid;
        for depth in 0..MAX_DELTA_CHAIN {
            let Some((loc, file)) = self.lookup_slab_with_file(&cur) else {
                return depth;
            };
            if loc.flags & FLAG_DELTA == 0 {
                return depth;
            }
            let mut stored = vec![0u8; loc.stored_len as usize];
            if crate::sys::read_exact_at(&file, &mut stored, loc.payload_offset).is_err() {
                return MAX_DELTA_CHAIN;
            }
            let payload = if loc.flags & FLAG_ZLIB != 0 {
                let mut dec = ZlibDecoder::new(&stored[..]);
                let mut out = Vec::new();
                if dec.read_to_end(&mut out).is_err() {
                    return MAX_DELTA_CHAIN;
                }
                out
            } else {
                stored
            };
            if payload.len() < 20 {
                return MAX_DELTA_CHAIN;
            }
            let Ok(base) = Oid::from_bytes(&payload[..20]) else {
                return MAX_DELTA_CHAIN;
            };
            cur = base;
        }
        MAX_DELTA_CHAIN
    }

    /// Writes a canonical Git object into the append-only pack segment (deduplicated, 0 loose files).
    pub fn put_object(&self, kind: ObjKind, raw: &[u8]) -> io::Result<Oid> {
        self.put_object_with_delta(kind, raw, None)
    }

    /// Writes a canonical Git object, optionally delta-compressed against `base_oid` when smaller.
    pub fn put_object_with_delta(&self, kind: ObjKind, raw: &[u8], base_oid: Option<&Oid>) -> io::Result<Oid> {
        let oid = Oid::hash_git_object(kind, raw);
        let gc_active = self.gc_scans.load(AtomOrd::Acquire) > 0;
        if !gc_active && self.has_in_slab(&oid) {
            return Ok(oid);
        }
        // `base_git` is never collected by slab GC; if it lives there and not in the slab, no slab write is needed.
        if self.has_in_base_git_cached(&oid) && (!gc_active || !self.has_in_slab(&oid)) {
            return Ok(oid);
        }
        let (flags, stored_buf) = self.encode_record_payload(kind, raw, base_oid.filter(|base| **base != oid))?;
        self.put_encoded_with_oid(kind, oid, raw.len(), flags, &stored_buf)?;
        Ok(oid)
    }

    fn encode_record_payload(&self, kind: ObjKind, raw: &[u8], base_oid: Option<&Oid>) -> io::Result<(u8, Vec<u8>)> {
        if kind == ObjKind::Blob && (BLOCK_BLOB_MIN..=crate::delta::MAX_BLOCK_BLOB).contains(&raw.len()) {
            if let Some(base) = base_oid {
                if matches!(self.object_header(base), Ok((ObjKind::Blob, len)) if len >= BLOCK_BLOB_MIN as u64 && len <= crate::delta::MAX_BLOCK_BLOB as u64)
                    && self.delta_chain_depth(base) + 1 < MAX_DELTA_CHAIN
                {
                    let old = self.blob(base)?;
                    if let Some(delta) = crate::delta::encode_blocks(&old, raw) {
                        let mut combined = Vec::with_capacity(20 + delta.len());
                        combined.extend_from_slice(base.as_bytes());
                        combined.extend_from_slice(&delta);
                        return compress_delta_payload(&combined);
                    }
                }
            }
        }
        let (mut best_flags, mut best_buf): (u8, Vec<u8>) = if raw.len() >= COMPRESS_MIN_BYTES {
            let mut enc = ZlibEncoder::new(Vec::with_capacity(raw.len() / 2 + 16), Compression::fast());
            enc.write_all(raw)?;
            let compressed = enc.finish()?;
            if compressed.len() < raw.len() {
                (FLAG_ZLIB, compressed)
            } else {
                (0, raw.to_vec())
            }
        } else {
            (0, raw.to_vec())
        };

        if let Some(base) = base_oid {
            if matches!(kind, ObjKind::Blob | ObjKind::Tree)
                && raw.len() >= 128
                && raw.len() <= DELTA_MAX_OBJ_BYTES
                && self.delta_chain_depth(base) + 1 < MAX_DELTA_CHAIN
            {
                if let Ok((bkind, base_raw)) = self.read_raw_depth(base, 0) {
                    if bkind == kind {
                        if let Some(delta_bytes) = crate::delta::encode_delta(&base_raw, raw) {
                            let mut combined = Vec::with_capacity(20 + delta_bytes.len());
                            combined.extend_from_slice(base.as_bytes());
                            combined.extend_from_slice(&delta_bytes);
                            let (dflags, dbuf) = if combined.len() >= COMPRESS_MIN_BYTES {
                                let mut enc = ZlibEncoder::new(
                                    Vec::with_capacity(combined.len() / 2 + 16),
                                    Compression::fast(),
                                );
                                enc.write_all(&combined)?;
                                let compressed = enc.finish()?;
                                if compressed.len() < combined.len() {
                                    (FLAG_DELTA | FLAG_ZLIB, compressed)
                                } else {
                                    (FLAG_DELTA, combined)
                                }
                            } else {
                                (FLAG_DELTA, combined)
                            };
                            if dbuf.len() + 32 <= best_buf.len()
                                && dbuf.len().saturating_mul(100) <= best_buf.len().saturating_mul(85)
                            {
                                best_flags = dflags;
                                best_buf = dbuf;
                            }
                        }
                    }
                }
            }
        }
        Ok((best_flags, best_buf))
    }

    /// Writes an object whose canonical OID is already known, directly into the pack slab.
    pub fn put_object_with_oid(&self, kind: ObjKind, oid: Oid, raw: &[u8]) -> io::Result<()> {
        if self.gc_scans.load(AtomOrd::Acquire) == 0 && self.has_in_slab(&oid) {
            return Ok(());
        }
        let (flags, stored_buf) = self.encode_record_payload(kind, raw, None)?;
        self.put_encoded_with_oid(kind, oid, raw.len(), flags, &stored_buf)
    }

    fn put_encoded_with_oid(
        &self,
        kind: ObjKind,
        oid: Oid,
        raw_byte_len: usize,
        flags: u8,
        stored_buf: &[u8],
    ) -> io::Result<()> {
        let raw_len = u32::try_from(raw_byte_len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "object exceeds 4 GiB"))?;
        let stored_len = u32::try_from(stored_buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "stored record exceeds 4 GiB"))?;
        let crc = record_crc(kind as u8, flags, &oid, raw_len, stored_len, stored_buf);

        let mut hdr = [0u8; RECORD_HEADER_LEN];
        hdr[0..4].copy_from_slice(&RECORD_MAGIC);
        hdr[4] = kind as u8;
        hdr[5] = flags;
        hdr[8..28].copy_from_slice(oid.as_bytes());
        hdr[28..32].copy_from_slice(&raw_len.to_le_bytes());
        hdr[32..36].copy_from_slice(&stored_len.to_le_bytes());
        hdr[36..40].copy_from_slice(&crc.to_le_bytes());

        let mut writer_guard = self.writer.lock().unwrap();
        let writer = writer_guard
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "object store is read-only or sealed"))?;
        // Re-check under writer lock (mutually exclusive with `compact_locked`). If a GC scan is active,
        // pin the deduplicated OID in `gc_inflight` so GC cannot reclaim it before our caller publishes a root!
        if self.has_in_slab(&oid) {
            if self.gc_scans.load(AtomOrd::Acquire) > 0 {
                let mut inflight = self.gc_inflight.lock().unwrap();
                if self.gc_scans.load(AtomOrd::Acquire) > 0 {
                    inflight.push(oid);
                }
            }
            return Ok(());
        }

        if writer.offset >= SEGMENT_ROTATE_BYTES && !writer.records.is_empty() {
            writer.file.sync_data()?;
            let sealed_seg_id = writer.seg_id;
            let sealed_idx = write_idx_file(&self.objects_dir, sealed_seg_id, &writer.records)?;
            let next_id = writer.seg_id + 1;
            let next_path = seg_path(&self.objects_dir, next_id);
            let next_file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&next_path)?;
            crate::transaction::sync_dir(&self.objects_dir)?;
            let next_reader = Arc::new(File::open(&next_path)?);
            let mut live: Vec<u32> = self.segments.read().unwrap().keys().copied().collect();
            if !live.contains(&next_id) {
                live.push(next_id);
            }
            live.sort_unstable();
            let retired = read_manifest_result(&self.objects_dir)?
                .map(|m| m.retired)
                .unwrap_or_default();
            let late_error = install_manifest(
                &self.objects_dir,
                &SegmentManifest {
                    version: 1,
                    generation: self.manifest_gen.load(AtomOrd::Acquire),
                    segments: live,
                    retired,
                },
            )?;
            {
                let mut segs = self.segments.write().unwrap();
                segs.insert(next_id, next_reader);
                let mut active_idx = self.index.write().unwrap();
                let mut sealed_list = self.sealed_indices.write().unwrap();
                sealed_list.insert(0, sealed_idx);
                active_idx.retain(|_, loc| loc.seg_id != sealed_seg_id);
            }
            writer.seg_id = next_id;
            writer.file = next_file;
            writer.offset = 0;
            writer.records.clear();
            if let Some(error) = late_error {
                writer_guard.take();
                return Err(error);
            }
            sync_manifest(&self.objects_dir)?;
        }

        let rec_start = writer.offset;
        let payload_offset = rec_start + RECORD_HEADER_LEN as u64;
        let mut frame = Vec::with_capacity(RECORD_HEADER_LEN + stored_buf.len());
        frame.extend_from_slice(&hdr);
        frame.extend_from_slice(stored_buf);
        if let Err(e) = crate::sys::write_all_at(&writer.file, &frame, rec_start) {
            let _ = writer.file.set_len(rec_start);
            return Err(e);
        }
        writer.offset = rec_start + frame.len() as u64;

        let loc = ObjLoc {
            seg_id: writer.seg_id,
            payload_offset,
            stored_len,
            raw_len,
            kind,
            flags,
        };
        writer.records.push((oid, loc));
        self.index.write().unwrap().insert(oid, loc);
        if self.gc_scans.load(AtomOrd::Acquire) > 0 {
            let mut inflight = self.gc_inflight.lock().unwrap();
            if self.gc_scans.load(AtomOrd::Acquire) > 0 {
                inflight.push(oid);
            }
        }
        self.sizes.write().unwrap().insert(oid, u64::from(raw_len));
        self.written_objects.fetch_add(1, AtomOrd::Relaxed);
        self.written_bytes.fetch_add(frame.len() as u64, AtomOrd::Relaxed);
        Ok(())
    }

    pub fn sync_slab(&self) -> io::Result<()> {
        let writer = self.writer.lock().unwrap();
        if let Some(w) = writer.as_ref() {
            w.file.sync_data()?;
        } else if !self.readonly {
            return Err(io::Error::other("object store is sealed; reopen before publishing"));
        }
        crate::transaction::sync_dir(&self.objects_dir)
    }

    pub fn seal_on_shutdown(&self) -> io::Result<()> {
        let mut writer = self.writer.lock().unwrap();
        if let Some(w) = writer.take() {
            w.file.sync_all()?;
            if !w.records.is_empty() {
                write_idx_file(&self.objects_dir, w.seg_id, &w.records)?;
            }
        }
        Ok(())
    }

    /// Returns the number of bytes written in the currently active (unsealed) segment.
    pub fn active_segment_bytes(&self) -> u64 {
        self.writer
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |w| w.offset)
    }

    /// Unlinks any previously retired segments whose grace period has elapsed and atomically updates `manifest.json`.
    pub fn sweep_retired(&self) -> io::Result<usize> {
        if self.readonly {
            return Ok(0);
        }
        let writer = self.writer.lock().unwrap();
        if writer.is_none() {
            return Err(io::Error::other("object store is sealed; reopen before sweeping"));
        }
        let manifest = match read_manifest_result(&self.objects_dir)? {
            Some(m) => m,
            None => {
                let mut live: Vec<u32> = self.segments.read().unwrap().keys().copied().collect();
                live.sort_unstable();
                SegmentManifest {
                    version: 1,
                    generation: self.manifest_gen.load(AtomOrd::Acquire),
                    segments: live,
                    retired: read_legacy_retired(&self.objects_dir),
                }
            }
        };
        if manifest.retired.is_empty() {
            return Ok(0);
        }
        crate::transaction::sync_dir(&self.objects_dir)?;
        self.unlink_retired(manifest)
    }

    // Caller holds the writer lock and has synced the manifest that retired these files.
    fn unlink_retired(&self, mut manifest: SegmentManifest) -> io::Result<usize> {
        let now = unix_now();
        let mut remaining = Vec::new();
        let mut unlinked = 0usize;
        for r in manifest.retired {
            if r.retire_after <= now {
                let seg_ok = remove_file_ok(&seg_path(&self.objects_dir, r.seg_id));
                let idx_ok = remove_file_ok(&idx_path(&self.objects_dir, r.seg_id));
                if seg_ok && idx_ok {
                    unlinked += 1;
                } else {
                    remaining.push(r);
                }
            } else {
                remaining.push(r);
            }
        }
        if unlinked > 0 {
            manifest.retired = remaining;
            write_manifest(&self.objects_dir, &manifest)?;
        }
        Ok(unlinked)
    }

    pub fn segment_count(&self) -> usize {
        self.segments.read().unwrap().len()
    }

    pub fn retired_count(&self) -> usize {
        read_manifest(&self.objects_dir).map_or(0, |m| m.retired.len())
    }

    /// Graph import can reuse entire unpublished subtrees without re-putting
    /// each descendant. Exclude reachability scans until its ref is durable.
    #[cfg(unix)]
    pub(crate) fn begin_import(&self) -> MutexGuard<'_, ()> {
        self.gc_lock.lock().unwrap()
    }

    /// Acquires shared scan and publisher guards covering multi-step slab writes through root
    /// publication. Compaction waits for this guard before collecting its root set.
    pub fn begin_write_tx(&self) -> WriteTxGuard<'_> {
        let publisher_guard = self.gc_publish.read().unwrap();
        WriteTxGuard {
            _guard: self.gc_tx.read().unwrap(),
            _publisher_guard: publisher_guard,
        }
    }

    /// Marks the start of a GC reachability scan. Serializes concurrent GC runs, fences all pre-scan
    /// write transactions so their roots are published before scanning, and pins every slab object
    /// written or deduplicated while the returned guard is alive.
    pub fn begin_gc_scan(&self) -> GcScanGuard<'_> {
        let _gc_lock = self.gc_lock.lock().unwrap();
        let _fence = self.gc_tx.write().unwrap();
        {
            let _inflight = self.gc_inflight.lock().unwrap();
            self.gc_scans.fetch_add(1, AtomOrd::AcqRel);
        }
        drop(_fence);
        GcScanGuard {
            store: self,
            _gc_lock,
            publisher_fence: None,
        }
    }

    /// Compacts the slab keeping `keep` plus any objects written concurrently since `guard` was created.
    pub fn compact_guarded(
        &self,
        mut keep: HashSet<Oid>,
        mut guard: GcScanGuard<'_>,
        grace_secs: u64,
    ) -> io::Result<CompactReport> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "cannot compact read-only store"));
        }
        // Recovery callers freeze before collecting roots. Direct callers that
        // already supplied a keep-set still get the writer fence while copying.
        guard.freeze_publishers();
        let unlinked_retired_segments = self.sweep_retired()?;
        let mut writer_guard = self.writer.lock().unwrap();
        {
            let inflight = self.gc_inflight.lock().unwrap();
            keep.extend(inflight.iter().copied());
        }
        self.compact_locked(Some(&keep), grace_secs, unlinked_retired_segments, &mut writer_guard)
    }

    /// Rewrites live slab objects into one fresh sealed segment, atomically switches `manifest.json`
    /// to a new generation, and removes (or defers via `grace_secs`) superseded segments safely.
    /// Zero mmap corruption because all reads go through `pread` on `Arc<File>`.
    pub fn compact(&self, keep_only: Option<&HashSet<Oid>>, grace_secs: u64) -> io::Result<CompactReport> {
        if self.readonly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "cannot compact read-only store"));
        }
        let _gc_lock = self.gc_lock.lock().unwrap();
        let unlinked_retired_segments = self.sweep_retired()?;
        let mut writer_guard = self.writer.lock().unwrap();
        self.compact_locked(keep_only, grace_secs, unlinked_retired_segments, &mut writer_guard)
    }

    fn compact_locked(
        &self,
        keep_only: Option<&HashSet<Oid>>,
        grace_secs: u64,
        unlinked_retired_segments: usize,
        writer_guard: &mut Option<ActiveWriter>,
    ) -> io::Result<CompactReport> {
        let writer = writer_guard
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "object store is read-only or sealed"))?;
        writer.file.sync_all()?;

        // Collect all live entries across both active in-memory index and disk-backed sealed `.gidx` files.
        let mut old_index: HashMap<Oid, ObjLoc> = HashMap::new();
        {
            let sealed_list = self.sealed_indices.read().unwrap();
            // Iterate oldest-to-newest so newer segment locations win on duplicate OIDs.
            for sealed in sealed_list.iter().rev() {
                for (oid, loc) in sealed.iter_all()? {
                    old_index.insert(oid, loc);
                }
            }
            for (&oid, &loc) in self.index.read().unwrap().iter() {
                old_index.insert(oid, loc);
            }
        }
        let old_seg_ids: Vec<u32> = {
            let mut ids: Vec<u32> = self.segments.read().unwrap().keys().copied().collect();
            ids.sort_unstable();
            ids
        };
        let before_bytes: u64 = old_seg_ids
            .iter()
            .filter_map(|&id| fs::metadata(seg_path(&self.objects_dir, id)).ok().map(|m| m.len()))
            .sum();
        let before_objects = old_index.len();
        let before_segments = old_seg_ids.len();

        let existing_retired = match read_manifest_result(&self.objects_dir)? {
            Some(m) => m.retired,
            None => read_legacy_retired(&self.objects_dir),
        };
        let max_retired = existing_retired.iter().map(|r| r.seg_id).max().unwrap_or(0);
        let compact_id = old_seg_ids.last().copied().unwrap_or(0).max(max_retired) + 1;
        let compact_path = seg_path(&self.objects_dir, compact_id);
        let compact_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&compact_path)?;

        let mut direct_entries: Vec<(Oid, ObjLoc)> = Vec::new();
        let mut delta_entries: Vec<(Oid, ObjLoc)> = Vec::new();
        let mut reclaimed = 0usize;
        for (oid, loc) in old_index {
            if let Some(keep) = keep_only {
                if !keep.contains(&oid) {
                    reclaimed += 1;
                    continue;
                }
            }
            if matches!(loc.kind, ObjKind::Blob | ObjKind::Tree)
                && (loc.raw_len as usize) >= 128
                && (loc.raw_len as usize) <= DELTA_MAX_OBJ_BYTES
            {
                delta_entries.push((oid, loc));
            } else {
                direct_entries.push((oid, loc));
            }
        }
        // Sequential read order for non-delta objects; size-grouped order for delta candidates.
        direct_entries.sort_unstable_by_key(|&(_, loc)| (loc.seg_id, loc.payload_offset));
        delta_entries.sort_unstable_by_key(|&(_, loc)| (loc.kind as u8, loc.raw_len, loc.seg_id, loc.payload_offset));

        let mut new_records = Vec::with_capacity(direct_entries.len() + delta_entries.len());
        let mut offset = 0u64;
        let mut delta_objects = 0usize;
        let mut delta_saved_bytes = 0u64;

        let copy_res: io::Result<()> = (|| {
            let mut buf_writer = BufWriter::with_capacity(1 << 20, &compact_file);
            let mut emit_rec = |oid: Oid, kind: ObjKind, flags: u8, raw_len: u32, stored: &[u8]| -> io::Result<()> {
                let stored_len = stored.len() as u32;
                let crc = record_crc(kind as u8, flags, &oid, raw_len, stored_len, stored);
                let mut hdr = [0u8; RECORD_HEADER_LEN];
                hdr[0..4].copy_from_slice(&RECORD_MAGIC);
                hdr[4] = kind as u8;
                hdr[5] = flags;
                hdr[8..28].copy_from_slice(oid.as_bytes());
                hdr[28..32].copy_from_slice(&raw_len.to_le_bytes());
                hdr[32..36].copy_from_slice(&stored_len.to_le_bytes());
                hdr[36..40].copy_from_slice(&crc.to_le_bytes());
                let payload_offset = offset + RECORD_HEADER_LEN as u64;
                buf_writer.write_all(&hdr)?;
                buf_writer.write_all(stored)?;
                let new_loc = ObjLoc {
                    seg_id: compact_id,
                    payload_offset,
                    stored_len,
                    raw_len,
                    kind,
                    flags,
                };
                new_records.push((oid, new_loc));
                offset = payload_offset + u64::from(stored_len);
                Ok(())
            };

            // 1. Keep aligned deltas only if their base already survived in
            // this output segment. Flatten across GC holes and reordering.
            let mut emitted_large = HashSet::new();
            for (oid, loc) in &direct_entries {
                let large = loc.kind == ObjKind::Blob && loc.raw_len as usize >= BLOCK_BLOB_MIN;
                let sf = self
                    .segments
                    .read()
                    .unwrap()
                    .get(&loc.seg_id)
                    .cloned()
                    .ok_or_else(|| io::Error::other(format!("missing segment for {oid}")))?;
                let keep_delta = if large && loc.flags & FLAG_DELTA != 0 {
                    let (base, _) = Self::block_payload(loc, &sf)?;
                    emitted_large.contains(&base)
                } else {
                    false
                };
                if loc.flags & FLAG_DELTA != 0 && !keep_delta {
                    let (kind, raw) = self.read_raw_depth(oid, 0)?;
                    let (flags, stored) = compress_raw_only(&raw)?;
                    emit_rec(*oid, kind, flags, raw.len() as u32, &stored)?;
                } else {
                    let mut stored = vec![0u8; loc.stored_len as usize];
                    crate::sys::read_exact_at(&sf, &mut stored, loc.payload_offset)?;
                    emit_rec(*oid, loc.kind, loc.flags, loc.raw_len, &stored)?;
                    if keep_delta {
                        delta_objects += 1;
                        delta_saved_bytes += u64::from(loc.raw_len.saturating_sub(loc.stored_len));
                    }
                }
                if large {
                    emitted_large.insert(*oid);
                }
            }

            // 2. Sliding-window delta compression for Blobs and Trees.
            // Every base in `window` is already emitted into this compacted segment, so GC can never dangle a base.
            let mut window: std::collections::VecDeque<(Oid, ObjKind, Vec<u8>, usize)> =
                std::collections::VecDeque::with_capacity(DELTA_WINDOW);
            for (oid, _loc) in &delta_entries {
                let (kind, raw) = self.read_raw_depth(oid, 0)?;
                let (base_flags, base_stored) = compress_raw_only(&raw)?;
                let mut best_flags = base_flags;
                let mut best_stored = base_stored;
                let mut best_depth = 0usize;

                for (cand_oid, cand_kind, cand_raw, cand_depth) in window.iter().rev() {
                    if *cand_kind != kind || *cand_depth + 1 >= MAX_DELTA_CHAIN {
                        continue;
                    }
                    if let Some(d_bytes) = crate::delta::encode_delta(cand_raw, &raw) {
                        let mut combined = Vec::with_capacity(20 + d_bytes.len());
                        combined.extend_from_slice(cand_oid.as_bytes());
                        combined.extend_from_slice(&d_bytes);
                        let (df, ds) = compress_delta_payload(&combined)?;
                        if ds.len() + 24 <= best_stored.len()
                            && ds.len().saturating_mul(100) <= best_stored.len().saturating_mul(85)
                        {
                            best_flags = df;
                            best_stored = ds;
                            best_depth = *cand_depth + 1;
                        }
                    }
                }

                if best_flags & FLAG_DELTA != 0 {
                    delta_objects += 1;
                    // Recompute baseline compressed len to record accurate byte savings.
                    let (_, plain_stored) = compress_raw_only(&raw)?;
                    delta_saved_bytes += plain_stored.len().saturating_sub(best_stored.len()) as u64;
                }
                emit_rec(*oid, kind, best_flags, raw.len() as u32, &best_stored)?;

                if window.len() >= DELTA_WINDOW {
                    window.pop_front();
                }
                window.push_back((*oid, kind, raw, best_depth));
            }
            buf_writer.flush()?;
            Ok(())
        })();
        if let Err(e) = copy_res {
            let _ = fs::remove_file(&compact_path);
            return Err(e);
        }
        compact_file.sync_all()?;
        let compact_sealed = match write_idx_file(&self.objects_dir, compact_id, &new_records) {
            Ok(s) => s,
            Err(e) => {
                let _ = fs::remove_file(&compact_path);
                let _ = fs::remove_file(idx_path(&self.objects_dir, compact_id));
                return Err(e);
            }
        };

        let next_active_id = compact_id + 1;
        let next_active_path = seg_path(&self.objects_dir, next_active_id);
        let next_active_file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&next_active_path)
        {
            Ok(f) => f,
            Err(e) => {
                let _ = fs::remove_file(&compact_path);
                let _ = fs::remove_file(idx_path(&self.objects_dir, compact_id));
                return Err(e);
            }
        };
        // Track even zero-grace retirements until the new name is durable.
        // Recovery can then finish an interrupted immediate sweep.
        let mut retired = existing_retired;
        let retire_after = unix_now().saturating_add(grace_secs as i64);
        let mut deferred_segments = 0;
        for &old_id in &old_seg_ids {
            if !retired.iter().any(|r| r.seg_id == old_id) {
                retired.push(RetiredSegment {
                    seg_id: old_id,
                    retire_after,
                });
                deferred_segments += usize::from(grace_secs > 0);
            }
        }
        let new_gen = self.manifest_gen.load(AtomOrd::Acquire) + 1;
        let manifest = SegmentManifest {
            version: 1,
            generation: new_gen,
            segments: vec![compact_id, next_active_id],
            retired,
        };
        let publish = || -> io::Result<_> {
            crate::transaction::sync_dir(&self.objects_dir)?;
            let compact_reader = Arc::new(File::open(&compact_path)?);
            let next_active_reader = Arc::new(File::open(&next_active_path)?);
            let late_error = install_manifest(&self.objects_dir, &manifest)?;
            Ok((compact_reader, next_active_reader, late_error))
        };
        let (compact_reader, next_active_reader, late_error) = match publish() {
            Ok(readers) => readers,
            Err(e) => {
                let _ = fs::remove_file(&compact_path);
                let _ = fs::remove_file(idx_path(&self.objects_dir, compact_id));
                let _ = fs::remove_file(&next_active_path);
                return Err(e);
            }
        };

        // Follow the visible manifest before any fallible post-rename work.
        // Active index starts empty; all compacted objects live in the disk-backed GIV2 SealedIndex!
        {
            let mut segs = self.segments.write().unwrap();
            segs.insert(compact_id, compact_reader);
            segs.insert(next_active_id, next_active_reader);
            self.index.write().unwrap().clear();
            *self.sealed_indices.write().unwrap() = vec![compact_sealed];
            for &old_id in &old_seg_ids {
                segs.remove(&old_id);
            }
            self.switch_index_generation(new_gen);
        }
        writer.seg_id = next_active_id;
        writer.file = next_active_file;
        writer.offset = 0;
        writer.records.clear();

        // Both generations contain every retained object. If the rename
        // outcome is uncertain, read the conservative new set but never
        // append to it or sweep the old files until a writer reopens.
        if let Some(error) = late_error {
            writer_guard.take();
            return Err(error);
        }
        sync_manifest(&self.objects_dir)?;
        if grace_secs == 0 {
            self.unlink_retired(manifest)?;
        }

        Ok(CompactReport {
            before_segments,
            after_segments: 2,
            before_objects,
            kept_objects: new_records.len(),
            reclaimed_objects: reclaimed,
            before_bytes,
            after_bytes: offset,
            delta_objects,
            delta_saved_bytes,
            deferred_segments,
            unlinked_retired_segments,
            manifest_generation: new_gen,
        })
    }

    pub fn read_raw(&self, oid: &Oid) -> io::Result<(ObjKind, Vec<u8>)> {
        self.read_raw_depth(oid, 0)
    }

    fn read_raw_depth(&self, oid: &Oid, depth: usize) -> io::Result<(ObjKind, Vec<u8>)> {
        if depth > MAX_DELTA_CHAIN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("delta chain depth exceeded {MAX_DELTA_CHAIN} for object {oid}"),
            ));
        }
        if let Some((loc, file)) = self.lookup_slab_with_file(oid) {
            let mut stored = vec![0u8; loc.stored_len as usize];
            crate::sys::read_exact_at(&file, &mut stored, loc.payload_offset)?;
            let payload = if loc.flags & FLAG_ZLIB != 0 {
                let mut dec = ZlibDecoder::new(&stored[..]);
                let mut raw = Vec::with_capacity(if loc.flags & FLAG_DELTA != 0 {
                    stored.len().saturating_mul(2)
                } else {
                    loc.raw_len as usize
                });
                dec.read_to_end(&mut raw)?;
                raw
            } else {
                stored
            };
            if loc.flags & FLAG_DELTA != 0 {
                if payload.len() < 20 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("truncated delta payload for object {oid}"),
                    ));
                }
                let base_oid = Oid::from_bytes(&payload[..20])?;
                let delta_bytes = &payload[20..];
                // Check hot blob cache for delta base first to accelerate deep chains.
                // Release `blobs` mutex BEFORE recursing into `read_raw_depth`!
                let cached_base = if loc.kind == ObjKind::Blob {
                    self.blobs.lock().unwrap().map.get(&base_oid).map(|(b, _)| b.clone())
                } else {
                    None
                };
                let base_raw = match cached_base {
                    Some(cached) => (*cached).clone(),
                    None => self.read_raw_depth(&base_oid, depth + 1)?.1,
                };
                let reconstructed = crate::delta::apply_delta(&base_raw, delta_bytes)?;
                return Ok((loc.kind, reconstructed));
            }
            return Ok((loc.kind, payload));
        }

        if let Some(obj) = self.with_base_git_retry(|repo| {
            Ok(repo
                .try_find_object(gix::ObjectId::from(*oid))
                .map_err(io::Error::other)?
                .map(|obj| obj.detach()))
        })? {
            let kind = match obj.kind {
                gix::object::Kind::Commit => ObjKind::Commit,
                gix::object::Kind::Tree => ObjKind::Tree,
                gix::object::Kind::Blob => ObjKind::Blob,
                gix::object::Kind::Tag => ObjKind::Tag,
            };
            return Ok((kind, obj.data));
        }

        Err(io::Error::new(io::ErrorKind::NotFound, format!("object {oid} not found")))
    }

    pub fn object_header(&self, oid: &Oid) -> io::Result<(ObjKind, u64)> {
        if let Some(loc) = self.lookup_slab_loc(oid) {
            return Ok((loc.kind, u64::from(loc.raw_len)));
        }
        if let Some(hdr) = self.base_header(oid)? {
            let kind = match hdr.kind() {
                gix::object::Kind::Commit => ObjKind::Commit,
                gix::object::Kind::Tree => ObjKind::Tree,
                gix::object::Kind::Blob => ObjKind::Blob,
                gix::object::Kind::Tag => ObjKind::Tag,
            };
            return Ok((kind, hdr.size()));
        }
        Err(io::Error::new(io::ErrorKind::NotFound, format!("object {oid} not found")))
    }

    pub fn object_size(&self, oid: &Oid) -> io::Result<u64> {
        if let Some(size) = self.sizes.read().unwrap().get(oid) {
            return Ok(size);
        }
        let (_, size) = self.object_header(oid)?;
        self.sizes.write().unwrap().insert(*oid, size);
        Ok(size)
    }

    fn next_tick(&self) -> u64 {
        self.cache_clock.fetch_add(1, AtomOrd::Relaxed)
    }

    pub fn read_commit(&self, oid: &Oid) -> io::Result<CommitObj> {
        if let Some((c, tick)) = self.commits.read().unwrap().get(oid) {
            tick.store(self.next_tick(), AtomOrd::Relaxed);
            return Ok((**c).clone());
        }
        let (kind, raw) = self.read_raw(oid)?;
        if kind != ObjKind::Commit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("object {oid} is {kind:?}, expected commit"),
            ));
        }
        let parsed = CommitObj::parse(&raw)?;
        let now_t = self.next_tick();
        let mut cache = self.commits.write().unwrap();
        if cache.len() >= COMMITS_CAP {
            evict_oldest_atomic(&mut cache, COMMITS_CAP / 4);
        }
        cache.insert(*oid, (Arc::new(parsed.clone()), AtomicU64::new(now_t)));
        Ok(parsed)
    }

    pub fn write_commit(&self, commit: &CommitObj) -> io::Result<Oid> {
        let raw = commit.encode_git();
        let oid = self.put_object(ObjKind::Commit, &raw)?;
        let now_t = self.next_tick();
        let mut cache = self.commits.write().unwrap();
        if cache.len() >= COMMITS_CAP {
            evict_oldest_atomic(&mut cache, COMMITS_CAP / 4);
        }
        cache.insert(oid, (Arc::new(commit.clone()), AtomicU64::new(now_t)));
        Ok(oid)
    }

    pub fn write_blob(&self, data: &[u8]) -> io::Result<Oid> {
        self.put_object(ObjKind::Blob, data)
    }

    pub fn write_blob_with_base(&self, data: &[u8], base_oid: Option<&Oid>) -> io::Result<Oid> {
        self.put_object_with_delta(ObjKind::Blob, data, base_oid)
    }

    pub fn write_tree(&self, tree: Tree) -> io::Result<Oid> {
        let raw = tree.encode_git();
        let oid = self.put_object(ObjKind::Tree, &raw)?;
        let now_t = self.next_tick();
        let mut trees = self.trees.write().unwrap();
        if trees.len() >= TREES_CAP {
            evict_oldest_atomic(&mut trees, TREES_CAP / 4);
        }
        trees
            .entry(oid)
            .or_insert_with(|| (Arc::new(tree), AtomicU64::new(now_t)));
        Ok(oid)
    }

    pub fn commit_tree(&self, commit_oid: &Oid) -> io::Result<Oid> {
        Ok(self.read_commit(commit_oid)?.tree)
    }

    fn block_payload(loc: &ObjLoc, file: &File) -> io::Result<(Oid, Vec<u8>)> {
        let limit = crate::delta::MAX_BLOCK_DELTA + 20;
        if loc.stored_len as usize > limit {
            return Err(io::Error::other("oversized block delta"));
        }
        let mut data = vec![0; loc.stored_len as usize];
        crate::sys::read_exact_at(file, &mut data, loc.payload_offset)?;
        if loc.flags & FLAG_ZLIB != 0 {
            let mut decoded = Vec::new();
            ZlibDecoder::new(&data[..])
                .take(limit as u64 + 1)
                .read_to_end(&mut decoded)?;
            data = decoded;
        }
        if !(20..=limit).contains(&data.len()) {
            return Err(io::Error::other("invalid block delta length"));
        }
        Ok((Oid::from_bytes(&data[..20])?, data))
    }

    /// Transfer an aligned delta when both stores already have its base.
    /// Validate the reconstructed Git identity before making it reachable.
    #[cfg(unix)]
    pub(crate) fn import_blocks(&self, src: &ObjectStore, oid: &Oid) -> io::Result<bool> {
        let Some((loc, file)) = src.lookup_slab_with_file(oid) else {
            return Ok(false);
        };
        if loc.kind != ObjKind::Blob || loc.flags & FLAG_DELTA == 0 || (loc.raw_len as usize) < BLOCK_BLOB_MIN {
            return Ok(false);
        }
        let (base, payload) = Self::block_payload(&loc, &file)?;
        if !self.has_object(&base)? || self.delta_chain_depth(&base) + 1 >= MAX_DELTA_CHAIN {
            return Ok(false);
        }
        let data = crate::delta::apply_delta(&self.blob(&base)?, &payload[20..])?;
        if data.len() != loc.raw_len as usize || Oid::hash_git_object(ObjKind::Blob, &data) != *oid {
            return Err(io::Error::other(format!("invalid block transfer for {oid}")));
        }
        let (flags, stored) = compress_delta_payload(&payload)?;
        self.put_encoded_with_oid(ObjKind::Blob, *oid, data.len(), flags, &stored)?;
        Ok(true)
    }

    pub(crate) fn blob_range(&self, oid: &Oid, offset: u64, size: usize) -> io::Result<Vec<u8>> {
        let generation = self.manifest_gen.load(AtomOrd::Acquire);
        let read = self.blob_window(oid, offset, size, 0);
        // Compaction can flatten a live delta and retire its old base
        // between looking up the target and reading that base.
        if read.is_err() && generation != self.manifest_gen.load(AtomOrd::Acquire) {
            return self.blob_window(oid, offset, size, 0);
        }
        read
    }

    fn blob_window(&self, oid: &Oid, offset: u64, size: usize, depth: usize) -> io::Result<Vec<u8>> {
        if depth > MAX_DELTA_CHAIN {
            return Err(io::Error::other("block delta chain too deep"));
        }
        if let Some((loc, file)) = self.lookup_slab_with_file(oid) {
            if loc.kind != ObjKind::Blob {
                return Err(io::Error::other("expected a blob"));
            }
            let len = size.min(u64::from(loc.raw_len).saturating_sub(offset) as usize);
            if len == 0 {
                return Ok(Vec::new());
            }
            if loc.flags == 0 {
                if loc.raw_len != loc.stored_len {
                    return Err(io::Error::other("invalid raw block length"));
                }
                let mut buf = vec![0; len];
                crate::sys::read_exact_at(&file, &mut buf, loc.payload_offset + offset)?;
                return Ok(buf);
            }
            if loc.flags & FLAG_DELTA != 0 && loc.raw_len as usize >= BLOCK_BLOB_MIN {
                let (base, payload) = Self::block_payload(&loc, &file)?;
                let base_len = self.object_header(&base)?.1;
                let bytes = self.blob_window(&base, offset, len, depth + 1)?;
                let out = crate::delta::apply_window(&bytes, base_len as usize, &payload[20..], offset as usize, len)?;
                if out.len() != len {
                    return Err(io::Error::other("short block delta result"));
                }
                return Ok(out);
            }
        }
        // Git ODBs and legacy single-stream zlib records have no seek table.
        let data = self.blob(oid)?;
        let start = offset.min(data.len() as u64) as usize;
        Ok(data[start..start + size.min(data.len() - start)].to_vec())
    }

    pub fn blob(&self, oid: &Oid) -> io::Result<Arc<Vec<u8>>> {
        {
            let mut cache = self.blobs.lock().unwrap();
            cache.clock += 1;
            let tick = cache.clock;
            if let Some((data, used)) = cache.map.get_mut(oid) {
                *used = tick;
                return Ok(data.clone());
            }
        }
        if let Some((_, data)) = self.large_blob.lock().unwrap().as_ref().filter(|(k, _)| k == oid) {
            return Ok(data.clone());
        }
        let (kind, raw) = self.read_raw(oid)?;
        if kind != ObjKind::Blob {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("object {oid} is {kind:?}, expected blob"),
            ));
        }
        let arc = Arc::new(raw);
        if arc.len() > BLOB_CACHE_BYTES / 4 {
            *self.large_blob.lock().unwrap() = Some((*oid, arc.clone()));
            return Ok(arc);
        }
        let mut cache = self.blobs.lock().unwrap();
        if cache.bytes + arc.len() > BLOB_CACHE_BYTES {
            let target = (BLOB_CACHE_BYTES * 3 / 4).saturating_sub(arc.len());
            evict_blobs_to(&mut cache, target);
        }
        cache.clock += 1;
        let tick = cache.clock;
        let len = arc.len();
        if cache.map.insert(*oid, (arc.clone(), tick)).is_none() {
            cache.bytes += len;
        }
        Ok(arc)
    }

    fn cache_tree(&self, oid: Oid, decoded: Arc<Tree>, replace: bool) -> Arc<Tree> {
        let now_t = self.next_tick();
        let mut trees = self.trees.write().unwrap();
        if trees.len() >= TREES_CAP {
            evict_oldest_atomic(&mut trees, TREES_CAP / 4);
        }
        if replace {
            trees.insert(oid, (decoded.clone(), AtomicU64::new(now_t)));
            return decoded;
        }
        trees
            .entry(oid)
            .or_insert_with(|| (decoded, AtomicU64::new(now_t)))
            .0
            .clone()
    }

    /// Returns a decoded tree without resolving file sizes. Directory traversal only needs names,
    /// kinds and object ids; resolving every sibling blob's header here makes a cold readdir do
    /// one metadata read per file.
    pub fn tree_shallow(&self, oid: &Oid) -> io::Result<Arc<Tree>> {
        if let Some((t, tick)) = self.trees.read().unwrap().get(oid) {
            tick.store(self.next_tick(), AtomOrd::Relaxed);
            return Ok(t.clone());
        }
        let decoded = Arc::new(self.decode_tree_shallow(oid)?);
        Ok(self.cache_tree(*oid, decoded, false))
    }

    pub fn tree(&self, oid: &Oid) -> io::Result<Arc<Tree>> {
        let cached = {
            let trees = self.trees.read().unwrap();
            trees.get(oid).map(|(t, tick)| {
                tick.store(self.next_tick(), AtomOrd::Relaxed);
                t.clone()
            })
        };
        if let Some(tree) = cached {
            if tree.sizes_complete() {
                return Ok(tree);
            }
            let complete = Arc::new(self.complete_tree_sizes(&tree)?);
            return Ok(self.cache_tree(*oid, complete, true));
        }

        let decoded = Arc::new(self.decode_tree_shallow(oid)?);
        if decoded.sizes_complete() {
            return Ok(self.cache_tree(*oid, decoded, true));
        }
        let complete = Arc::new(self.complete_tree_sizes(&decoded)?);
        Ok(self.cache_tree(*oid, complete, true))
    }

    /// Proactively trims the coldest fraction of in-memory caches when RSS exceeds a configured watermark.
    pub fn trim_caches(&self, drop_fraction: f64) {
        let frac = drop_fraction.clamp(0.1, 0.9);
        {
            let mut trees = self.trees.write().unwrap();
            let drop_n = ((trees.len() as f64) * frac).ceil() as usize;
            evict_oldest_atomic(&mut trees, drop_n);
        }
        {
            let mut commits = self.commits.write().unwrap();
            let drop_n = ((commits.len() as f64) * frac).ceil() as usize;
            evict_oldest_atomic(&mut commits, drop_n);
        }
        {
            let mut blobs = self.blobs.lock().unwrap();
            let target = ((blobs.bytes as f64) * (1.0 - frac)) as usize;
            evict_blobs_to(&mut blobs, target);
        }
        *self.large_blob.lock().unwrap() = None;
        self.sizes.write().unwrap().prev.clear();
        self.idx_cache.write().unwrap().prev.clear();
        if let Some(base) = &self.base_git {
            base.trim_pools();
        }
        crate::sys::trim_allocator();
    }

    /// Path to `<base_git>/info/exclude` if this store layers over a Git repository.
    pub fn git_exclude_path(&self) -> Option<&Path> {
        self.base_git_exclude.as_deref()
    }

    /// Returns all committed `.gitignore` files under `root_tree` as `(base_dir, blob_oid)` pairs,
    /// sorted parent-before-child so deeper rules override shallower ones. Cached per subtree OID so
    /// new commits only walk modified directory chains (O(depth) instead of O(total dirs)).
    pub fn gitignore_files(&self, root_tree: &Oid) -> io::Result<Arc<Vec<(String, Oid)>>> {
        if let Some(cached) = self.gitignores.read().unwrap().get(root_tree) {
            return Ok(cached.clone());
        }
        let t = self.tree_shallow(root_tree)?;
        let mut found = Vec::new();
        if let Some(e) = t.get(b".gitignore") {
            if matches!(e.kind, EntryKind::File | EntryKind::Exec) {
                found.push((String::new(), e.oid));
            }
        }
        for e in &t.entries {
            if e.kind == EntryKind::Dir {
                let name = String::from_utf8_lossy(&e.name);
                let sub = self.gitignore_files(&e.oid)?;
                for (sub_dir, blob_oid) in sub.iter() {
                    let full = if sub_dir.is_empty() {
                        name.clone().into_owned()
                    } else {
                        format!("{name}/{sub_dir}")
                    };
                    found.push((full, *blob_oid));
                }
            }
        }
        found.sort_by(|(a, _), (b, _)| {
            let da = if a.is_empty() { 0 } else { a.matches('/').count() + 1 };
            let db = if b.is_empty() { 0 } else { b.matches('/').count() + 1 };
            da.cmp(&db).then_with(|| a.cmp(b))
        });
        let arc = Arc::new(found);
        let mut cache = self.gitignores.write().unwrap();
        if cache.len() >= GITIGNORE_CACHE_CAP {
            let drop_n = cache.len() / 2;
            let keys: Vec<Oid> = cache.keys().take(drop_n).copied().collect();
            for k in keys {
                cache.remove(&k);
            }
        }
        Ok(cache.entry(*root_tree).or_insert(arc).clone())
    }

    /// Lightweight raw tree entry reader for GC reachability walks: parses `(EntryKind, Oid)` without
    /// querying blob sizes (`object_header`) or polluting hot `trees`/`sizes` LRU caches.
    pub fn read_raw_tree_entries(&self, oid: &Oid) -> io::Result<Vec<(EntryKind, Oid)>> {
        let (kind, raw) = self.read_raw(oid)?;
        if kind != ObjKind::Tree {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("object {oid} is {kind:?}, expected tree"),
            ));
        }
        let mut entries = Vec::new();
        let mut pos = 0usize;
        while pos < raw.len() {
            let sp = raw[pos..]
                .iter()
                .position(|&b| b == b' ')
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed tree entry mode"))?;
            let mode = &raw[pos..pos + sp];
            pos += sp + 1;
            let nul = raw[pos..]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed tree entry name"))?;
            pos += nul + 1;
            if pos + 20 > raw.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated tree entry oid"));
            }
            let entry_oid = Oid::from_bytes(&raw[pos..pos + 20])?;
            pos += 20;
            let entry_kind = EntryKind::from_git_mode(mode)?;
            entries.push((entry_kind, entry_oid));
        }
        Ok(entries)
    }

    /// Reads an annotated Git tag object and returns its target `object <oid>` if present.
    pub fn read_tag_target(&self, oid: &Oid) -> io::Result<Option<Oid>> {
        let (kind, raw) = self.read_raw(oid)?;
        if kind != ObjKind::Tag {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&raw);
        for line in text.lines() {
            if line.is_empty() {
                break;
            }
            if let Some(hex) = line.strip_prefix("object ") {
                return Ok(Some(Oid::from_hex(hex.trim())?));
            }
        }
        Ok(None)
    }

    fn decode_tree_shallow(&self, oid: &Oid) -> io::Result<Tree> {
        let (kind, raw) = self.read_raw(oid)?;
        if kind != ObjKind::Tree {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("object {oid} is {kind:?}, expected tree"),
            ));
        }
        let mut entries = Vec::new();
        let mut pos = 0usize;
        {
            let sizes = self.sizes.read().unwrap();
            while pos < raw.len() {
                let sp = raw[pos..]
                    .iter()
                    .position(|&b| b == b' ')
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed tree entry mode"))?;
                let mode = &raw[pos..pos + sp];
                pos += sp + 1;
                let nul = raw[pos..]
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed tree entry name"))?;
                let name = raw[pos..pos + nul].to_vec().into_boxed_slice();
                pos += nul + 1;
                if pos + 20 > raw.len() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated tree entry oid"));
                }
                let entry_oid = Oid::from_bytes(&raw[pos..pos + 20])?;
                pos += 20;
                let kind = EntryKind::from_git_mode(mode)?;
                let size = if kind.is_dir() {
                    0
                } else {
                    sizes.get(&entry_oid).unwrap_or(u64::MAX)
                };
                entries.push(TreeEntry {
                    name,
                    kind,
                    oid: entry_oid,
                    size,
                });
            }
        }
        Ok(Tree::from_entries(entries))
    }

    fn complete_tree_sizes(&self, tree: &Tree) -> io::Result<Tree> {
        let mut entries = tree.entries.clone();
        let mut found_sizes = Vec::new();
        for e in entries
            .iter_mut()
            .filter(|e| !e.kind.is_dir() && e.size == u64::MAX)
        {
            let (_, sz) = self.object_header(&e.oid)?;
            e.size = sz;
            found_sizes.push((e.oid, sz));
        }
        if !found_sizes.is_empty() {
            self.sizes.write().unwrap().extend(found_sizes);
        }
        Ok(Tree::from_entries(entries))
    }

    pub fn cached_tree_count(&self) -> usize {
        self.trees.read().unwrap().len()
    }

    /// Breadth-first parallel preload of up to `max_trees` directory trees below `root`,
    /// optionally filtered by `sparse` view rules. Always loads at least `root`.
    /// Returns the number of directory trees loaded/visited.
    pub fn load_trees_bounded(
        &self,
        root: &Oid,
        max_trees: usize,
        sparse: Option<&crate::workspace::SparseSpec>,
        threads: usize,
    ) -> io::Result<usize> {
        let budget = max_trees.max(1);
        let sparse_active = sparse.filter(|s| s.is_active());
        let mut level: Vec<(Vec<u8>, Oid)> = vec![(Vec::new(), *root)];
        let mut visited: HashSet<Oid> = HashSet::new();
        visited.insert(*root);
        let mut loaded = 0usize;

        let max_workers = if budget <= 1024 {
            threads.clamp(1, 8)
        } else {
            threads.max(1)
        };

        while !level.is_empty() && loaded < budget {
            let remaining = budget - loaded;
            if level.len() > remaining {
                level.truncate(remaining);
            }
            loaded += level.len();
            let collect_children = loaded < budget;

            let mut next: Vec<(Vec<u8>, Oid)> = Vec::new();
            if level.len() < 16 || max_workers <= 1 {
                for (dir_path, oid) in &level {
                    let t = self.tree_shallow(oid)?;
                    if !collect_children {
                        continue;
                    }
                    for e in t.entries.iter().filter(|e| e.kind == EntryKind::Dir) {
                        if let Some(sp) = sparse_active {
                            let mut child = Vec::with_capacity(dir_path.len() + 1 + e.name.len());
                            if !dir_path.is_empty() {
                                child.extend_from_slice(dir_path);
                                child.push(b'/');
                            }
                            child.extend_from_slice(&e.name);
                            if !sp.allows_path(&child, true) {
                                continue;
                            }
                            next.push((child, e.oid));
                        } else {
                            next.push((Vec::new(), e.oid));
                        }
                    }
                }
            } else {
                let chunk = level.len().div_ceil(max_workers).max(1);
                let results: Vec<io::Result<Vec<(Vec<u8>, Oid)>>> = std::thread::scope(|scope| {
                    let workers: Vec<_> = level
                        .chunks(chunk)
                        .map(|part| {
                            scope.spawn(move || {
                                let mut below = Vec::new();
                                for (dir_path, oid) in part {
                                    let t = self.tree_shallow(oid)?;
                                    if !collect_children {
                                        continue;
                                    }
                                    for e in t.entries.iter().filter(|e| e.kind == EntryKind::Dir) {
                                        if let Some(sp) = sparse_active {
                                            let mut child = Vec::with_capacity(dir_path.len() + 1 + e.name.len());
                                            if !dir_path.is_empty() {
                                                child.extend_from_slice(dir_path);
                                                child.push(b'/');
                                            }
                                            child.extend_from_slice(&e.name);
                                            if !sp.allows_path(&child, true) {
                                                continue;
                                            }
                                            below.push((child, e.oid));
                                        } else {
                                            below.push((Vec::new(), e.oid));
                                        }
                                    }
                                }
                                Ok(below)
                            })
                        })
                        .collect();
                    workers
                        .into_iter()
                        .map(|w| {
                            w.join()
                                .unwrap_or_else(|_| Err(io::Error::other("tree loader panicked")))
                        })
                        .collect()
                });
                for r in results {
                    next.extend(r?);
                }
            }

            level = next
                .into_iter()
                .filter(|(_, oid)| visited.insert(*oid))
                .collect();
        }
        if loaded >= 64 {
            crate::sys::trim_allocator();
        }
        Ok(loaded)
    }

    /// Decodes all subtrees below `root` in parallel.
    #[allow(dead_code)]
    pub fn load_all_trees(&self, root: &Oid, threads: usize) -> io::Result<()> {
        self.load_trees_bounded(root, usize::MAX, None, threads)?;
        Ok(())
    }

    /// Looks up a single path inside `root_tree`.
    pub fn lookup_path(&self, root_tree: &Oid, path: &[u8]) -> io::Result<Option<TreeEntry>> {
        self.lookup_path_inner(root_tree, path, true)
    }

    /// Looks up a single path without resolving sibling blob sizes. Use this when the caller only
    /// needs the entry kind and OID.
    pub fn lookup_path_shallow(&self, root_tree: &Oid, path: &[u8]) -> io::Result<Option<TreeEntry>> {
        self.lookup_path_inner(root_tree, path, false)
    }

    fn lookup_path_inner(&self, root_tree: &Oid, path: &[u8], with_sizes: bool) -> io::Result<Option<TreeEntry>> {
        if path.is_empty() {
            return Ok(Some(TreeEntry {
                name: Box::default(),
                kind: EntryKind::Dir,
                oid: *root_tree,
                size: 0,
            }));
        }
        let load_tree = |oid: &Oid| {
            if with_sizes {
                self.tree(oid)
            } else {
                self.tree_shallow(oid)
            }
        };
        let mut cur = load_tree(root_tree)?;
        let mut start = 0;
        loop {
            let end = path[start..]
                .iter()
                .position(|&b| b == b'/')
                .map_or(path.len(), |i| start + i);
            let name = &path[start..end];
            let Some(entry) = cur.get(name) else {
                return Ok(None);
            };
            if end == path.len() {
                return Ok(Some(entry.clone()));
            }
            if entry.kind != EntryKind::Dir {
                return Ok(None);
            }
            cur = load_tree(&entry.oid)?;
            start = end + 1;
        }
    }

    /// Lists all files (non-dir) under `root_tree` in canonical sorted order.
    pub fn list_files(&self, root_tree: &Oid, prefix: &[u8], out: &mut Vec<(Vec<u8>, TreeEntry)>) -> io::Result<()> {
        self.list_files_inner(root_tree, prefix, out, true)
    }

    /// Lists file paths without resolving blob sizes. Use this for name/type/OID queries such as
    /// `ls-files` and grep discovery.
    pub fn list_files_shallow(
        &self,
        root_tree: &Oid,
        prefix: &[u8],
        out: &mut Vec<(Vec<u8>, TreeEntry)>,
    ) -> io::Result<()> {
        self.list_files_inner(root_tree, prefix, out, false)
    }

    /// Appends files only below literal path prefixes. Returns false when any prefix needs full
    /// pathspec handling, in which case the caller should fall back to a complete tree walk.
    pub fn list_files_for_literal_prefixes(
        &self,
        root_tree: &Oid,
        prefixes: &[String],
        out: &mut Vec<(Vec<u8>, TreeEntry)>,
    ) -> io::Result<bool> {
        if prefixes.is_empty() {
            return Ok(false);
        }
        let mut literal = Vec::with_capacity(prefixes.len());
        for raw in prefixes {
            let path = raw.trim_end_matches('/');
            if path.is_empty()
                || path == "."
                || path.starts_with(':')
                || path.contains(['*', '?', '[', '\\'])
                || path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
            {
                return Ok(false);
            }
            literal.push(path);
        }
        literal.sort_unstable();
        literal.dedup();
        let mut kept: Vec<&str> = Vec::with_capacity(literal.len());
        for path in literal {
            if kept.iter().any(|parent| {
                path == *parent
                    || path
                        .strip_prefix(*parent)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            }) {
                continue;
            }
            kept.push(path);
        }
        for path in kept {
            let Some(entry) = self.lookup_path_shallow(root_tree, path.as_bytes())? else {
                continue;
            };
            if entry.kind == EntryKind::Dir {
                self.list_files_shallow(&entry.oid, path.as_bytes(), out)?;
            } else {
                out.push((path.as_bytes().to_vec(), entry));
            }
        }
        Ok(true)
    }

    fn list_files_inner(
        &self,
        root_tree: &Oid,
        prefix: &[u8],
        out: &mut Vec<(Vec<u8>, TreeEntry)>,
        with_sizes: bool,
    ) -> io::Result<()> {
        let t = if with_sizes {
            self.tree(root_tree)?
        } else {
            self.tree_shallow(root_tree)?
        };
        for e in &t.entries {
            let mut p = Vec::with_capacity(prefix.len() + 1 + e.name.len());
            if !prefix.is_empty() {
                p.extend_from_slice(prefix);
                p.push(b'/');
            }
            p.extend_from_slice(&e.name);
            if e.kind == EntryKind::Dir {
                self.list_files_inner(&e.oid, &p, out, with_sizes)?;
            } else {
                out.push((p, e.clone()));
            }
        }
        Ok(())
    }

    /// Incrementally applies a set of file patches to `base_root`, touching only ancestor trees
    /// along changed paths and reusing all unchanged subtrees in O(1).
    pub fn patch_tree(&self, base_root: Oid, patches: &[TreePatch]) -> io::Result<Oid> {
        if patches.is_empty() {
            return Ok(base_root);
        }
        #[derive(Default)]
        struct Node {
            set: Option<(EntryKind, Oid, u64)>,
            delete: bool,
            /// True if a prior `Delete`/`Set` on this directory was superseded by a descendant `Set`,
            /// so any previous `base_root` entries under this directory must NOT be resurrected.
            replace_base: bool,
            children: BTreeMap<Vec<u8>, Node>,
        }
        let mut root_node = Node::default();
        for patch in patches {
            let path = match patch {
                TreePatch::Set { path, .. } | TreePatch::Delete { path } => path,
            };
            let parts: Vec<&[u8]> = path.split(|&b| b == b'/').filter(|p| !p.is_empty()).collect();
            if parts.is_empty() {
                continue;
            }
            let is_set = matches!(patch, TreePatch::Set { .. });
            let mut cur = &mut root_node;
            for part in parts {
                if is_set && (cur.delete || cur.set.is_some()) {
                    // Creating a child beneath an ancestor replaces any prior delete/file marker on that ancestor
                    // while remembering that the ancestor's original base subtree was wiped.
                    cur.replace_base = true;
                    cur.delete = false;
                    cur.set = None;
                }
                cur = cur.children.entry(part.to_vec()).or_default();
            }
            match patch {
                TreePatch::Set { kind, oid, size, .. } => {
                    cur.set = Some((*kind, *oid, *size));
                    cur.delete = false;
                    cur.replace_base = true;
                    cur.children.clear();
                }
                TreePatch::Delete { .. } => {
                    cur.delete = true;
                    cur.set = None;
                    cur.replace_base = true;
                    cur.children.clear();
                }
            }
        }

        fn apply(store: &ObjectStore, base_oid: Option<Oid>, node: &Node) -> io::Result<Option<Oid>> {
            let mut entries_map: BTreeMap<Vec<u8>, TreeEntry> = BTreeMap::new();
            if let Some(oid) = base_oid {
                let t = store.tree(&oid)?;
                for e in &t.entries {
                    entries_map.insert(e.name.to_vec(), e.clone());
                }
            }
            for (name, child) in &node.children {
                if child.delete {
                    entries_map.remove(name);
                } else if let Some((kind, oid, size)) = child.set {
                    entries_map.insert(
                        name.clone(),
                        TreeEntry {
                            name: name.clone().into_boxed_slice(),
                            kind,
                            oid,
                            size,
                        },
                    );
                } else {
                    let was_dir = entries_map.get(name).is_some_and(|e| e.kind == EntryKind::Dir);
                    let sub_base = if child.replace_base || !was_dir {
                        None
                    } else {
                        entries_map.get(name).map(|e| e.oid)
                    };
                    match apply(store, sub_base, child)? {
                        Some(new_sub_oid) => {
                            entries_map.insert(
                                name.clone(),
                                TreeEntry {
                                    name: name.clone().into_boxed_slice(),
                                    kind: EntryKind::Dir,
                                    oid: new_sub_oid,
                                    size: 0,
                                },
                            );
                        }
                        None => {
                            // Only prune if `name` was a directory (or explicitly replaced); a descendant
                            // Delete("file/bar") must never delete an unrelated regular file `file`.
                            if was_dir || child.replace_base {
                                entries_map.remove(name);
                            }
                        }
                    }
                }
            }
            if entries_map.is_empty() {
                return Ok(None);
            }
            let tree = Tree::from_entries(entries_map.into_values().collect());
            Ok(Some(store.write_tree(tree)?))
        }

        match apply(self, Some(base_root), &root_node)? {
            Some(oid) => Ok(oid),
            None => self.write_tree(Tree::from_entries(Vec::new())),
        }
    }

    /// Resolves a hex prefix (4..=40 chars) against the slab index and optional base Git ODB.
    pub fn resolve_oid_prefix(&self, prefix: &str) -> io::Result<Option<Oid>> {
        if prefix.len() > 40 {
            return Ok(None);
        }
        if prefix.len() == 40 {
            if let Ok(oid) = Oid::from_hex(prefix) {
                if self.has_object(&oid)? {
                    return Ok(Some(oid));
                }
            }
            return Ok(None);
        }
        if prefix.len() < 4 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let lower = prefix.to_ascii_lowercase();
        let lower_bytes = lower.as_bytes();
        let mut found: Option<Oid> = None;
        for oid in self.index.read().unwrap().keys() {
            if oid_matches_hex_prefix(oid, lower_bytes) {
                if found.is_some_and(|prev| prev != *oid) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("ambiguous object prefix {prefix}"),
                    ));
                }
                found = Some(*oid);
            }
        }
        let sealed_snapshot: Vec<Arc<SealedIndex>> = self.sealed_indices.read().unwrap().clone();
        for sealed in &sealed_snapshot {
            for oid in sealed.lookup_prefix(lower_bytes)? {
                if found.is_some_and(|prev| prev != oid) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("ambiguous object prefix {prefix}"),
                    ));
                }
                found = Some(oid);
            }
        }
        if let Some(base) = self.with_base_git_retry(|repo| {
            let Ok(p) = gix::hash::Prefix::from_hex(&lower) else {
                return Ok(None);
            };
            match repo.objects.lookup_prefix(p, None).map_err(io::Error::other)? {
                Some(Ok(id)) => Ok(Some(Oid::from(id))),
                Some(Err(())) => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("ambiguous object prefix {prefix}"),
                )),
                None => Ok(None),
            }
        })? {
            if found.is_some_and(|oid| oid != base) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("ambiguous object prefix {prefix}"),
                ));
            }
            found = Some(base);
        }
        Ok(found)
    }

    pub fn empty_tree_oid(&self) -> io::Result<Oid> {
        self.write_tree(Tree::from_entries(Vec::new()))
    }

    pub fn stats(&self) -> StoreStats {
        let active_index_objects = self.index.read().unwrap().len();
        let (sealed_index_segments, sealed_index_objects) = {
            let list = self.sealed_indices.read().unwrap();
            (list.len(), list.iter().map(|s| s.count as usize).sum::<usize>())
        };
        let segment_count = self.segments.read().unwrap().len();
        let trees_cached = self.cached_tree_count();
        let blobs_cached_bytes = self.blobs.lock().unwrap().bytes;
        let manifest_generation = self.manifest_gen.load(AtomOrd::Relaxed);
        let retired_segments = self.retired_count();
        let slab_disk_bytes: u64 = fs::read_dir(&self.objects_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.metadata().ok().map(|m| m.len()))
            .sum();
        StoreStats {
            slab_objects: active_index_objects + sealed_index_objects,
            active_index_objects,
            sealed_index_objects,
            sealed_index_segments,
            segment_count,
            retired_segments,
            manifest_generation,
            loose_objects: 0,
            slab_disk_bytes,
            trees_cached,
            blobs_cached_bytes,
            written_objects: self.written_objects.load(AtomOrd::Relaxed),
            written_bytes: self.written_bytes.load(AtomOrd::Relaxed),
            has_base_git: self.base_git.is_some(),
        }
    }

    #[allow(dead_code)]
    pub fn retain_trees(&self, roots: &[Oid]) {
        let mut keep = HashSet::new();
        let mut stack = roots.to_vec();
        {
            let trees = self.trees.read().unwrap();
            while let Some(oid) = stack.pop() {
                if !keep.insert(oid) {
                    continue;
                }
                if let Some((t, _)) = trees.get(&oid) {
                    for e in &t.entries {
                        if e.kind == EntryKind::Dir {
                            stack.push(e.oid);
                        }
                    }
                }
            }
        }
        self.trees.write().unwrap().retain(|oid, _| keep.contains(oid));
        let root_set: HashSet<Oid> = roots.iter().copied().collect();
        self.gitignores.write().unwrap().retain(|oid, _| root_set.contains(oid));
    }

    /// Helper for converting gix entry kind.
    pub fn gix_kind(kind: GixEntryKind) -> EntryKind {
        match kind {
            GixEntryKind::Blob => EntryKind::File,
            GixEntryKind::BlobExecutable => EntryKind::Exec,
            GixEntryKind::Link => EntryKind::Link,
            GixEntryKind::Tree => EntryKind::Dir,
            GixEntryKind::Commit => EntryKind::Module,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CompactReport {
    pub before_segments: usize,
    pub after_segments: usize,
    pub before_objects: usize,
    pub kept_objects: usize,
    pub reclaimed_objects: usize,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub delta_objects: usize,
    pub delta_saved_bytes: u64,
    pub deferred_segments: usize,
    pub unlinked_retired_segments: usize,
    pub manifest_generation: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct StoreStats {
    pub slab_objects: usize,
    pub active_index_objects: usize,
    pub sealed_index_objects: usize,
    pub sealed_index_segments: usize,
    pub segment_count: usize,
    pub retired_segments: usize,
    pub manifest_generation: u64,
    pub loose_objects: usize,
    pub slab_disk_bytes: u64,
    pub trees_cached: usize,
    pub blobs_cached_bytes: usize,
    pub written_objects: u64,
    pub written_bytes: u64,
    pub has_base_git: bool,
}

fn compress_raw_only(raw: &[u8]) -> io::Result<(u8, Vec<u8>)> {
    if raw.len() >= COMPRESS_MIN_BYTES {
        let mut enc = ZlibEncoder::new(Vec::with_capacity(raw.len() / 2 + 16), Compression::fast());
        enc.write_all(raw)?;
        let compressed = enc.finish()?;
        if compressed.len() < raw.len() {
            return Ok((FLAG_ZLIB, compressed));
        }
    }
    Ok((0, raw.to_vec()))
}

fn compress_delta_payload(combined: &[u8]) -> io::Result<(u8, Vec<u8>)> {
    if combined.len() >= COMPRESS_MIN_BYTES {
        let mut enc = ZlibEncoder::new(Vec::with_capacity(combined.len() / 2 + 16), Compression::fast());
        enc.write_all(combined)?;
        let compressed = enc.finish()?;
        if compressed.len() < combined.len() {
            return Ok((FLAG_DELTA | FLAG_ZLIB, compressed));
        }
    }
    Ok((FLAG_DELTA, combined.to_vec()))
}

#[cfg(test)]
mod publication_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shallow_tree_loading_does_not_resolve_blob_headers() {
        let tmp = std::env::temp_dir().join(format!("giv-shallow-tree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp, None).unwrap();
        let missing_a = Oid::from_bytes(&[0x11; 20]).unwrap();
        let missing_b = Oid::from_bytes(&[0x22; 20]).unwrap();
        let missing_ignore = Oid::from_bytes(&[0x44; 20]).unwrap();
        let tree = Tree::from_entries(vec![
            TreeEntry {
                name: b"a.txt".to_vec().into_boxed_slice(),
                kind: EntryKind::File,
                oid: missing_a,
                size: 0,
            },
            TreeEntry {
                name: b"b.txt".to_vec().into_boxed_slice(),
                kind: EntryKind::Exec,
                oid: missing_b,
                size: 0,
            },
            TreeEntry {
                name: b".gitignore".to_vec().into_boxed_slice(),
                kind: EntryKind::File,
                oid: missing_ignore,
                size: 0,
            },
        ]);
        let tree_oid = store.put_object(ObjKind::Tree, &tree.encode_git()).unwrap();

        assert_eq!(
            store.load_trees_bounded(&tree_oid, 1, None, 1).unwrap(),
            1,
            "tree preload must not inspect file objects"
        );
        let shallow = store.tree_shallow(&tree_oid).unwrap();
        assert!(!shallow.sizes_complete());
        assert_eq!(shallow.get(b"a.txt").unwrap().size, u64::MAX);
        assert!(store.tree(&tree_oid).is_err());
        let shallow_entry = store.lookup_path_shallow(&tree_oid, b"a.txt").unwrap().unwrap();
        assert_eq!(shallow_entry.size, u64::MAX);
        assert!(store.lookup_path(&tree_oid, b"a.txt").is_err());
        let mut files = Vec::new();
        store.list_files_shallow(&tree_oid, b"", &mut files).unwrap();
        assert_eq!(files.len(), 3);
        assert!(files.iter().any(|(p, e)| p == b"a.txt" && e.size == u64::MAX));
        assert!(store
            .list_files(&tree_oid, b"", &mut Vec::new())
            .is_err());
        assert_eq!(
            store.gitignore_files(&tree_oid).unwrap().as_slice(),
            &[("".to_string(), missing_ignore)]
        );

        let blob_oid = store.write_blob(b"ok!").unwrap();
        let full_tree = Tree::from_entries(vec![TreeEntry {
            name: b"ok.txt".to_vec().into_boxed_slice(),
            kind: EntryKind::File,
            oid: blob_oid,
            size: 0,
        }]);
        let full_tree_oid = store.put_object(ObjKind::Tree, &full_tree.encode_git()).unwrap();
        drop(store);

        let store = ObjectStore::open(&tmp, None).unwrap();
        let shallow_full = store.tree_shallow(&full_tree_oid).unwrap();
        assert!(!shallow_full.sizes_complete());
        let full = store.tree(&full_tree_oid).unwrap();
        assert!(full.sizes_complete());
        assert_eq!(full.get(b"ok.txt").unwrap().size, 3);
        assert_eq!(store.object_size(&blob_oid).unwrap(), 3);

        drop(store);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn block_deltas_survive_compaction_and_detach_from_collected_bases() {
        let tmp = std::env::temp_dir().join(format!("giv-blocks-{}", std::process::id()));
        fs::create_dir(&tmp).unwrap();
        let mut data = vec![5; BLOCK_BLOB_MIN + 1777];
        let store = ObjectStore::open(&tmp, None).unwrap();
        let base = store.write_blob(&data).unwrap();
        data[65_500..66_111].fill(23);
        let edit = store.write_blob_with_base(&data, Some(&base)).unwrap();
        data.truncate(data.len() - 137);
        let tip = store.write_blob_with_base(&data, Some(&edit)).unwrap();
        assert_eq!(store.delta_chain_depth(&tip), 2);
        store.compact(None, 0).unwrap();
        assert_eq!(store.delta_chain_depth(&tip), 2);
        assert_eq!(store.blob_range(&tip, 65_401, 999).unwrap(), data[65_401..66_400]);
        store.compact(Some(&HashSet::from([tip])), 0).unwrap();
        assert!(!store.has_in_slab(&base));
        assert!(!store.has_in_slab(&edit));
        assert_eq!(store.delta_chain_depth(&tip), 0);
        drop(store);
        let reopened = ObjectStore::open(&tmp, None).unwrap();
        assert_eq!(reopened.read_raw(&tip).unwrap().1, data);
        drop(reopened);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn pack_slab_roundtrip_and_crash_recovery() {
        let tmp = std::env::temp_dir().join(format!("giv-store-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let (blob_oid, tree_oid, commit_oid);
        {
            let store = ObjectStore::open(&tmp, None).unwrap();
            blob_oid = store.write_blob(b"hello giv world\n").unwrap();
            let tree = Tree::from_entries(vec![TreeEntry {
                name: b"README.md".to_vec().into_boxed_slice(),
                kind: EntryKind::File,
                oid: blob_oid,
                size: 16,
            }]);
            tree_oid = store.write_tree(tree).unwrap();
            commit_oid = store
                .write_commit(&CommitObj {
                    tree: tree_oid,
                    parents: vec![],
                    author: "giv <giv@local> 1700000000 +0000".into(),
                    committer: "giv <giv@local> 1700000000 +0000".into(),
                    message: "initial\n".into(),
                    extra_headers: vec![],
                })
                .unwrap();
            store.sync_slab().unwrap();
            // Simulate a torn partial write at end of WAL segment.
            let mut f = OpenOptions::new().append(true).open(seg_path(&tmp, 1)).unwrap();
            f.write_all(b"GIVO\x03\x00\x00\x00partial_garbage").unwrap();
        }

        // Reopen: must recover cleanly, truncate torn tail, and serve all 3 objects.
        let store = ObjectStore::open(&tmp, None).unwrap();
        assert_eq!(&*store.blob(&blob_oid).unwrap(), b"hello giv world\n");
        let t = store.tree(&tree_oid).unwrap();
        assert_eq!(t.get(b"README.md").unwrap().oid, blob_oid);
        let c = store.read_commit(&commit_oid).unwrap();
        assert_eq!(c.tree, tree_oid);
        assert_eq!(store.stats().loose_objects, 0);

        // Test incremental patch_tree: add nested file, verify old file preserved.
        let blob2 = store.write_blob(b"fn main() {}\n").unwrap();
        let tree2 = store
            .patch_tree(
                tree_oid,
                &[TreePatch::Set {
                    path: b"src/main.rs".to_vec(),
                    kind: EntryKind::File,
                    oid: blob2,
                    size: 13,
                }],
            )
            .unwrap();
        assert_eq!(store.lookup_path(&tree2, b"src/main.rs").unwrap().unwrap().oid, blob2);
        assert_eq!(store.lookup_path(&tree2, b"README.md").unwrap().unwrap().oid, blob_oid);

        // Delete nested file: empty `src` directory must be pruned.
        let tree3 = store
            .patch_tree(
                tree2,
                &[TreePatch::Delete {
                    path: b"src/main.rs".to_vec(),
                }],
            )
            .unwrap();
        assert_eq!(tree3, tree_oid);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn git_tree_ordering_matches_git() {
        // Git sorts "foo-bar" (file) BEFORE "foo" (dir) because '-' (0x2d) < '/' (0x2f).
        assert_eq!(git_tree_cmp(b"foo-bar", false, b"foo", true), Ordering::Less);
        assert_eq!(git_tree_cmp(b"foo", true, b"foo0", false), Ordering::Less);
    }

    #[cfg(unix)]
    #[test]
    fn compaction_directory_sync_errors_preserve_recoverable_generations() {
        use crate::transaction::fail_dir_sync;

        // Sealed segment/index, next active segment, manifest replacement,
        // then recording the completed sweep after durable publication.
        for stage in 0..4 {
            let dir = std::env::temp_dir().join(format!("giv-compact-sync-{}", crate::meta::unique_suffix()));
            let writer = ObjectStore::open(&dir, None).unwrap();
            let keep = writer.write_blob(b"reachable").unwrap();
            let discard = writer.write_blob(b"unreachable").unwrap();
            writer.sync_slab().unwrap();
            let peer = ObjectStore::open_readonly(&dir, None).unwrap();
            let old = read_manifest(&dir).unwrap();
            let old_bytes = fs::read(seg_path(&dir, old.segments[0])).unwrap();
            let check_old = || assert_eq!(fs::read(seg_path(&dir, old.segments[0])).unwrap(), old_bytes);
            let check_live = |store: &ObjectStore| {
                assert_eq!(store.read_raw(&keep).unwrap().1, b"reachable");
                assert_eq!(store.has_in_slab(&discard), stage < 2);
            };
            let error = fail_dir_sync(&dir, stage, || writer.compact(Some(&HashSet::from([keep])), 0)).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EIO));
            if stage < 3 {
                check_old();
            } else {
                assert!(!seg_path(&dir, old.segments[0]).exists());
            }
            let visible = read_manifest(&dir).unwrap();
            assert_eq!(visible.generation, old.generation + u64::from(stage >= 2));
            assert_eq!(writer.stats().manifest_generation, visible.generation);
            for id in &visible.segments {
                assert!(seg_path(&dir, *id).is_file());
            }
            check_live(&writer);
            peer.refresh().unwrap();
            check_live(&peer);
            check_live(&ObjectStore::open_readonly(&dir, None).unwrap());

            // The post-rename error must not let a sweep or another writer
            // delete the previous generation before the name is durable.
            if stage == 2 {
                fail_dir_sync(&dir, 0, || {
                    assert!(writer.sweep_retired().is_err());
                    assert!(writer.compact(None, 0).is_err());
                    check_old();
                });
            }
            drop(writer);
            if stage == 2 {
                fail_dir_sync(&dir, 0, || {
                    assert!(ObjectStore::open(&dir, None).is_err());
                    check_old();
                });
            }
            let reopened = ObjectStore::open(&dir, None).unwrap();
            check_live(&reopened);
            reopened.compact(Some(&HashSet::from([keep])), 0).unwrap();
            assert!(!seg_path(&dir, old.segments[0]).exists());
            drop(reopened);
            let cold = ObjectStore::open_readonly(&dir, None).unwrap();
            assert_eq!(cold.read_raw(&keep).unwrap().1, b"reachable");
            assert!(!cold.has_in_slab(&discard));
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn rotation_directory_sync_errors_do_not_publish_the_pending_object() {
        for stage in 0..3 {
            let dir = std::env::temp_dir().join(format!("giv-rotate-sync-{}", crate::meta::unique_suffix()));
            let writer = ObjectStore::open(&dir, None).unwrap();
            let old = writer.write_blob(b"original object").unwrap();
            writer.sync_slab().unwrap();
            // Force rotation without allocating a full-size segment.
            writer.writer.lock().unwrap().as_mut().unwrap().offset = SEGMENT_ROTATE_BYTES;
            let pending = b"next object";
            let error = crate::transaction::fail_dir_sync(&dir, stage, || writer.write_blob(pending)).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EIO));
            assert!(!writer.has_in_slab(&Oid::hash_git_object(ObjKind::Blob, pending)));
            let visible = read_manifest(&dir).unwrap();
            assert_eq!(visible.segments.len(), if stage == 2 { 2 } else { 1 });
            assert_eq!(writer.segment_count(), visible.segments.len());
            let new = writer.write_blob(pending).unwrap();
            writer.sync_slab().unwrap();
            drop(writer);
            let cold = ObjectStore::open_readonly(&dir, None).unwrap();
            assert_eq!(cold.read_raw(&old).unwrap().1, b"original object");
            assert_eq!(cold.read_raw(&new).unwrap().1, pending);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_object_store_directory_sync_errors_abort_open() {
        for stage in 0..2 {
            let dir = std::env::temp_dir().join(format!("giv-open-sync-{}", crate::meta::unique_suffix()));
            crate::transaction::fail_dir_sync(&dir, stage, || {
                assert!(ObjectStore::open(&dir, None).is_err());
            });
            assert_eq!(manifest_path(&dir).exists(), stage == 1);
            let writer = ObjectStore::open(&dir, None).unwrap();
            let oid = writer.write_blob(b"after recovery").unwrap();
            writer.sync_slab().unwrap();
            drop(writer);
            let cold = ObjectStore::open_readonly(&dir, None).unwrap();
            assert_eq!(cold.read_raw(&oid).unwrap().1, b"after recovery");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn readonly_refresh_and_compact_gc() {
        let tmp = std::env::temp_dir().join(format!("giv-compact-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let writer = ObjectStore::open(&tmp, None).unwrap();
        let reader = ObjectStore::open_readonly(&tmp, None).unwrap();

        let keep_oid = writer.write_blob(b"reachable payload\n").unwrap();
        let dead_oid = writer.write_blob(b"orphan unreachable blob\n").unwrap();
        writer.sync_slab().unwrap();

        // Cross-node readonly reader discovers newly appended objects incrementally.
        assert!(!reader.has_in_slab(&keep_oid));
        let added = reader.refresh().unwrap();
        assert_eq!(added, 2);
        assert_eq!(&*reader.blob(&keep_oid).unwrap(), b"reachable payload\n");
        assert_eq!(reader.refresh().unwrap(), 0);

        // Compact with GC keeping only `keep_oid`.
        let mut keep = HashSet::new();
        keep.insert(keep_oid);
        let report = writer.compact(Some(&keep), 0).unwrap();
        assert_eq!(report.kept_objects, 1);
        assert_eq!(report.reclaimed_objects, 1);
        assert_eq!(report.after_segments, 2);
        assert_eq!(report.deferred_segments, 0);
        assert!(report.after_bytes < report.before_bytes);
        assert!(writer.has_in_slab(&keep_oid));
        assert!(!writer.has_in_slab(&dead_oid));
        assert_eq!(&*writer.blob(&keep_oid).unwrap(), b"reachable payload\n");

        // Fresh open after compaction sees only kept objects.
        drop(writer);
        drop(reader);
        let reopened = ObjectStore::open(&tmp, None).unwrap();
        assert_eq!(reopened.stats().slab_objects, 1);
        assert_eq!(&*reopened.blob(&keep_oid).unwrap(), b"reachable payload\n");
        assert!(!reopened.has_in_slab(&dead_oid));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compact_grace_period_defers_unlink_and_sweeps_on_expiry() {
        let tmp = std::env::temp_dir().join(format!("giv-grace-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let writer = ObjectStore::open(&tmp, None).unwrap();
        let reader = ObjectStore::open_readonly(&tmp, None).unwrap();
        let keep_oid = writer.write_blob(b"keep during grace\n").unwrap();
        let dead_oid = writer.write_blob(b"drop during grace\n").unwrap();
        writer.sync_slab().unwrap();
        assert_eq!(reader.refresh().unwrap(), 2);

        // Compact with a 3600s grace window: seg-000001.gseg remains on disk while manifest.json bumps generation.
        let mut keep = HashSet::new();
        keep.insert(keep_oid);
        let rep = writer.compact(Some(&keep), 3600).unwrap();
        assert_eq!(rep.deferred_segments, 1);
        assert!(rep.manifest_generation >= 2);
        assert!(seg_path(&tmp, 1).exists());
        assert!(manifest_path(&tmp).exists());

        // Existing readonly reader can still read before refresh, and atomically switches generation on refresh.
        assert_eq!(&*reader.blob(&keep_oid).unwrap(), b"keep during grace\n");
        reader.refresh().unwrap();
        assert_eq!(reader.stats().manifest_generation, rep.manifest_generation);
        assert_eq!(&*reader.blob(&keep_oid).unwrap(), b"keep during grace\n");
        assert!(!reader.has_in_slab(&dead_oid));

        // Fresh open during grace period skips retired seg-1 via manifest.json, so dead_oid does NOT resurrect!
        drop(writer);
        let reopened = ObjectStore::open(&tmp, None).unwrap();
        assert_eq!(reopened.stats().slab_objects, 1);
        assert_eq!(reopened.stats().retired_segments, 1);
        assert!(!reopened.has_in_slab(&dead_oid));
        assert!(seg_path(&tmp, 1).exists()); // not yet expired

        // Simulate grace expiry by setting retire_after to 0 in manifest.json, then sweep!
        let mut m = read_manifest(&tmp).unwrap();
        m.retired[0].retire_after = 0;
        write_manifest(&tmp, &m).unwrap();
        let unlinked = reopened.sweep_retired().unwrap();
        assert_eq!(unlinked, 1);
        assert!(!seg_path(&tmp, 1).exists());
        assert_eq!(reopened.stats().retired_segments, 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn gradual_lru_eviction_and_trim_caches_preserve_hot_entries() {
        let tmp = std::env::temp_dir().join(format!("giv-lru-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp, None).unwrap();
        let mut tree_oids = Vec::new();
        for i in 0..10u8 {
            let b = store.write_blob(&[i; 64]).unwrap();
            let t = store
                .write_tree(Tree::from_entries(vec![TreeEntry {
                    name: format!("f{i}").into_bytes().into_boxed_slice(),
                    kind: EntryKind::File,
                    oid: b,
                    size: 64,
                }]))
                .unwrap();
            tree_oids.push(t);
        }
        // Touch tree_oids[0] so it becomes the hottest entry even though it was inserted first!
        let _ = store.tree(&tree_oids[0]).unwrap();
        store.trim_caches(0.5);
        let cached = store.trees.read().unwrap();
        assert!(cached.len() <= 5 && cached.len() >= 4, "len={}", cached.len());
        assert!(cached.contains_key(&tree_oids[0]), "hottest tree must survive trim_caches");
        assert!(!cached.contains_key(&tree_oids[1]), "coldest tree should be evicted first");
        drop(cached);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn odb_capacity_check_uses_the_cause_not_the_outer_message() {
        use gix::error::{ErrorExt, Message};

        let slots = Message::new("index capacity").with("current", 2usize).with("needed", 7usize);
        let wrapped = slots.and_raise(Message::new("refresh failed"));
        assert!(is_odb_capacity_error(&io::Error::other(wrapped)));
        let oversized = Message::new("oversized multi-pack index").with("limit", 10usize).raise();
        assert!(!is_odb_capacity_error(&io::Error::other(oversized)));
        assert!(!is_odb_capacity_error(&io::Error::other("path: too few index slots")));
    }

    #[test]
    fn base_git_lookup_distinguishes_an_unreadable_pack_directory_from_a_miss() {
        let tmp = std::env::temp_dir().join(format!("giv-base-lookup-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let base = tmp.join("base");
        fs::create_dir_all(&base).unwrap();
        gix::init_bare(&base).unwrap();
        let store = ObjectStore::open(&tmp.join("slab"), Some(&base)).unwrap();
        let missing = Oid([0xab; 20]).to_hex();
        assert_eq!(store.resolve_oid_prefix(&missing).unwrap(), None);

        // ENOTDIR works even when the test runs as root.
        let pack = base.join("objects/pack");
        fs::remove_dir(&pack).unwrap();
        fs::write(&pack, b"not a directory").unwrap();
        assert!(store.resolve_oid_prefix(&missing).is_err());
        assert!(store.resolve_oid_prefix(&missing[..12]).is_err());
        assert_eq!(store.base_git.as_ref().unwrap().epoch.load(AtomOrd::Acquire), 1);
        fs::remove_file(&pack).unwrap();
        fs::create_dir(&pack).unwrap();
        assert_eq!(store.resolve_oid_prefix(&missing).unwrap(), None);
        drop(store);
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn base_git_reopens_odb_when_packs_exceed_initial_slots() {
        use std::process::Command;

        let run_git = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                // Detached maintenance after commit can coalesce packs or race
                // the explicit loose-objects pass below.
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
                .env("GIT_AUTHOR_NAME", "giv")
                .env("GIT_AUTHOR_EMAIL", "giv@test")
                .env("GIT_COMMITTER_NAME", "giv")
                .env("GIT_COMMITTER_EMAIL", "giv@test")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };

        let tmp = std::env::temp_dir().join(format!("giv-base-slots-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let git_dir = tmp.join("base");
        let slab_dir = tmp.join("objects");
        fs::create_dir_all(&git_dir).unwrap();
        run_git(&git_dir, &["init", "-q", "-b", "main", "."]);
        fs::write(git_dir.join("seed.txt"), "seed\n").unwrap();
        run_git(&git_dir, &["add", "-A"]);
        run_git(&git_dir, &["commit", "-q", "-m", "seed"]);
        run_git(&git_dir, &["repack", "-q", "-d"]);

        // Open with only 2 fixed slots on base_git so incremental packs force slot exhaustion.
        let store = ObjectStore::open_mode_with_slots(
            &slab_dir,
            Some(&git_dir),
            false,
            gix::odb::store::init::Slots::Given(2),
            2,
        )
        .unwrap();

        let seed_oid = Oid::from_hex(run_git(&git_dir, &["rev-parse", "HEAD"]).trim()).unwrap();
        assert!(store.has_object(&seed_oid).unwrap());

        // Add 8 incremental packs to base_git (simulating repeated exports / loose-objects maintenance).
        let mut latest = seed_oid;
        for i in 0..8 {
            fs::write(git_dir.join(format!("p{i}.txt")), format!("base-pack-{i}\n")).unwrap();
            run_git(&git_dir, &["add", "-A"]);
            run_git(&git_dir, &["commit", "-q", "-m", &format!("c{i}")]);
            run_git(&git_dir, &["maintenance", "run", "--quiet", "--task=loose-objects"]);
            run_git(&git_dir, &["prune-packed", "--quiet"]);
            latest = Oid::from_hex(run_git(&git_dir, &["rev-parse", "HEAD"]).trim()).unwrap();
        }

        let pack_dir = git_dir.join(".git/objects/pack");
        let indices = fs::read_dir(&pack_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "idx"))
            .count();
        assert_eq!(indices, 9, "expected a seed pack and eight incremental packs");
        assert!(!pack_dir.join("multi-pack-index").exists());

        // Writing new slab objects must not fail or break dedup even before reopen.
        let new_blob = store.write_blob(b"slab-only-payload\n").unwrap();
        assert_eq!(&*store.blob(&new_blob).unwrap(), b"slab-only-payload\n");

        // Reading the latest commit from pack #9 in base_git must transparently reopen base_git.
        assert!(
            store.has_object(&latest).unwrap(),
            "missing packed commit {latest}, epoch={}, git reports {}",
            store.base_git.as_ref().unwrap().epoch.load(AtomOrd::Acquire),
            run_git(&git_dir, &["count-objects", "-v"])
        );
        let tree = store.commit_tree(&latest).unwrap();
        let entry = store.lookup_path(&tree, b"p7.txt").unwrap().unwrap();
        assert_eq!(&*store.blob(&entry.oid).unwrap(), b"base-pack-7\n");
        assert!(store.base_git.as_ref().unwrap().epoch.load(AtomOrd::Acquire) >= 2);

        // A real repack may collapse those indices into one. A new tip must
        // still be visible to the same reader without requiring slot exhaustion.
        run_git(&git_dir, &["commit", "-q", "--allow-empty", "-m", "after pack growth"]);
        let tip = Oid::from_hex(run_git(&git_dir, &["rev-parse", "HEAD"]).trim()).unwrap();
        run_git(&git_dir, &["repack", "-q", "-a", "-d"]);
        run_git(&git_dir, &["multi-pack-index", "write"]);
        assert!(store.has_object(&tip).unwrap());
        assert_eq!(store.commit_tree(&tip).unwrap(), tree);

        // Simulate two replacements in one timestamp tick. gix can retain the
        // old index on a miss even though the pack directory has changed.
        let midx = pack_dir.join("multi-pack-index");
        let before = fs::metadata(&midx).unwrap().modified().unwrap();
        run_git(&git_dir, &["commit", "-q", "--allow-empty", "-m", "same MIDX mtime"]);
        let second = Oid::from_hex(run_git(&git_dir, &["rev-parse", "HEAD"]).trim()).unwrap();
        run_git(&git_dir, &["repack", "-q", "-a", "-d"]);
        run_git(&git_dir, &["multi-pack-index", "write"]);
        File::open(&midx).unwrap().set_modified(before).unwrap();
        let base = store.base_git.as_ref().unwrap();
        let epoch = base.epoch.load(AtomOrd::Acquire);
        store.write_blob(b"write-side miss").unwrap();
        assert_eq!(base.epoch.load(AtomOrd::Acquire), epoch);
        assert!(store.has_object(&second).unwrap(), "stale MIDX for {second}");
        assert_eq!(store.commit_tree(&second).unwrap(), tree);

        assert!(!store.has_object(&Oid::ZERO).unwrap());
        let epoch = base.epoch.load(AtomOrd::Acquire);
        assert!(!store.has_object(&Oid::ZERO).unwrap());
        assert_eq!(base.epoch.load(AtomOrd::Acquire), epoch);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn patch_tree_handles_file_to_dir_and_dir_to_file_replacement() {
        let tmp = std::env::temp_dir().join(format!("giv-patch-replace-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();

        let f_oid = store.write_blob(b"file-body\n").unwrap();
        let c_oid = store.write_blob(b"child-body\n").unwrap();
        let empty = store.empty_tree_oid().unwrap();

        // Start with regular file `foo`.
        let t1 = store
            .patch_tree(
                empty,
                &[TreePatch::Set {
                    path: b"foo".to_vec(),
                    kind: EntryKind::File,
                    oid: f_oid,
                    size: 10,
                }],
            )
            .unwrap();

        // Replace file `foo` with directory `foo/bar.txt` (BTreeMap order: Delete("foo") then Set("foo/bar.txt")).
        let t2 = store
            .patch_tree(
                t1,
                &[
                    TreePatch::Delete { path: b"foo".to_vec() },
                    TreePatch::Set {
                        path: b"foo/bar.txt".to_vec(),
                        kind: EntryKind::File,
                        oid: c_oid,
                        size: 11,
                    },
                ],
            )
            .unwrap();
        let found = store.lookup_path(&t2, b"foo/bar.txt").unwrap().unwrap();
        assert_eq!(found.oid, c_oid);

        // Replace directory `foo/bar.txt` back with regular file `foo` (Set("foo") then Delete("foo/bar.txt")).
        let t3 = store
            .patch_tree(
                t2,
                &[
                    TreePatch::Set {
                        path: b"foo".to_vec(),
                        kind: EntryKind::File,
                        oid: f_oid,
                        size: 10,
                    },
                    TreePatch::Delete {
                        path: b"foo/bar.txt".to_vec(),
                    },
                ],
            )
            .unwrap();
        let found_f = store.lookup_path(&t3, b"foo").unwrap().unwrap();
        assert_eq!(found_f.kind, EntryKind::File);
        assert_eq!(found_f.oid, f_oid);
        assert!(store.lookup_path(&t3, b"foo/bar.txt").unwrap().is_none());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compact_guarded_preserves_inflight_writes() {
        let tmp = std::env::temp_dir().join(format!("giv-gc-guard-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();

        let keep_oid = store.write_blob(b"already-reachable\n").unwrap();
        let dead_oid = store.write_blob(b"unreachable-garbage\n").unwrap();

        // Start a GC scan; simulate a concurrent writer persisting a brand-new blob after the scan began.
        let guard = store.begin_gc_scan();
        let mut keep = HashSet::new();
        keep.insert(keep_oid);
        let inflight_oid = store.write_blob(b"written-during-gc-scan\n").unwrap();

        let rep = store.compact_guarded(keep, guard, 0).unwrap();
        assert_eq!(rep.reclaimed_objects, 1);
        assert!(store.has_in_slab(&keep_oid));
        assert!(store.has_in_slab(&inflight_oid));
        assert!(!store.has_in_slab(&dead_oid));
        assert_eq!(&*store.blob(&inflight_oid).unwrap(), b"written-during-gc-scan\n");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn concurrent_read_raw_survives_compaction() {
        let tmp = std::env::temp_dir().join(format!("giv-compact-race-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let store = Arc::new(ObjectStore::open(&tmp, None).unwrap());
        let mut live_oids = Vec::new();
        for i in 0..32u32 {
            let oid = store.write_blob(format!("live-payload-{i:04}\n").as_bytes()).unwrap();
            live_oids.push((oid, format!("live-payload-{i:04}\n")));
        }
        let keep: HashSet<Oid> = live_oids.iter().map(|(o, _)| *o).collect();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let readers: Vec<_> = (0..4)
            .map(|_| {
                let s = store.clone();
                let items = live_oids.clone();
                let done = stop.clone();
                std::thread::spawn(move || {
                    while !done.load(AtomOrd::Relaxed) {
                        for (oid, expected) in &items {
                            let (kind, data) = s.read_raw(oid).expect("read_raw must not fail during compact");
                            assert_eq!(kind, ObjKind::Blob);
                            assert_eq!(data, expected.as_bytes());
                        }
                    }
                })
            })
            .collect();

        for i in 0..20 {
            let _ = store.write_blob(format!("ephemeral-garbage-{i}\n").as_bytes()).unwrap();
            store.compact(Some(&keep), 0).unwrap();
        }
        stop.store(true, AtomOrd::Relaxed);
        for h in readers {
            h.join().unwrap();
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn failed_open_unlocks_writer_even_with_inherited_descriptor() {
        let dir = std::env::temp_dir().join(format!("giv-lock-inherited-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let lock = acquire_writer_lock(&dir).unwrap();
        let inherited = lock.0.try_clone().unwrap();
        crate::transaction::fail_dir_sync(&dir, 0, || {
            assert!(ObjectStore::open_locked(
                &dir,
                None,
                Some(lock),
                slots_for_min(DEFAULT_MIN_ODB_SLOTS),
                DEFAULT_MIN_ODB_SLOTS,
            )
            .is_err());
        });
        let writer = ObjectStore::open(&dir, None).unwrap();
        drop(inherited);
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writer_lock_rejects_concurrent_writable_open_and_allows_readonly() {
        let tmp = std::env::temp_dir().join(format!("giv-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let writer = ObjectStore::open(&tmp, None).unwrap();
        // Second writable open on the same objects dir must fail while first holds `.writer.lock`.
        assert!(ObjectStore::open(&tmp, None).is_err());
        // Read-only peer open must succeed concurrently.
        let ro = ObjectStore::open_readonly(&tmp, None).unwrap();
        drop(ro);
        drop(writer);
        // After writer drops (explicit LOCK_UN), a new writable open succeeds cleanly.
        let writer2 = ObjectStore::open(&tmp, None).unwrap();
        drop(writer2);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compact_guarded_pins_dedup_hit_during_gc_scan() {
        let tmp = std::env::temp_dir().join(format!("giv-gc-dedup-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();

        let keep_oid = store.write_blob(b"keep-me\n").unwrap();
        // Write a blob that is currently unreachable from roots, then start a GC scan.
        let dup_oid = store.write_blob(b"reused-during-gc-scan\n").unwrap();
        let guard = store.begin_gc_scan();
        // Concurrent commit re-writes identical content (slab dedup hit!) while GC scan is active.
        let rewritten = store.write_blob(b"reused-during-gc-scan\n").unwrap();
        assert_eq!(rewritten, dup_oid);

        let mut keep = HashSet::new();
        keep.insert(keep_oid);
        let _rep = store.compact_guarded(keep, guard, 0).unwrap();
        assert!(store.has_in_slab(&keep_oid));
        assert!(store.has_in_slab(&dup_oid), "dedup-hit object written during GC scan must not be collected");
        assert_eq!(&*store.blob(&dup_oid).unwrap(), b"reused-during-gc-scan\n");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn patch_tree_replace_dir_does_not_resurrect_and_delete_under_file_is_noop() {
        let tmp = std::env::temp_dir().join(format!("giv-patch-dir-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();

        let old_oid = store.write_blob(b"old\n").unwrap();
        let new_oid = store.write_blob(b"new\n").unwrap();
        let reg_oid = store.write_blob(b"reg\n").unwrap();
        let empty = store.empty_tree_oid().unwrap();

        let t1 = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set { path: b"dir/old.txt".to_vec(), kind: EntryKind::File, oid: old_oid, size: 4 },
                    TreePatch::Set { path: b"reg.txt".to_vec(), kind: EntryKind::File, oid: reg_oid, size: 4 },
                ],
            )
            .unwrap();

        // Delete("dir") + Set("dir/new.txt") must NOT resurrect `dir/old.txt`,
        // and Delete("reg.txt/child") must NOT delete the regular file `reg.txt`.
        let t2 = store
            .patch_tree(
                t1,
                &[
                    TreePatch::Delete { path: b"dir".to_vec() },
                    TreePatch::Set { path: b"dir/new.txt".to_vec(), kind: EntryKind::File, oid: new_oid, size: 4 },
                    TreePatch::Delete { path: b"reg.txt/child".to_vec() },
                ],
            )
            .unwrap();
        assert!(store.lookup_path(&t2, b"dir/old.txt").unwrap().is_none(), "deleted dir child must not resurrect");
        assert_eq!(store.lookup_path(&t2, b"dir/new.txt").unwrap().unwrap().oid, new_oid);
        assert_eq!(store.lookup_path(&t2, b"reg.txt").unwrap().unwrap().oid, reg_oid);

        // Overlong OID prefix (>40 chars) must return None cleanly.
        assert!(store.resolve_oid_prefix(&"a".repeat(41)).unwrap().is_none());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn gidx_v2_disk_backed_fanout_and_prefix_lookup() {
        let tmp = std::env::temp_dir().join(format!("giv-gidx2-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut oids = Vec::new();
        {
            let store = ObjectStore::open(&tmp, None).unwrap();
            for i in 0..400u32 {
                let payload = format!("object payload number {i:04} with deterministic content\n");
                oids.push((store.write_blob(payload.as_bytes()).unwrap(), payload));
            }
            store.seal_on_shutdown().unwrap();
        }

        // Reopen: all 400 objects should live in disk-backed GIV2 SealedIndex (0 in active in-memory HashMap!).
        let store = ObjectStore::open(&tmp, None).unwrap();
        let st = store.stats();
        assert_eq!(st.active_index_objects, 0, "sealed objects must not bloat active RAM index");
        assert_eq!(st.sealed_index_objects, 400);
        assert_eq!(st.sealed_index_segments, 1);

        for (oid, expected) in &oids {
            assert!(store.has_in_slab(oid));
            assert_eq!(store.blob(oid).unwrap().as_slice(), expected.as_bytes());
            let prefix = &oid.to_hex()[..10];
            assert_eq!(store.resolve_oid_prefix(prefix).unwrap(), Some(*oid));
        }

        // Verify readonly peer also opens GIV2 disk-backed without loading into active index.
        let ro = ObjectStore::open_readonly(&tmp, None).unwrap();
        assert_eq!(ro.stats().active_index_objects, 0);
        assert_eq!(ro.stats().sealed_index_objects, 400);
        assert_eq!(ro.blob(&oids[123].0).unwrap().as_slice(), oids[123].1.as_bytes());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn delta_compaction_and_gc_base_reclamation_safety() {
        let tmp = std::env::temp_dir().join(format!("giv-delta-compact-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp, None).unwrap();
        let mut base = Vec::new();
        for i in 0..1000 {
            base.extend_from_slice(format!("record {i:05}: deterministic monorepo source content line\n").as_bytes());
        }
        let mut versions = Vec::new();
        for v in 0..8usize {
            let mut body = base.clone();
            let pos = 1000 + v * 250;
            body.splice(pos..pos + 10, format!("EDIT_VER_{v}").bytes());
            let oid = store.write_blob(&body).unwrap();
            versions.push((oid, body));
        }
        store.sync_slab().unwrap();

        let rep = store.compact(None, 0).unwrap();
        assert!(rep.delta_objects >= 5, "expected delta compression across versions: {rep:?}");
        assert!(rep.delta_saved_bytes > 10_000, "expected substantial delta byte savings: {rep:?}");
        assert!(rep.after_bytes < rep.before_bytes, "compacted slab should shrink: {rep:?}");
        assert_eq!(store.stats().active_index_objects, 0);
        assert_eq!(store.stats().sealed_index_objects, versions.len());

        // Every version must reconstruct bit-for-bit identically.
        for (oid, body) in &versions {
            assert_eq!(store.read_raw(oid).unwrap().1, *body);
        }

        // Now GC away all versions except the last one (even if it was delta-encoded on a reclaimed base!).
        let mut keep = HashSet::new();
        keep.insert(versions.last().unwrap().0);
        let gc_rep = store.compact(Some(&keep), 0).unwrap();
        assert_eq!(gc_rep.kept_objects, 1);
        assert_eq!(gc_rep.reclaimed_objects, versions.len() - 1);
        assert_eq!(store.read_raw(&versions.last().unwrap().0).unwrap().1, versions.last().unwrap().1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn on_write_delta_hint_chain_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("giv-delta-hint-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp, None).unwrap();
        let mut cur = Vec::new();
        for i in 0..1500 {
            cur.extend_from_slice(format!("fn func_{i:04}() {{ println!(\"hello {i}\"); }}\n").as_bytes());
        }
        let mut prev_oid = store.write_blob(&cur).unwrap();
        let mut chain = vec![(prev_oid, cur.clone())];

        for step in 1..=6usize {
            let mut next = cur.clone();
            let at = step * 1000;
            next.splice(at..at + 12, format!("PATCHED_{step:04}").bytes());
            let oid = store.write_blob_with_base(&next, Some(&prev_oid)).unwrap();
            chain.push((oid, next.clone()));
            prev_oid = oid;
            cur = next;
        }
        store.sync_slab().unwrap();

        for (oid, expected) in &chain {
            let (kind, bytes) = store.read_raw(oid).unwrap();
            assert_eq!(kind, ObjKind::Blob);
            assert_eq!(bytes, *expected);
            let (_, hdr_len) = store.object_header(oid).unwrap();
            assert_eq!(hdr_len, expected.len() as u64);
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_trees_bounded_caps_ram_and_respects_sparse_while_deep_paths_load_lazily() {
        let tmp = std::env::temp_dir().join(format!("giv-lazy-tree-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp, None).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        // Build 32 top-level buckets x 4 nested dirs with distinct content = 161 unique tree OIDs.
        let mut patches = Vec::new();
        let mut deep_blob = empty;
        for b in 0..32 {
            for s in 0..4 {
                let body = format!("hello lazy monorepo pkg={b:02} sub={s}\n");
                let blob = store.write_blob(body.as_bytes()).unwrap();
                if b == 31 && s == 3 {
                    deep_blob = blob;
                }
                let p = format!("pkg_{b:02}/sub_{s}/file.rs");
                patches.push(TreePatch::Set {
                    path: p.into_bytes(),
                    kind: EntryKind::File,
                    oid: blob,
                    size: body.len() as u64,
                });
            }
        }
        let root = store.patch_tree(empty, &patches).unwrap();
        store.sync_slab().unwrap();
        drop(store);

        // Reopen with cold tree cache.
        let cold = ObjectStore::open(&tmp, None).unwrap();
        assert_eq!(cold.cached_tree_count(), 0);
        let loaded = cold.load_trees_bounded(&root, 12, None, 4).unwrap();
        assert_eq!(loaded, 12, "bounded preload must stop cleanly at max_trees");
        assert!(
            cold.cached_tree_count() <= 12,
            "cold tree cache should stay bounded at <= 12, got {}",
            cold.cached_tree_count()
        );

        // A deep path beyond the preloaded frontier still resolves cleanly on demand!
        let deep = cold.lookup_path(&root, b"pkg_31/sub_3/file.rs").unwrap();
        assert!(deep.is_some(), "deep uncached tree must resolve lazily via store.tree()");
        assert_eq!(deep.unwrap().oid, deep_blob);
        drop(cold);

        // Sparse-aware preload only warms directories matching the sparse include set.
        let cold_sparse = ObjectStore::open(&tmp, None).unwrap();
        let sp = crate::workspace::SparseSpec {
            include: vec!["pkg_07".into()],
            exclude: vec!["pkg_07/sub_3".into()],
        }
        .normalized();
        let sparse_loaded = cold_sparse.load_trees_bounded(&root, 256, Some(&sp), 4).unwrap();
        // root + pkg_07 + sub_0 + sub_1 + sub_2 = 5 trees (NOT all 161, and sub_3 excluded!).
        assert_eq!(sparse_loaded, 5, "sparse preload should load only root + allowed subtree");
        assert_eq!(cold_sparse.cached_tree_count(), 5);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn gc_publisher_fence_excludes_writers_between_root_collection_and_compaction() {
        let tmp = std::env::temp_dir().join(format!("giv-gc-publisher-fence-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp, None).unwrap();

        let tx = store.begin_write_tx();
        assert!(
            store.gc_publish.try_write().is_err(),
            "a write transaction must exclude the compaction publisher fence"
        );
        drop(tx);
        assert!(store.gc_publish.try_write().is_ok());

        let mut scan = store.begin_gc_scan();
        scan.freeze_publishers();
        assert!(
            store.gc_publish.try_read().is_err(),
            "a frozen scan must block new root publishers"
        );
        drop(scan);
        assert!(store.gc_publish.try_read().is_ok());

        let _ = fs::remove_dir_all(&tmp);
    }
}
