//! FUSE3 mount serving CitC-style thin workspaces and read-only snapshots from `givd`.
//!
//! Improvements baked in from wsfs production measurements:
//! - 128 KiB `blksize` (cuts small-write syscall storms on network FS / Python / cp)
//! - 2048 open-file LRU cache (avoids open/close thrashing at 200+ workspaces)
//! - No `.git` file, no Git index, no `index.lock`; hidden lookup-only `.giv-ws` marker
//! - First-class read-only snapshot mounts (zero upper dir, EROFS on writes)

use crate::lfs::{self, LfsStore};
use crate::longpath;
use crate::meta::MetaStore;
use crate::oid::Oid;
use crate::path_index::PathIndex;
use crate::store::{EntryKind, ObjectStore};
use crate::submodule::SubmoduleRegistry;
use crate::workspace::{
    join, natural, split, Found, Low, Orphan, Paths, ReadCtx, Workspace, FILE_NANOS, FILE_TIME, HASH_BITS, HIDDEN,
};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig,
    LockOwner, Notifier, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{CString, OsStr};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const KEEP: Duration = Duration::from_secs(365 * 24 * 3600);
const BRIEF: Duration = Duration::from_secs(1);
const OPEN_FILES: usize = 2048;
const BLKSIZE: u32 = 128 * 1024;

type Res<T> = Result<T, Errno>;
type VirtualDirEntry = (Vec<u8>, FileType, Option<FileAttr>);

fn stale() -> Errno {
    Errno::from_i32(libc::ESTALE)
}

fn missing_upper(error: io::Error) -> Errno {
    if error.kind() == io::ErrorKind::NotFound {
        Errno::EIO
    } else {
        Errno::from(error)
    }
}

const MAX_SLOT: u64 = (1u64 << (64 - HASH_BITS)) - 1;

#[derive(Default)]
pub struct Table {
    pub by_slot: HashMap<u64, Arc<Workspace>>,
    pub by_name: BTreeMap<String, u64>,
    pub by_token: HashMap<String, u64>,
    pub pending: HashSet<String>,
    pub slots: u64,
}

impl Table {
    /// Allocates a workspace slot in `1..=MAX_SLOT`, monotonically advancing until wrap and then
    /// recycling only slots not currently in `by_slot` (erroring only if all 1M slots are simultaneously live).
    pub fn alloc_slot(&mut self) -> io::Result<u64> {
        for _ in 0..MAX_SLOT {
            self.slots = if self.slots >= MAX_SLOT { 1 } else { self.slots + 1 };
            if !self.by_slot.contains_key(&self.slots) {
                return Ok(self.slots);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "workspace slot table exhausted",
        ))
    }
}

struct OpenFile {
    file: Arc<File>,
    writable: bool,
    used: u64,
    identity: (u64, u64),
}

type OpenMap = HashMap<u64, OpenFile>;

#[derive(Default)]
struct OpenCache {
    files: OpenMap,
    // Avoid scanning the whole cache under the shared lock on every eviction.
    by_age: BTreeMap<u64, u64>,
    tick: u64,
}

impl OpenCache {
    fn hit(&mut self, id: u64, write: bool) -> Option<Arc<File>> {
        let entry = self.files.get_mut(&id)?;
        if write && !entry.writable {
            return None;
        }
        self.by_age.remove(&entry.used);
        self.tick += 1;
        entry.used = self.tick;
        self.by_age.insert(entry.used, id);
        Some(entry.file.clone())
    }

    fn remove(&mut self, id: u64) -> Option<OpenFile> {
        let entry = self.files.remove(&id)?;
        self.by_age.remove(&entry.used);
        Some(entry)
    }
}

#[derive(Default)]
pub struct IoTimes {
    calls: AtomicU64,
    bytes: AtomicU64,
    gate_ns: AtomicU64,
    resolve_ns: AtomicU64,
    backend_ns: AtomicU64,
    max_ns: AtomicU64,
    slow: AtomicU64,
}

impl IoTimes {
    fn record(&self, start: Instant, entered: Instant, resolved: Instant, bytes: usize) {
        let now = Instant::now();
        let total = (now - start).as_nanos() as u64;
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.gate_ns
            .fetch_add((entered - start).as_nanos() as u64, Ordering::Relaxed);
        self.resolve_ns
            .fetch_add((resolved - entered).as_nanos() as u64, Ordering::Relaxed);
        self.backend_ns
            .fetch_add((now - resolved).as_nanos() as u64, Ordering::Relaxed);
        self.max_ns.fetch_max(total, Ordering::Relaxed);
        if total >= 100_000_000 {
            self.slow.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "calls": self.calls.load(Ordering::Relaxed), "bytes": self.bytes.load(Ordering::Relaxed),
            "gate_ns": self.gate_ns.load(Ordering::Relaxed), "resolve_ns": self.resolve_ns.load(Ordering::Relaxed),
            "backend_ns": self.backend_ns.load(Ordering::Relaxed), "max_ns": self.max_ns.load(Ordering::Relaxed),
            "ge_100ms": self.slow.load(Ordering::Relaxed)
        })
    }
}

#[derive(Default)]
pub struct Files {
    open: Mutex<OpenCache>,
    /// Serializes the rare read-only-file chmod/open/restore fallback so concurrent opens never race.
    chmod_lock: Mutex<()>,
}

impl Files {
    fn get(
        &self,
        id: u64,
        write: bool,
        late_times: bool,
        dirty_mtime: &Mutex<HashSet<u64>>,
        path: impl FnOnce() -> PathBuf,
    ) -> io::Result<Arc<File>> {
        if let Some(file) = self.open.lock().unwrap().hit(id, write) {
            return Ok(file);
        }
        let path = path();
        let (file, writable) = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => (file, true),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && !write => (
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path)?,
                false,
            ),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let _g = self.chmod_lock.lock().unwrap();
                let mode = fs::symlink_metadata(&path)?.permissions().mode();
                fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o200))?;
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path);
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
                (file?, true)
            }
            Err(e) => return Err(e),
        };
        self.put(id, file, writable, late_times, dirty_mtime)
    }

    fn get_rel(
        &self,
        id: u64,
        write: bool,
        late_times: bool,
        dirty_mtime: &Mutex<HashSet<u64>>,
        ws: &Workspace,
        rel: &[u8],
    ) -> io::Result<Arc<File>> {
        if !longpath::needs_dirfd(&ws.upper_dir, rel) {
            return self.get(id, write, late_times, dirty_mtime, || ws.real(rel));
        }
        if let Some(file) = self.open.lock().unwrap().hit(id, write) {
            return Ok(file);
        }
        let upper = ws.upper_fd();
        let ufd = upper.raw();
        let (file, writable) = match longpath::open_file(
            &ws.upper_dir,
            ufd,
            rel,
            libc::O_RDWR | libc::O_NOFOLLOW,
            0,
        ) {
            Ok(file) => (file, true),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && !write => (
                longpath::open_file(
                    &ws.upper_dir,
                    ufd,
                    rel,
                    libc::O_RDONLY | libc::O_NOFOLLOW,
                    0,
                )?,
                false,
            ),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let _g = self.chmod_lock.lock().unwrap();
                let st = longpath::lstat(&ws.upper_dir, ufd, rel)?;
                let mode = (st.st_mode as u32) & 0o7777;
                longpath::chmod(&ws.upper_dir, ufd, rel, mode | 0o200)?;
                let file = longpath::open_file(
                    &ws.upper_dir,
                    ufd,
                    rel,
                    libc::O_RDWR | libc::O_NOFOLLOW,
                    0,
                );
                let _ = longpath::chmod(&ws.upper_dir, ufd, rel, mode);
                (file?, true)
            }
            Err(e) => return Err(e),
        };
        self.put(id, file, writable, late_times, dirty_mtime)
    }

    fn put(
        &self,
        id: u64,
        file: File,
        writable: bool,
        late_times: bool,
        dirty_mtime: &Mutex<HashSet<u64>>,
    ) -> io::Result<Arc<File>> {
        let meta = file.metadata()?;
        let identity = (meta.dev(), meta.ino());
        let file = Arc::new(file);
        let (replaced, evicted) = {
            let mut open = self.open.lock().unwrap();
            let replaced = open.remove(id);
            open.tick += 1;
            let tick = open.tick;
            open.files.insert(
                id,
                OpenFile {
                    file: file.clone(),
                    writable,
                    used: tick,
                    identity,
                },
            );
            open.by_age.insert(tick, id);
            let evicted = if open.files.len() > OPEN_FILES {
                let oldest = *open.by_age.first_key_value().unwrap().1;
                open.remove(oldest).map(|v| (oldest, v))
            } else {
                None
            };
            (replaced, evicted)
        };
        if late_times {
            if let Some((ev_id, ev)) = evicted {
                if dirty_mtime.lock().unwrap().remove(&ev_id) {
                    let _ = ev.file.sync_all();
                }
            }
        }
        drop(replaced);
        Ok(file)
    }

    fn identity(&self, id: u64) -> Option<(u64, u64)> {
        self.open.lock().unwrap().files.get(&id).map(|entry| entry.identity)
    }

    pub fn close(&self, id: u64) {
        let _closed = self.open.lock().unwrap().remove(id);
    }

    pub fn sync_if_open(&self, id: u64) {
        let file = self.open.lock().unwrap().files.get(&id).map(|entry| entry.file.clone());
        if let Some(f) = file {
            let _ = f.sync_all();
        }
    }

    pub fn close_slot(&self, slot: u64) {
        let _closed: Vec<_> = {
            let mut open = self.open.lock().unwrap();
            let ids: Vec<u64> = open
                .files
                .keys()
                .copied()
                .filter(|id| id >> HASH_BITS == slot)
                .collect();
            ids.into_iter().filter_map(|id| open.remove(id)).collect()
        };
    }

    pub fn len(&self) -> usize {
        self.open.lock().unwrap().files.len()
    }
}

pub use crate::daemon::MaintenanceConfig;

#[derive(Default)]
pub struct Publication {
    pub rename_pending: bool,
}

pub struct Shared {
    pub repo_dir: PathBuf,
    pub store: ObjectStore,
    pub submodules: SubmoduleRegistry,
    pub lfs: LfsStore,
    pub meta: MetaStore,
    pub path_index: Arc<PathIndex>,
    pub state: PathBuf,
    pub mount: PathBuf,
    pub control: PathBuf,
    pub worker_control: Option<PathBuf>,
    pub uid: u32,
    pub gid: u32,
    pub threads: usize,
    pub table: RwLock<Table>,
    // RPC publishers share this gate. A checkpoint needs a consistent view
    // from snapshot publication through registration in a workspace or stash.
    pub publication: RwLock<Publication>,
    // Serialize cooperating publishers after capture. The ref CAS still
    // protects against other writers (e.g. reset, land or branch deletion).
    pub publish_locks: [Mutex<()>; 64],
    pub notifier: OnceLock<Notifier>,
    pub files: Files,
    pub paths: Arc<Paths>,
    pub listed: AtomicU64,
    pub requests: [AtomicU64; 6],
    pub write_times: IoTimes,
    pub fsync_times: IoTimes,
    /// Whether the state filesystem exhibits delayed mtime settling (e.g. hf3fs); when true,
    /// written upper files are synced before reporting attributes so incremental builds (ninja) never see mtime jumps.
    pub late_times: bool,
    /// Enable kernel FUSE_WRITEBACK_CACHE (paired with per-file inode generation orphaning on set_base).
    pub writeback: bool,
    pub dirty_mtime: Mutex<HashSet<u64>>,
    pub daemon_readonly: bool,
    pub maintenance: MaintenanceConfig,
    /// Recently produced ephemeral commits/trees (e.g. `op_graft` trial stacks, `op_merge_tree` outputs)
    /// pinned for a grace window so background auto-GC cannot reclaim them before a ref/workspace attaches.
    /// Entries are `(recorded_unix_secs, oid, is_commit)`.
    pub ephemeral_roots: Mutex<VecDeque<(i64, Oid, bool)>>,
    pub gc_runs: AtomicU64,
    pub last_gc_at: AtomicU64,
    pub rss_trims: AtomicU64,
    pub shutting_down: AtomicBool,
    pub active_rpcs: (Mutex<usize>, Condvar),
}

#[derive(Clone, Copy)]
pub enum Count {
    Lookup = 0,
    Attr = 1,
    List = 2,
    Read = 3,
    Write = 4,
    Change = 5,
}

impl Shared {
    pub fn read_ctx(&self) -> ReadCtx<'_> {
        ReadCtx {
            store: &self.store,
            submodules: &self.submodules,
            lfs: &self.lfs,
        }
    }

    pub fn marker_json(&self, ws_name: &str, readonly: bool, human: bool, token: &str) -> Vec<u8> {
        let sock = if human {
            &self.control
        } else {
            self.worker_control.as_ref().unwrap_or(&self.control)
        };
        let mut bytes = serde_json::json!({
            "socket": sock.to_string_lossy(),
            "workspace": ws_name,
            "repo": self.repo_dir.to_string_lossy(),
            "mount": self.mount.to_string_lossy(),
            "readonly": readonly,
            "human": human,
            "token": token,
        })
        .to_string()
        .into_bytes();
        bytes.push(b'\n');
        bytes
    }

    pub fn changed_list(&self) {
        self.listed.store(now(), Ordering::Relaxed);
        if let Some(notifier) = self.notifier.get() {
            let _ = notifier.inval_inode(INodeNo::ROOT, 0, 0);
        }
    }

    fn count(&self, what: Count) {
        self.requests[what as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn workspace(&self, id: u64) -> Res<Arc<Workspace>> {
        self.table
            .read()
            .unwrap()
            .by_slot
            .get(&(id >> HASH_BITS))
            .cloned()
            .ok_or_else(stale)
    }

    fn named(&self, name: &[u8]) -> Res<Arc<Workspace>> {
        let name = std::str::from_utf8(name).map_err(|_| Errno::ENOENT)?;
        let table = self.table.read().unwrap();
        table
            .by_name
            .get(name)
            .and_then(|slot| table.by_slot.get(slot))
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    fn directory(&self, id: u64, modified: u64, perm: u16) -> FileAttr {
        let modified = time(modified, 0);
        FileAttr {
            ino: INodeNo(id),
            size: 0,
            blocks: 0,
            atime: modified,
            mtime: modified,
            ctime: modified,
            crtime: modified,
            kind: FileType::Directory,
            perm,
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLKSIZE,
            flags: 0,
        }
    }

    fn mount_attr(&self) -> FileAttr {
        self.directory(1, self.listed.load(Ordering::Relaxed), 0o755)
    }

    fn lower_attr(&self, id: u64, low: &Low, generation: u64, modified: u64, readonly: bool) -> FileAttr {
        let (kind, mut perm) = match low.kind {
            EntryKind::File => (FileType::RegularFile, 0o644),
            EntryKind::Exec => (FileType::RegularFile, 0o755),
            EntryKind::Link => (FileType::Symlink, 0o777),
            EntryKind::Dir | EntryKind::Module => {
                return self.directory(id, FILE_TIME + generation, if readonly { 0o555 } else { 0o755 });
            }
        };
        if readonly && kind != FileType::Symlink {
            perm &= !0o222;
        }
        let modified = time(modified / 1_000_000_000, (modified % 1_000_000_000) as u32);
        FileAttr {
            size: low.size,
            blocks: low.size.div_ceil(512),
            kind,
            perm,
            nlink: 1,
            atime: modified,
            mtime: modified,
            ctime: modified,
            crtime: modified,
            ..self.directory(id, FILE_TIME, 0)
        }
    }

    fn upper_attr(&self, id: u64, meta: &Metadata) -> FileAttr {
        let accessed = time(meta.atime().max(0) as u64, meta.atime_nsec().max(0) as u32);
        let modified = time(meta.mtime().max(0) as u64, meta.mtime_nsec().max(0) as u32);
        let changed = time(meta.ctime().max(0) as u64, meta.ctime_nsec().max(0) as u32);
        FileAttr {
            ino: INodeNo(id),
            size: if meta.is_dir() { 0 } else { meta.size() },
            blocks: meta.blocks(),
            atime: accessed,
            mtime: modified,
            ctime: changed,
            crtime: modified,
            kind: kind_of(meta),
            perm: (meta.mode() & 0o7777) as u16,
            nlink: meta.nlink() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            rdev: meta.rdev() as u32,
            blksize: BLKSIZE,
            flags: 0,
        }
    }

    fn upper_attr_stat(&self, id: u64, st: &libc::stat) -> FileAttr {
        let accessed = time(st.st_atime.max(0) as u64, st.st_atime_nsec.max(0) as u32);
        let modified = time(st.st_mtime.max(0) as u64, st.st_mtime_nsec.max(0) as u32);
        let changed = time(st.st_ctime.max(0) as u64, st.st_ctime_nsec.max(0) as u32);
        let mode = st.st_mode;
        let kind = file_type_from_mode(mode);
        let is_dir = kind == FileType::Directory;
        FileAttr {
            ino: INodeNo(id),
            size: if is_dir { 0 } else { st.st_size.max(0) as u64 },
            blocks: st.st_blocks.max(0) as u64,
            atime: accessed,
            mtime: modified,
            ctime: changed,
            crtime: modified,
            kind,
            perm: (mode & 0o7777) as u16,
            nlink: st.st_nlink as u32,
            uid: st.st_uid,
            gid: st.st_gid,
            rdev: st.st_rdev as u32,
            blksize: BLKSIZE,
            flags: 0,
        }
    }

    fn dir_nlink(&self, ws: &Workspace, path: &[u8], found: &Found) -> u32 {
        let view = ws.view.read().unwrap();
        let ctx = self.read_ctx();
        let Ok(Some(listing)) = view.list_shallow(&ctx, path, found) else {
            return 2;
        };
        if let crate::workspace::Listing::Tree(_, tree, hidden) = &listing {
            let removed = hidden
                .iter()
                .filter(|n| tree.get(n).is_some_and(|e| e.kind.is_dir()))
                .count();
            return 2u32.saturating_add(tree.subdirs.saturating_sub(removed as u32));
        }
        let mut subdirs: u32 = 0;
        for i in 0..listing.len() {
            if let Some((_, f)) = listing.get(i) {
                if f.is_dir() {
                    subdirs = subdirs.saturating_add(1);
                }
            }
        }
        2u32.saturating_add(subdirs)
    }

    fn resolve_low(&self, ws: &Workspace, path: &[u8], low: &Low) -> Res<Low> {
        if low.kind.is_dir() {
            return Ok(*low);
        }
        let ctx = self.read_ctx();
        let mut resolved = *low;
        if resolved.size == u64::MAX {
            resolved.size = ctx.object_size(resolved.store_id, &resolved.oid)?;
        }
        if !resolved.lfs {
            let root = ws.view.read().unwrap().root;
            resolved = ctx.enrich_entry(
                &root,
                resolved.store_id,
                path,
                resolved.kind,
                resolved.oid,
                resolved.size,
            );
        }
        Ok(resolved)
    }

    fn listed_kind(&self, ws: &Workspace, path: &[u8], found: &Found) -> Res<FileType> {
        Ok(match found {
            Found::GivMarker => FileType::RegularFile,
            Found::GivVirtual { dir } => {
                if *dir {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                }
            }
            Found::Lower(low) => entry_kind(low.kind),
            Found::Upper { dir: true, .. } => FileType::Directory,
            Found::Upper { dir: false, .. } => {
                let st = if longpath::needs_dirfd(&ws.upper_dir, path) {
                    longpath::lstat(&ws.upper_dir, ws.upper_fd().raw(), path)?
                } else {
                    longpath::lstat(&ws.upper_dir, None, path)?
                };
                file_type_from_mode(st.st_mode)
            }
        })
    }

    fn attr(&self, ws: &Workspace, path: &[u8], id: u64, found: &Found, generation: u64) -> Res<FileAttr> {
        Ok(match found {
            Found::GivMarker => FileAttr {
                perm: 0o444,
                ..self.lower_attr(
                    id,
                    &Low::main(EntryKind::File, crate::oid::Oid::ZERO, ws.marker_bytes.len() as u64),
                    0,
                    FILE_NANOS,
                    true,
                )
            },
            Found::GivVirtual { .. } => self.virtual_attr(ws, path, id)?,
            Found::Lower(low) => {
                let low = self.resolve_low(ws, path, low)?;
                let mut a = self.lower_attr(id, &low, generation, ws.modified(path), ws.readonly);
                if low.kind == EntryKind::Dir {
                    a.nlink = self.dir_nlink(ws, path, found);
                }
                a
            }
            Found::Upper { dir, under } => {
                if ws.readonly {
                    let mut a = self.directory(id, FILE_TIME + generation, 0o555);
                    a.nlink = self.dir_nlink(ws, path, found);
                    a
                } else {
                    if self.late_times && self.dirty_mtime.lock().unwrap().remove(&id) {
                        self.files.sync_if_open(id);
                    }
                    // An indexed entry missing on disk must not turn into a year-long
                    // negative dentry. Recheck the backing directory before replying.
                    let stat = || {
                        if longpath::needs_dirfd(&ws.upper_dir, path) {
                            longpath::lstat(&ws.upper_dir, ws.upper_fd().raw(), path)
                        } else {
                            longpath::lstat(&ws.upper_dir, None, path)
                        }
                    };
                    let st = match stat() {
                        Ok(st) if *dir && st.st_mode & libc::S_IFMT != libc::S_IFDIR => return Err(Errno::EIO),
                        Ok(st) => st,
                        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                        Err(_) if *dir => {
                            ws.check_upper_dir(&ws.view.read().unwrap(), path)?;
                            stat()?
                        }
                        Err(_) if matches!(self.find_shallow(ws, path)?.0, Some(Found::Upper { .. })) => {
                            return Err(Errno::EIO)
                        }
                        Err(e) => return Err(e.into()),
                    };
                    let mut a = self.upper_attr_stat(id, &st);
                    if *dir && under.is_some() {
                        a.nlink = self.dir_nlink(ws, path, found);
                    }
                    a
                }
            }
        })
    }

    fn find(&self, ws: &Workspace, path: &[u8]) -> Res<(Option<Found>, u64)> {
        let view = ws.view.read().unwrap();
        let ctx = self.read_ctx();
        Ok((view.find(&ctx, path)?, view.visible_generation()))
    }

    fn find_shallow(&self, ws: &Workspace, path: &[u8]) -> Res<(Option<Found>, u64)> {
        let view = ws.view.read().unwrap();
        let ctx = self.read_ctx();
        Ok((view.find_shallow(&ctx, path)?, view.visible_generation()))
    }

    fn stat(&self, ws: &Workspace, path: &[u8], id: u64) -> Res<FileAttr> {
        let (found, gen) = self.find_shallow(ws, path)?;
        self.attr(ws, path, id, &found.ok_or(Errno::ENOENT)?, gen)
    }

    fn path(&self, ws: &Workspace, id: u64) -> Res<Vec<u8>> {
        match ws.nodes.lock().unwrap().at(id) {
            Some((path, None)) => Ok(path),
            Some(_) => Err(Errno::ENOENT),
            None => Err(stale()),
        }
    }

    fn vacant(&self, ws: &Workspace, parent: u64, name: &[u8]) -> Res<Vec<u8>> {
        if ws.readonly {
            return Err(Errno::EROFS);
        }
        if name.len() > 255 {
            return Err(Errno::ENAMETOOLONG);
        }
        if name.starts_with(HIDDEN)
            || name == crate::workspace::MARKER_NAME
            || (self.path(ws, parent)?.is_empty() && name == crate::workspace::VIRTUAL_DIR)
        {
            return Err(Errno::EINVAL);
        }
        let dir = self.path(ws, parent)?;
        if crate::workspace::is_virtual_path(&dir) {
            return Err(Errno::EROFS);
        }
        let path = join(&dir, name);
        let view = ws.view.read().unwrap();
        let ctx = self.read_ctx();
        match view.find_shallow(&ctx, &dir)? {
            Some(f) if f.is_dir() => {}
            Some(_) => return Err(Errno::ENOTDIR),
            None => return Err(Errno::ENOENT),
        }
        if view.find_shallow(&ctx, &path)?.is_some() {
            return Err(Errno::EEXIST);
        }
        Ok(path)
    }

    fn entered(&self, ws: &Workspace, path: &[u8]) -> Res<FileAttr> {
        let id = ws.nodes.lock().unwrap().enter(path);
        self.stat(ws, path, id).inspect_err(|_| {
            ws.nodes.lock().unwrap().forget(id, 1);
        })
    }

    fn copy_up(&self, ws: &Workspace, path: &[u8], low: &Low) -> Res<()> {
        if ws.readonly {
            return Err(Errno::EROFS);
        }
        let _one = ws.copy.lock().unwrap();
        if matches!(self.find_shallow(ws, path)?.0, Some(Found::Upper { .. })) {
            return Ok(());
        }
        ws.ensure_dirs(split(path).0)?;
        let ctx = self.read_ctx();
        ws.materialize_rel(&ctx, low, path, true, ws.modified(path))?;
        ws.view.write().unwrap().add_upper(path, false);
        ws.track_upper(path)?;
        Ok(())
    }

    fn virtual_base_bytes(&self, ws: &Workspace) -> Vec<u8> {
        let base = ws.view.read().unwrap().base;
        let tref = ws
            .target_ref
            .read()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "HEAD".into());
        format!("{base}\n{tref}\n").into_bytes()
    }

    fn virtual_modified_bytes(&self, ws: &Workspace) -> Res<Vec<u8>> {
        let ctx = self.read_ctx();
        let entries = ws.status_locked(&ctx, false)?;
        let mut out = String::new();
        for e in entries {
            out.push_str(&e.path);
            out.push('\n');
        }
        Ok(out.into_bytes())
    }

    fn virtual_status_bytes(&self, ws: &Workspace) -> Res<Vec<u8>> {
        let ctx = self.read_ctx();
        let entries = ws.status_locked(&ctx, false)?;
        let (base, root, generation, sparse) = {
            let v = ws.view.read().unwrap();
            (v.base, v.root, v.visible_generation(), v.sparse.clone())
        };
        let target_ref = ws.target_ref.read().unwrap().clone();
        let auto_snaps = ws.list_auto_snaps();
        self.meta.check_view()?;
        let val = serde_json::json!({
            "workspace": ws.name,
            "base": base,
            "root": root,
            "generation": generation,
            "target_ref": target_ref,
            "human": ws.human,
            "sparse": sparse,
            "dirty_count": entries.len(),
            "auto_snapshots": auto_snaps.len(),
            "latest_snapshot": auto_snaps.last().map(|s| &s.snapshot_id),
        });
        let mut bytes = serde_json::to_vec_pretty(&val).map_err(|_| Errno::EIO)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    fn virtual_snapshot_ids(&self, ws: &Workspace) -> Res<Vec<String>> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for entry in ws.list_auto_snaps().into_iter().rev() {
            if self.meta.has_snapshot(&entry.snapshot_id) && seen.insert(entry.snapshot_id.clone()) {
                out.push(entry.snapshot_id);
            }
        }
        for snap in self.meta.list_snapshots() {
            if snap.workspace == ws.name && snap.tree_oid.is_some() && seen.insert(snap.id.clone()) {
                out.push(snap.id);
            }
        }
        // The checkpoint may have become ambiguous while collecting the IDs.
        self.meta.check_view()?;
        Ok(out)
    }

    fn resolve_virtual_snapshot<'a>(&self, rest: &'a [u8]) -> Res<(crate::oid::Oid, &'a [u8])> {
        let (sid_bytes, sub) = match rest.iter().position(|&b| b == b'/') {
            Some(pos) => (&rest[..pos], &rest[pos + 1..]),
            None => (rest, &b""[..]),
        };
        let sid = std::str::from_utf8(sid_bytes).map_err(|_| Errno::ENOENT)?;
        let snap = self.meta.get_snapshot(sid);
        self.meta.check_view()?;
        let tree_oid = snap.and_then(|s| s.tree_oid).ok_or(Errno::ENOENT)?;
        Ok((tree_oid, sub))
    }

    fn virtual_attr(&self, ws: &Workspace, path: &[u8], id: u64) -> Res<FileAttr> {
        let make_file = |size: u64, perm: u16| FileAttr {
            perm,
            ..self.lower_attr(
                id,
                &Low::main(EntryKind::File, crate::oid::Oid::ZERO, size),
                0,
                FILE_NANOS,
                true,
            )
        };
        if path == crate::workspace::VIRTUAL_DIR || path == b".giv/snapshots" {
            return Ok(self.directory(id, FILE_TIME, 0o555));
        }
        if path == b".giv/HEAD" {
            return Ok(make_file(41, 0o444));
        }
        if path == b".giv/base" {
            return Ok(make_file(self.virtual_base_bytes(ws).len() as u64, 0o444));
        }
        if path == b".giv/modified" {
            return Ok(make_file(self.virtual_modified_bytes(ws)?.len() as u64, 0o444));
        }
        if path == b".giv/status" {
            return Ok(make_file(self.virtual_status_bytes(ws)?.len() as u64, 0o444));
        }
        if let Some(rest) = path.strip_prefix(b".giv/snapshots/") {
            let (tree_oid, sub) = self.resolve_virtual_snapshot(rest)?;
            if sub.is_empty() {
                return Ok(self.directory(id, FILE_TIME, 0o555));
            }
            let entry = self
                .store
                .lookup_path_shallow(&tree_oid, sub)?
                .ok_or(Errno::ENOENT)?;
            let size = if entry.kind.is_dir() {
                0
            } else {
                self.store.object_size(&entry.oid)?
            };
            return Ok(self.lower_attr(
                id,
                &Low::main(entry.kind, entry.oid, size),
                0,
                FILE_NANOS,
                true,
            ));
        }
        Err(Errno::ENOENT)
    }

    fn read_virtual_bytes(&self, ws: &Workspace, path: &[u8]) -> Res<Vec<u8>> {
        if path == b".giv/HEAD" {
            return Ok(format!("{}\n", ws.view.read().unwrap().base).into_bytes());
        }
        if path == b".giv/base" {
            return Ok(self.virtual_base_bytes(ws));
        }
        if path == b".giv/modified" {
            return self.virtual_modified_bytes(ws);
        }
        if path == b".giv/status" {
            return self.virtual_status_bytes(ws);
        }
        if let Some(rest) = path.strip_prefix(b".giv/snapshots/") {
            let (tree_oid, sub) = self.resolve_virtual_snapshot(rest)?;
            if sub.is_empty() {
                return Err(Errno::EISDIR);
            }
            let entry = self
                .store
                .lookup_path_shallow(&tree_oid, sub)?
                .ok_or(Errno::ENOENT)?;
            if entry.kind.is_dir() {
                return Err(Errno::EISDIR);
            }
            return Ok((*self.store.blob(&entry.oid)?).clone());
        }
        Err(Errno::ENOENT)
    }

    fn list_virtual_dir(
        &self,
        ws: &Workspace,
        path: &[u8],
        plus: bool,
    ) -> Res<Vec<VirtualDirEntry>> {
        let mut out = Vec::new();
        if path == crate::workspace::VIRTUAL_DIR {
            for (name, kind) in [
                (&b"HEAD"[..], FileType::RegularFile),
                (&b"base"[..], FileType::RegularFile),
                (&b"modified"[..], FileType::RegularFile),
                (&b"status"[..], FileType::RegularFile),
                (&b"snapshots"[..], FileType::Directory),
            ] {
                let child = join(path, name);
                let node = ws.nodes.lock().unwrap().peek(&child).unwrap_or(ws.root_id() | natural(&child));
                if plus {
                    match self.virtual_attr(ws, &child, node) {
                        Ok(attr) => out.push((name.to_vec(), attr.kind, Some(attr))),
                        Err(_) => continue,
                    }
                } else {
                    out.push((name.to_vec(), kind, None));
                }
            }
            return Ok(out);
        }
        if path == b".giv/snapshots" {
            for sid in self.virtual_snapshot_ids(ws)? {
                let kind = FileType::Directory;
                let attr = plus.then(|| {
                    let child = join(path, sid.as_bytes());
                    let node = ws.nodes.lock().unwrap().peek(&child).unwrap_or(ws.root_id() | natural(&child));
                    self.directory(node, FILE_TIME, 0o555)
                });
                out.push((sid.into_bytes(), kind, attr));
            }
            return Ok(out);
        }
        if let Some(rest) = path.strip_prefix(b".giv/snapshots/") {
            let (tree_oid, sub) = self.resolve_virtual_snapshot(rest)?;
            let dir_oid = if sub.is_empty() {
                tree_oid
            } else {
                let entry = self
                    .store
                    .lookup_path_shallow(&tree_oid, sub)?
                    .ok_or(Errno::ENOENT)?;
                if !entry.kind.is_dir() {
                    return Err(Errno::ENOTDIR);
                }
                entry.oid
            };
            let tree = if plus {
                self.store.tree(&dir_oid)?
            } else {
                self.store.tree_shallow(&dir_oid)?
            };
            for e in &tree.entries {
                let child = join(path, &e.name);
                let node = ws.nodes.lock().unwrap().peek(&child).unwrap_or(ws.root_id() | natural(&child));
                let kind = entry_kind(e.kind);
                let attr = plus.then(|| {
                    self.lower_attr(node, &Low::main(e.kind, e.oid, e.size), 0, FILE_NANOS, true)
                });
                out.push((e.name.to_vec(), kind, attr));
            }
            return Ok(out);
        }
        Err(Errno::ENOTDIR)
    }

    fn is_dynamic_virtual(path: &[u8]) -> bool {
        crate::workspace::is_virtual_path(path) && !path.starts_with(b".giv/snapshots/")
    }

    fn read_lower_data(&self, low: &Low) -> Res<Data> {
        let ctx = self.read_ctx();
        if low.lfs {
            let raw = ctx.blob(low.store_id, &low.oid)?;
            if let Some(ptr) = lfs::parse_pointer(&raw) {
                if let Ok(f) = self.lfs.open_object(&ptr.sha256) {
                    return Ok(Data::File(f));
                }
            }
            return Ok(Data::Blob(raw));
        }
        if low.store_id == 0 && low.size >= crate::store::BLOCK_BLOB_MIN as u64 {
            return Ok(Data::Range(low.oid));
        }
        Ok(Data::Blob(ctx.blob(low.store_id, &low.oid)?))
    }

    fn verify_node(&self, ws: &Workspace, id: u64, expected: Option<(u64, u64)>) -> Res<()> {
        let Some((path, orphan)) = ws.nodes.lock().unwrap().at(id) else {
            return Ok(());
        };
        let check = |actual: (u64, u64)| {
            if expected.is_some_and(|expected| expected != actual) {
                Err(Errno::EIO)
            } else {
                Ok(())
            }
        };
        match orphan {
            Some(Orphan::File(kept)) => {
                let st = longpath::lstat(&kept, None, b"").map_err(missing_upper)?;
                check((st.st_dev as u64, st.st_ino as u64))
            }
            Some(Orphan::Blob(_) | Orphan::Directory(_) | Orphan::Gone) => Ok(()),
            None => {
                if !ws.view.read().unwrap().has_upper(&path) {
                    return Ok(());
                }
                let st = if longpath::needs_dirfd(&ws.upper_dir, &path) {
                    ws.check_upper_dir(&ws.view.read().unwrap(), b"")?;
                    longpath::lstat(&ws.upper_dir, ws.upper_fd().raw(), &path).map_err(missing_upper)?
                } else {
                    longpath::lstat(&ws.upper_dir, None, &path).map_err(missing_upper)?
                };
                check((st.st_dev as u64, st.st_ino as u64))
            }
        }
    }

    fn verify_cached_path(&self, ws: &Workspace, id: u64, file: &File) -> Res<()> {
        let expected = self
            .files
            .identity(id)
            .or_else(|| file.metadata().ok().map(|meta| (meta.dev(), meta.ino())));
        // Normal rename/unlink changes the node after moving the backing file.
        // Only validate while no such mutation owns the copy lock.
        if let Ok(_stable) = ws.copy.try_lock() {
            self.verify_node(ws, id, expected)?;
        }
        Ok(())
    }

    fn file(&self, ws: &Workspace, id: u64, access: FileAccess) -> Res<Data> {
        let write = access == FileAccess::Write;
        if write && ws.write_blocked() {
            return Err(Errno::EROFS);
        }
        for _ in 0..4 {
            let (path, orphan) = ws.nodes.lock().unwrap().at(id).ok_or_else(stale)?;
            let opened = match orphan {
                Some(Orphan::Directory(_) | Orphan::Gone) => return Err(stale()),
                Some(Orphan::File(kept)) => {
                    self.files
                        .get(id, write, self.late_times, &self.dirty_mtime, || kept.to_path_buf())
                }
                Some(Orphan::Blob(low)) if write => {
                    let _one = ws.copy.lock().unwrap();
                    if matches!(ws.nodes.lock().unwrap().at(id), Some((_, Some(Orphan::Blob(_))))) {
                        let p = ws.orphan_path(id);
                        let ctx = self.read_ctx();
                        ws.materialize(&ctx, &low, &p, true, ws.modified(&path))?;
                        ws.nodes.lock().unwrap().set_orphan(id, Orphan::File(Arc::new(p)));
                    }
                    continue;
                }
                Some(Orphan::Blob(low)) => return self.read_lower_data(&low),
                None => match self.find_shallow(ws, &path)?.0 {
                    None => return Err(Errno::ENOENT),
                    Some(Found::GivMarker) if write => return Err(Errno::EACCES),
                    Some(Found::GivMarker) => return Ok(Data::Blob(Arc::new(ws.marker_bytes.clone()))),
                    Some(Found::GivVirtual { .. }) if write => return Err(Errno::EROFS),
                    Some(Found::GivVirtual { .. }) => return Ok(Data::Blob(Arc::new(self.read_virtual_bytes(ws, &path)?))),
                    Some(f) if f.is_dir() => return Err(Errno::EISDIR),
                    Some(Found::Lower(low)) if write => {
                        let low = self.resolve_low(ws, &path, &low)?;
                        self.copy_up(ws, &path, &low)?;
                        continue;
                    }
                    Some(Found::Lower(low)) => {
                        let low = self.resolve_low(ws, &path, &low)?;
                        return self.read_lower_data(&low);
                    }
                    Some(Found::Upper { .. }) => {
                        self.files
                            .get_rel(id, write, self.late_times, &self.dirty_mtime, ws, &path)
                    }
                },
            };
            match opened {
                Ok(f) => {
                    if access.verify() {
                        self.verify_cached_path(ws, id, &f)?;
                    }
                    return Ok(Data::File(f));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(Errno::EIO)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileAccess {
    Read,
    Write,
    Sync,
}

impl FileAccess {
    fn verify(self) -> bool {
        self != Self::Read
    }
}

enum Data {
    Range(Oid),
    Blob(Arc<Vec<u8>>),
    File(Arc<File>),
}

fn time(seconds: u64, nanos: u32) -> SystemTime {
    UNIX_EPOCH + Duration::new(seconds, nanos)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn kind_of(meta: &Metadata) -> FileType {
    FileType::from_std(meta.file_type()).unwrap_or(FileType::RegularFile)
}

fn file_type_from_mode(mode: u32) -> FileType {
    match mode & libc::S_IFMT {
        libc::S_IFDIR => FileType::Directory,
        libc::S_IFLNK => FileType::Symlink,
        libc::S_IFIFO => FileType::NamedPipe,
        libc::S_IFSOCK => FileType::Socket,
        libc::S_IFCHR => FileType::CharDevice,
        libc::S_IFBLK => FileType::BlockDevice,
        _ => FileType::RegularFile,
    }
}

fn entry_kind(kind: EntryKind) -> FileType {
    match kind {
        EntryKind::File | EntryKind::Exec => FileType::RegularFile,
        EntryKind::Link => FileType::Symlink,
        EntryKind::Dir | EntryKind::Module => FileType::Directory,
    }
}

fn timespec(t: SystemTime) -> libc::timespec {
    let since = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    libc::timespec {
        tv_sec: since.as_secs() as libc::time_t,
        tv_nsec: since.subsec_nanos() as _,
    }
}

thread_local! {
    static READ_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

macro_rules! answer {
    ($res:expr, $reply:expr, |$v:pat_param| $ok:expr) => {
        match $res {
            Ok($v) => $ok,
            Err(e) => $reply.error(e),
        }
    };
}

macro_rules! enter {
    ($shared:expr, $id:expr, $reply:expr) => {
        match $shared.workspace($id) {
            Ok(ws) => ws,
            Err(e) => return $reply.error(e),
        }
    };
}

pub struct Mount(pub Arc<Shared>);

impl Mount {
    /// Only return Ok(None) for misses that the kernel may cache.
    fn lookup_in(&self, parent: u64, name: &[u8]) -> Res<Option<FileAttr>> {
        if name.len() > 255 {
            return Err(Errno::ENAMETOOLONG);
        }
        let shared = &self.0;
        if parent == 1 {
            let ws = shared.named(name)?;
            return Ok(Some(shared.directory(
                ws.root_id(),
                FILE_TIME,
                if ws.readonly { 0o555 } else { 0o755 },
            )));
        }
        let ws = shared.workspace(parent)?;
        let _gate = ws.gate.read().unwrap();
        let dir = shared.path(&ws, parent)?;
        let path = join(&dir, name);
        let ((found, crossed_module), gen) = {
            let view = ws.view.read().unwrap();
            (
                view.lookup_shallow(&shared.read_ctx(), &path)?,
                view.visible_generation(),
            )
        };
        let Some(found) = found else {
            ws.record_missing_path(&path);
            // Snapshots and initialized submodules can appear without a workspace invalidation.
            if crossed_module || crate::workspace::is_virtual_path(&dir) || name == crate::workspace::VIRTUAL_DIR {
                return Err(Errno::ENOENT);
            }
            return Ok(None);
        };
        if !found.is_dir() && !matches!(found, Found::GivMarker | Found::GivVirtual { .. }) {
            ws.record_read_file(&path);
        }
        let id = ws.nodes.lock().unwrap().enter(&path);
        shared.attr(&ws, &path, id, &found, gen).map(Some).inspect_err(|_| {
            ws.nodes.lock().unwrap().forget(id, 1);
        })
    }

    fn attr_of(&self, id: u64) -> Res<FileAttr> {
        let shared = &self.0;
        let ws = shared.workspace(id)?;
        let _gate = ws.gate.read().unwrap();
        let (path, orphan) = ws.nodes.lock().unwrap().at(id).ok_or_else(stale)?;
        if orphan.is_none() {
            ws.record_read_file(&path);
        }
        match orphan {
            Some(Orphan::Gone) => Err(stale()),
            Some(Orphan::Directory(attr)) => Ok(*attr),
            Some(Orphan::Blob(low)) => {
                let mut a = shared.lower_attr(id, &low, 0, ws.modified(&path), ws.readonly);
                a.nlink = 0;
                Ok(a)
            }
            Some(Orphan::File(kept)) => {
                if shared.late_times && shared.dirty_mtime.lock().unwrap().remove(&id) {
                    shared.files.sync_if_open(id);
                }
                let mut a = shared.upper_attr(id, &fs::symlink_metadata(&**kept)?);
                a.nlink = 0;
                Ok(a)
            }
            None => shared.stat(&ws, &path, id),
        }
    }

    fn read_link(&self, id: u64) -> Res<Vec<u8>> {
        let shared = &self.0;
        let ws = shared.workspace(id)?;
        let _gate = ws.gate.read().unwrap();
        let (path, orphan) = ws.nodes.lock().unwrap().at(id).ok_or_else(stale)?;
        if orphan.is_none() {
            ws.record_read_file(&path);
        }
        match orphan {
            Some(Orphan::Gone) => Err(stale()),
            Some(Orphan::Blob(low)) if low.kind == EntryKind::Link => {
                Ok(shared.read_ctx().blob(low.store_id, &low.oid)?.to_vec())
            }
            Some(Orphan::File(kept)) => Ok(fs::read_link(&**kept)?.into_os_string().into_vec()),
            Some(_) => Err(Errno::EINVAL),
            None => match shared.find_shallow(&ws, &path)?.0 {
                Some(Found::Lower(low)) if low.kind == EntryKind::Link => {
                    Ok(shared.read_ctx().blob(low.store_id, &low.oid)?.to_vec())
                }
                Some(Found::GivVirtual { .. }) => {
                    if let Some(rest) = path.strip_prefix(b".giv/snapshots/") {
                        let (tree_oid, sub) = shared.resolve_virtual_snapshot(rest)?;
                        let entry = shared
                            .store
                            .lookup_path_shallow(&tree_oid, sub)?
                            .ok_or(Errno::ENOENT)?;
                        if entry.kind == EntryKind::Link {
                            return Ok((*shared.store.blob(&entry.oid)?).clone());
                        }
                    }
                    Err(Errno::EINVAL)
                }
                Some(Found::Upper { .. }) => Ok(longpath::readlink(&ws.upper_dir, ws.upper_fd().raw(), &path)?),
                Some(_) => Err(Errno::EINVAL),
                None => Err(Errno::ENOENT),
            },
        }
    }

    fn set_attr(
        &self,
        id: u64,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
    ) -> Res<FileAttr> {
        let shared = &self.0;
        let ws = shared.workspace(id)?;
        let _gate = ws.gate.read().unwrap();
        if ws.write_blocked() {
            return Err(Errno::EROFS);
        }
        let (path, orphan) = ws.nodes.lock().unwrap().at(id).ok_or_else(stale)?;
        let is_orphan = orphan.is_some();
        enum Target {
            Abs(PathBuf),
            Rel(Vec<u8>),
        }
        let target = match orphan {
            Some(Orphan::Directory(_) | Orphan::Gone) => return Err(stale()),
            Some(Orphan::File(kept)) => Target::Abs(kept.to_path_buf()),
            Some(Orphan::Blob(low)) => {
                let _one = ws.copy.lock().unwrap();
                let cur = ws.nodes.lock().unwrap().at(id);
                match cur {
                    Some((_, Some(Orphan::File(kept)))) => Target::Abs(kept.to_path_buf()),
                    Some((_, Some(Orphan::Blob(_)))) => {
                        let p = ws.orphan_path(id);
                        let ctx = shared.read_ctx();
                        ws.materialize(&ctx, &low, &p, true, ws.modified(&path))?;
                        ws.nodes.lock().unwrap().set_orphan(id, Orphan::File(Arc::new(p.clone())));
                        Target::Abs(p)
                    }
                    _ => return Err(stale()),
                }
            }
            None => match shared.find(&ws, &path)?.0 {
                None => return Err(Errno::ENOENT),
                Some(Found::GivMarker) | Some(Found::GivVirtual { .. }) => return Err(Errno::EROFS),
                Some(Found::Lower(low)) if low.kind.is_dir() => {
                    ws.ensure_dirs(&path)?;
                    Target::Rel(path.clone())
                }
                Some(Found::Lower(low)) => {
                    shared.copy_up(&ws, &path, &low)?;
                    Target::Rel(path.clone())
                }
                Some(Found::Upper { .. }) => Target::Rel(path.clone()),
            },
        };

        let upper = ws.upper_fd();
        let ufd = upper.raw();
        if let Some(new_size) = size {
            let f = match &target {
                Target::Abs(real) => shared
                    .files
                    .get(id, true, shared.late_times, &shared.dirty_mtime, || real.clone())?,
                Target::Rel(rel) => shared
                    .files
                    .get_rel(id, true, shared.late_times, &shared.dirty_mtime, &ws, rel)?,
            };
            f.set_len(new_size)?;
            if shared.late_times {
                let _ = f.sync_all();
                shared.dirty_mtime.lock().unwrap().remove(&id);
            }
        }
        if let Some(m) = mode {
            match &target {
                Target::Abs(real) => fs::set_permissions(real, fs::Permissions::from_mode(m & 0o7777))?,
                Target::Rel(rel) => longpath::chmod(&ws.upper_dir, ufd, rel, m & 0o7777)?,
            }
        }
        if atime.is_some() || mtime.is_some() {
            let ts = |v: Option<TimeOrNow>| match v {
                Some(TimeOrNow::SpecificTime(t)) => timespec(t),
                Some(TimeOrNow::Now) => libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_NOW,
                },
                None => libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_OMIT,
                },
            };
            let specs = [ts(atime), ts(mtime)];
            match &target {
                Target::Abs(real) => {
                    let cpath = CString::new(real.as_os_str().as_bytes()).map_err(|_| Errno::EINVAL)?;
                    unsafe {
                        if libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), specs.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) != 0 {
                            return Err(io::Error::last_os_error().into());
                        }
                    }
                }
                Target::Rel(rel) => longpath::utimens(&ws.upper_dir, ufd, rel, &specs)?,
            }
        }
        if size.is_some() || mode.is_some() {
            ws.mark_dirty();
        }
        let mut attr = match &target {
            Target::Abs(real) => shared.upper_attr(id, &fs::symlink_metadata(real)?),
            Target::Rel(rel) => {
                let st = longpath::lstat(&ws.upper_dir, ufd, rel)?;
                shared.upper_attr_stat(id, &st)
            }
        };
        if is_orphan {
            attr.nlink = 0;
        }
        Ok(attr)
    }

    fn make(
        &self,
        parent: u64,
        name: &[u8],
        dir: bool,
        build: impl FnOnce(&Workspace, &[u8]) -> io::Result<Option<File>>,
    ) -> Res<FileAttr> {
        if std::str::from_utf8(name).is_err() {
            return Err(Errno::EINVAL);
        }
        let shared = &self.0;
        if parent == 1 {
            return Err(Errno::EPERM);
        }
        let ws = shared.workspace(parent)?;
        let _gate = ws.gate.read().unwrap();
        if ws.write_blocked() {
            return Err(Errno::EROFS);
        }
        let _one = ws.copy.lock().unwrap();
        let path = shared.vacant(&ws, parent, name)?;
        ws.ensure_dirs(split(&path).0)?;
        let opened = build(&ws, &path)?;
        ws.view.write().unwrap().add_upper(&path, dir);
        if !dir {
            ws.track_upper(&path)?;
        }
        let attr = shared.entered(&ws, &path)?;
        if let Some(f) = opened {
            shared
                .files
                .put(attr.ino.0, f, true, shared.late_times, &shared.dirty_mtime)?;
        }
        ws.record_created_path(&path);
        ws.mark_dirty();
        Ok(attr)
    }

    // With NO_OPENDIR_SUPPORT there is no per-open handle to pin. Keep the
    // attributes on the lookup reference until FORGET, never on the reused name.
    fn removed_dir(&self, ws: &Workspace, path: &[u8]) -> Res<Orphan> {
        let Some(id) = ws.nodes.lock().unwrap().peek(path) else {
            return Ok(Orphan::Gone);
        };
        let mut attr = self.0.stat(ws, path, id)?;
        attr.nlink = 0;
        Ok(Orphan::Directory(Arc::new(attr)))
    }

    fn remove(&self, parent: u64, name: &[u8], dir: bool) -> Res<()> {
        if name.len() > 255 {
            return Err(Errno::ENAMETOOLONG);
        }
        let shared = &self.0;
        if parent == 1 {
            return Err(Errno::EPERM);
        }
        let ws = shared.workspace(parent)?;
        let _gate = ws.gate.read().unwrap();
        if ws.write_blocked() {
            return Err(Errno::EROFS);
        }
        let path = join(&shared.path(&ws, parent)?, name);
        let _one = ws.copy.lock().unwrap();
        let found = shared.find(&ws, &path)?.0.ok_or(Errno::ENOENT)?;
        match (found.is_dir(), dir) {
            (true, false) => return Err(Errno::EISDIR),
            (false, true) => return Err(Errno::ENOTDIR),
            _ => {}
        }
        if dir {
            let view = ws.view.read().unwrap();
            let ctx = shared.read_ctx();
            if !view.list_shallow(&ctx, &path, &found)?.is_none_or(|l| l.is_empty()) {
                return Err(Errno::ENOTEMPTY);
            }
        }
        let removed = if dir {
            self.removed_dir(&ws, &path)?
        } else {
            Orphan::Gone
        };
        match found {
            Found::GivMarker | Found::GivVirtual { .. } => Err(Errno::EROFS),
            Found::Lower(low) => {
                let white = ws.prepare_whiteouts(Some(&path), None)?;
                white.commit(&mut ws.view.write().unwrap());
                ws.nodes
                    .lock()
                    .unwrap()
                    .orphan(&path, if dir { removed } else { Orphan::Blob(low) });
                ws.record_removed_path(&path);
                ws.mark_dirty();
                Ok(())
            }
            Found::Upper { under, .. } => {
                ws.ensure_dirs(split(&path).0)?;
                let white = ws.prepare_whiteouts(under.is_some().then_some(path.as_slice()), None)?;
                let upper = ws.upper_fd();
                let mut view = ws.view.write().unwrap();
                if dir {
                    ws.remove_dir(&path)?;
                    view.remove_upper(&path);
                    ws.nodes.lock().unwrap().orphan(&path, removed);
                } else {
                    // Do not hold upper_fd across a possible directory rebuild.
                    drop(upper);
                    ws.unlink_upper_file(&mut view, &path)?;
                }
                white.commit(&mut view);
                ws.record_removed_path(&path);
                ws.mark_dirty();
                Ok(())
            }
        }
    }

    fn rename_in(&self, parent: u64, name: &[u8], new_parent: u64, new_name: &[u8], flags: RenameFlags) -> Res<()> {
        if std::str::from_utf8(new_name).is_err() {
            return Err(Errno::EINVAL);
        }
        if name.len() > 255 || new_name.len() > 255 {
            return Err(Errno::ENAMETOOLONG);
        }
        let shared = &self.0;
        if parent == 1 || new_parent == 1 {
            return Err(Errno::EPERM);
        }
        if parent >> HASH_BITS != new_parent >> HASH_BITS {
            return Err(Errno::EXDEV);
        }
        if flags.contains(RenameFlags::RENAME_WHITEOUT) {
            return Err(Errno::EINVAL);
        }
        let is_exchange = flags.contains(RenameFlags::RENAME_EXCHANGE);
        if is_exchange && flags.contains(RenameFlags::RENAME_NOREPLACE) {
            return Err(Errno::EINVAL);
        }
        let ws = shared.workspace(parent)?;
        if ws.readonly {
            return Err(Errno::EROFS);
        }
        let moves_dir = {
            let _gate = ws.gate.read().unwrap();
            let from = join(&shared.path(&ws, parent)?, name);
            let src_dir = shared.find(&ws, &from)?.0.ok_or(Errno::ENOENT)?.is_dir();
            if is_exchange {
                let to = join(&shared.path(&ws, new_parent)?, new_name);
                let dst_dir = shared.find(&ws, &to)?.0.ok_or(Errno::ENOENT)?.is_dir();
                src_dir || dst_dir
            } else {
                src_dir
            }
        };
        let (_rg, _wg) = if moves_dir || is_exchange {
            (None, Some(ws.gate.write().unwrap()))
        } else {
            (Some(ws.gate.read().unwrap()), None)
        };
        let from = join(&shared.path(&ws, parent)?, name);
        let to = join(&shared.path(&ws, new_parent)?, new_name);
        if ws.write_blocked() {
            return Err(Errno::EROFS);
        }
        if new_name.starts_with(HIDDEN) || new_name == crate::workspace::MARKER_NAME {
            return Err(Errno::EINVAL);
        }
        if from == to {
            return Ok(());
        }
        let _one = ws.copy.lock().unwrap();
        let source = shared.find(&ws, &from)?.0.ok_or(Errno::ENOENT)?;
        let target = shared.find(&ws, &to)?.0;
        if matches!(source, Found::GivMarker | Found::GivVirtual { .. })
            || matches!(target, Some(Found::GivMarker | Found::GivVirtual { .. }))
            || crate::workspace::is_virtual_path(&to)
        {
            return Err(Errno::EROFS);
        }
        ws.check_upper_dir(&ws.view.read().unwrap(), b"")?;
        let covered = |f: &Found| matches!(f, Found::Lower(_) | Found::Upper { under: Some(_), .. });

        // Copy up at the source before recording a deletion. A failed copy
        // leaves the original tree visible, and moving a directory takes one
        // rename rather than a sequence of destructive child moves.
        let ctx = shared.read_ctx();
        let materialize_side = |side_path: &[u8], side_found: &Found| -> Res<()> {
            match side_found {
                Found::Lower(low) if !low.kind.is_dir() => {
                    ws.ensure_dirs(split(side_path).0)?;
                    ws.materialize_rel(&ctx, low, side_path, true, ws.modified(side_path))?;
                    ws.view.write().unwrap().add_upper(side_path, false);
                    ws.track_upper(side_path)?;
                }
                Found::Lower(_)
                | Found::Upper {
                    dir: true,
                    under: Some(_),
                } => {
                    let mut to_mat: Vec<(Vec<u8>, Option<Low>, bool)> = Vec::new();
                    {
                        let view = ws.view.read().unwrap();
                        fn collect_lower(
                            view: &crate::workspace::View,
                            ctx: &ReadCtx<'_>,
                            cur: &[u8],
                            found: &Found,
                            out: &mut Vec<(Vec<u8>, Option<Low>, bool)>,
                        ) -> io::Result<()> {
                            let Some(listing) = view.list(ctx, cur, found)? else {
                                return Ok(());
                            };
                            for i in 0..listing.len() {
                                let Some((nm, cf)) = listing.get(i) else { continue };
                                let cp = join(cur, nm);
                                match cf {
                                    Found::GivMarker | Found::GivVirtual { .. } => {}
                                    Found::Lower(low) if low.kind.is_dir() => {
                                        out.push((cp.clone(), Some(low), true));
                                        collect_lower(view, ctx, &cp, &cf, out)?;
                                    }
                                    Found::Lower(low) => out.push((cp, Some(low), false)),
                                    Found::Upper { dir: true, .. } => {
                                        if let Some(rf) = view.find(ctx, &cp)? {
                                            collect_lower(view, ctx, &cp, &rf, out)?;
                                        }
                                    }
                                    Found::Upper { dir: false, .. } => {}
                                }
                            }
                            Ok(())
                        }
                        collect_lower(&view, &ctx, side_path, side_found, &mut to_mat)?;
                    }
                    ws.ensure_dirs(side_path)?;
                    for (p, low_opt, is_dir) in to_mat {
                        if is_dir {
                            ws.ensure_dirs(&p)?;
                        } else if let Some(low) = low_opt {
                            ws.ensure_dirs(split(&p).0)?;
                            ws.materialize_rel(&ctx, &low, &p, true, ws.modified(&p))?;
                            ws.view.write().unwrap().add_upper(&p, false);
                            ws.track_upper(&p)?;
                        }
                    }
                }
                Found::Upper { dir: true, under: None } => ws.ensure_dirs(side_path)?,
                _ => {}
            }
            Ok(())
        };

        // Handle renameat2(..., RENAME_EXCHANGE): atomically swap two existing entries (files or dirs).
        if is_exchange {
            let target = target.ok_or(Errno::ENOENT)?;
            if crate::workspace::within(&to, &from) || crate::workspace::within(&from, &to) {
                return Err(Errno::EINVAL);
            }
            if (source.is_dir() || target.is_dir()) != moves_dir {
                return Err(Errno::EAGAIN);
            }
            materialize_side(&from, &source)?;
            materialize_side(&to, &target)?;
            // The exclusive gate also covers the journaled fallback on backing
            // filesystems without atomic exchange support.
            ws.rename_upper_recorded(
                &from,
                &to,
                libc::RENAME_EXCHANGE,
                [covered(&source), covered(&target)],
                |whites| {
                    let mut view = ws.view.write().unwrap();
                    view.exchange_upper(&from, source.is_dir(), &to, target.is_dir());
                    whites.commit(&mut view);
                    ws.nodes
                        .lock()
                        .unwrap()
                        .exchange(&from, source.is_dir(), &to, target.is_dir());
                    ws.mark_dirty();
                },
            )?;
            return Ok(());
        }

        if target.is_some() && flags.contains(RenameFlags::RENAME_NOREPLACE) {
            return Err(Errno::EEXIST);
        }
        if source.is_dir() != moves_dir {
            return Err(Errno::EAGAIN);
        }
        if moves_dir {
            if crate::workspace::within(&to, &from) {
                return Err(Errno::EINVAL);
            }
            if let Some(target) = &target {
                if !target.is_dir() {
                    return Err(Errno::ENOTDIR);
                }
                let view = ws.view.read().unwrap();
                let ctx = shared.read_ctx();
                if !view.list_shallow(&ctx, &to, target)?.is_none_or(|l| l.is_empty()) {
                    return Err(Errno::ENOTEMPTY);
                }
            }
            let removed = if target.is_some() {
                self.removed_dir(&ws, &to)?
            } else {
                Orphan::Gone
            };
            ws.ensure_dirs(split(&to).0)?;
            materialize_side(&from, &source)?;
            let hide = [covered(&source), target.as_ref().is_some_and(covered)];
            ws.rename_upper_recorded(&from, &to, 0, hide, |whites| {
                let mut view = ws.view.write().unwrap();
                view.remove_upper(&to);
                view.rename_tree(&from, &to);
                whites.commit(&mut view);
                let mut nodes = ws.nodes.lock().unwrap();
                nodes.orphan(&to, removed);
                nodes.rename_tree(&from, &to);
                ws.record_removed_path(&from);
                ws.mark_dirty();
            })?;
            return Ok(());
        }
        if target.as_ref().is_some_and(Found::is_dir) {
            return Err(Errno::EISDIR);
        }
        // POSIX rename(2): if `from` and `to` are hard links to the exact same existing file, do nothing.
        if matches!((&source, &target), (Found::Upper { .. }, Some(Found::Upper { .. }))) {
            let same_node = {
                let nodes = ws.nodes.lock().unwrap();
                matches!((nodes.peek(&from), nodes.peek(&to)), (Some(a), Some(b)) if a == b)
            };
            let upper = ws.upper_fd();
            let ufd = upper.raw();
            let same_disk = same_node
                || match (
                    longpath::lstat(&ws.upper_dir, ufd, &from),
                    longpath::lstat(&ws.upper_dir, ufd, &to),
                ) {
                    (Ok(sa), Ok(sb)) => sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino,
                    _ => false,
                };
            if same_disk {
                return Ok(());
            }
        }
        ws.ensure_dirs(split(&to).0)?;
        materialize_side(&from, &source)?;
        let upper = ws.upper_fd();
        let ufd = upper.raw();
        let mut target_had_alias = false;
        let mut replaced_orph_rel: Option<Vec<u8>> = None;
        let replaced = match &target {
            Some(Found::Upper { .. }) => {
                let disk_multi_link = longpath::lstat(&ws.upper_dir, ufd, &to)
                    .is_ok_and(|st| st.st_nlink > 1);
                let has_alias = ws.nodes.lock().unwrap().has_other_alias(&to);
                if has_alias || disk_multi_link {
                    // Destination has surviving hard links: let rename atomically unlink `to`
                    // so sibling nlink drops to 1 and ctime updates immediately without orphaning.
                    target_had_alias = true;
                    None
                } else if let Some(id) = ws.nodes.lock().unwrap().peek(&to) {
                    let orph_rel = ws.orphan_rel(id);
                    let kept = Arc::new(ws.orphan_path(id));
                    // Pin the old inode without removing the destination before
                    // the atomic rename. A failed move must leave both names.
                    longpath::hard_link(&ws.upper_dir, ufd, &to, &orph_rel)?;
                    replaced_orph_rel = Some(orph_rel);
                    Some(Orphan::File(kept))
                } else {
                    None
                }
            }
            Some(Found::Lower(low)) => Some(Orphan::Blob(*low)),
            _ => None,
        };
        drop(upper);
        let result = ws.rename_upper_recorded(&from, &to, 0, [covered(&source), false], |white| {
            replaced_orph_rel = None;
            let mut view = ws.view.write().unwrap();
            view.remove_upper(&from);
            view.add_upper(&to, false);
            white.commit(&mut view);
            let mut nodes = ws.nodes.lock().unwrap();
            if let Some(r) = replaced {
                nodes.orphan(&to, r);
            } else if target_had_alias {
                nodes.unlink_alias(&to);
            } else if target.is_some() {
                nodes.orphan(&to, Orphan::Gone);
            }
            nodes.rename(&from, &to);
            ws.record_removed_path(&from);
            ws.mark_dirty();
        });
        if let Some(orph_rel) = replaced_orph_rel {
            let _ = longpath::unlink(&ws.upper_dir, ws.upper_fd().raw(), &orph_rel);
        }
        result.map_err(Errno::from)
    }

    fn link_in(&self, ino: u64, new_parent: u64, new_name: &[u8]) -> Res<(FileAttr, u64)> {
        if std::str::from_utf8(new_name).is_err() {
            return Err(Errno::EINVAL);
        }
        let shared = &self.0;
        if new_parent == 1 {
            return Err(Errno::EPERM);
        }
        if ino >> HASH_BITS != new_parent >> HASH_BITS {
            return Err(Errno::EXDEV);
        }
        let ws = shared.workspace(ino)?;
        let _gate = ws.gate.read().unwrap();
        if ws.write_blocked() {
            return Err(Errno::EROFS);
        }
        let _one = ws.copy.lock().unwrap();
        let src_path = shared.path(&ws, ino)?;
        let dst_path = shared.vacant(&ws, new_parent, new_name)?;
        let src_found = shared.find(&ws, &src_path)?.0.ok_or(Errno::ENOENT)?;
        match src_found {
            Found::GivMarker | Found::GivVirtual { .. } => return Err(Errno::EROFS),
            f if f.is_dir() => return Err(Errno::EPERM),
            Found::Lower(low) => {
                ws.ensure_dirs(split(&src_path).0)?;
                let ctx = shared.read_ctx();
                ws.materialize_rel(&ctx, &low, &src_path, true, ws.modified(&src_path))?;
                ws.view.write().unwrap().add_upper(&src_path, false);
                ws.track_upper(&src_path)?;
            }
            Found::Upper { .. } => {}
        }
        ws.ensure_dirs(split(&dst_path).0)?;
        let upper = ws.upper_fd();
        let ufd = upper.raw();
        longpath::hard_link(&ws.upper_dir, ufd, &src_path, &dst_path)?;
        ws.view.write().unwrap().add_upper(&dst_path, false);
        ws.track_upper(&dst_path)?;
        let gen = ws
            .nodes
            .lock()
            .unwrap()
            .link_path(ino, &dst_path)
            .ok_or_else(stale)?;
        let st = longpath::lstat(&ws.upper_dir, ufd, &dst_path)?;
        let attr = shared.upper_attr_stat(ino, &st);
        ws.mark_dirty();
        Ok((attr, gen))
    }

    fn list(
        &self,
        id: u64,
        offset: u64,
        plus: bool,
        mut add: impl FnMut(u64, u64, &[u8], FileType, Option<FileAttr>) -> bool,
    ) -> Res<()> {
        let shared = &self.0;
        if id == 1 {
            let names: Vec<(String, Arc<Workspace>)> = {
                let table = shared.table.read().unwrap();
                table
                    .by_name
                    .iter()
                    .filter_map(|(n, s)| Some((n.clone(), table.by_slot.get(s)?.clone())))
                    .collect()
            };
            let here = shared.mount_attr();
            for (index, name) in [&b"."[..], &b".."[..]]
                .into_iter()
                .chain(names.iter().map(|(n, _)| n.as_bytes()))
                .enumerate()
                .skip(offset as usize)
            {
                let attr = match index.checked_sub(2) {
                    Some(at) => {
                        let ws = &names[at].1;
                        shared.directory(ws.root_id(), FILE_TIME, if ws.readonly { 0o555 } else { 0o755 })
                    }
                    None => here,
                };
                if add(
                    attr.ino.0,
                    index as u64 + 1,
                    name,
                    attr.kind,
                    plus.then_some(attr),
                ) {
                    break;
                }
            }
            return Ok(());
        }
        let ws = shared.workspace(id)?;
        let _gate = ws.gate.read().unwrap();
        let path = shared.path(&ws, id)?;
        if crate::workspace::is_virtual_path(&path) {
            let entries = shared.list_virtual_dir(&ws, &path, plus)?;
            let parent_path = split(&path).0.to_vec();
            let here_attr = shared.directory(id, FILE_TIME, 0o555);
            let parent_id = if path == crate::workspace::VIRTUAL_DIR {
                ws.root_id()
            } else {
                ws.nodes.lock().unwrap().peek(&parent_path).unwrap_or(ws.root_id())
            };
            let parent_attr = shared.directory(parent_id, FILE_TIME, 0o555);
            let fixed = 2;
            for index in offset as usize..fixed + entries.len() {
                let (name, node, kind, attr) = match index {
                    0 => (&b"."[..], id, FileType::Directory, plus.then_some(here_attr)),
                    1 => (&b".."[..], parent_id, FileType::Directory, plus.then_some(parent_attr)),
                    _ => {
                        let (ref n, kind, mut attr) = entries[index - fixed];
                        let child = join(&path, n);
                        let node = if plus {
                            ws.nodes.lock().unwrap().enter(&child)
                        } else {
                            attr.as_ref()
                                .map(|a| a.ino.0)
                                .unwrap_or_else(|| {
                                    ws.nodes
                                        .lock()
                                        .unwrap()
                                        .peek(&child)
                                        .unwrap_or(ws.root_id() | natural(&child))
                                })
                        };
                        if let Some(a) = attr.as_mut() {
                            a.ino = INodeNo(node);
                        }
                        (n.as_slice(), node, kind, attr)
                    }
                };
                if add(node, index as u64 + 1, name, kind, attr) {
                    if index >= 2 && plus {
                        ws.nodes.lock().unwrap().forget(node, 1);
                    }
                    break;
                }
            }
            return Ok(());
        }
        let (found, listing, gen) = {
            let view = ws.view.read().unwrap();
            let ctx = shared.read_ctx();
            let found = view.find_shallow(&ctx, &path)?.ok_or(Errno::ENOENT)?;
            let listing = view.list_shallow(&ctx, &path, &found)?.ok_or(Errno::ENOTDIR)?;
            (found, listing, view.visible_generation())
        };
        if offset == 0 {
            ws.record_listed_dir(&path);
        }
        // Note: `.giv-ws` is intentionally omitted from readdir so source trees stay 100% clean.
        let fixed = 2;
        for index in offset as usize..fixed + listing.len() {
            let (name, child, found): (&[u8], Vec<u8>, Found) = match index {
                0 => (b".", path.clone(), found),
                1 => (
                    b"..",
                    split(&path).0.to_vec(),
                    Found::Lower(Low::main(EntryKind::Dir, crate::oid::Oid::ZERO, 0)),
                ),
                _ => match listing.get(index - fixed) {
                    Some((n, f)) => (n, join(&path, n), f),
                    None => continue,
                },
            };
            let named = index >= 2;
            let node = match index {
                0 => id,
                1 if path.is_empty() => 1,
                _ if named && plus => ws.nodes.lock().unwrap().enter(&child),
                _ => ws
                    .nodes
                    .lock()
                    .unwrap()
                    .peek(&child)
                    .unwrap_or(ws.root_id() | natural(&child)),
            };
            let (kind, attr) = if plus {
                match shared.attr(&ws, &child, node, &found, gen) {
                    Ok(a) => (a.kind, Some(a)),
                    Err(_) => {
                        if named && plus {
                            ws.nodes.lock().unwrap().forget(node, 1);
                        }
                        continue;
                    }
                }
            } else {
                match shared.listed_kind(&ws, &child, &found) {
                    Ok(kind) => (kind, None),
                    Err(_) => continue,
                }
            };
            if add(node, index as u64 + 1, name, kind, attr) {
                if named && plus {
                    ws.nodes.lock().unwrap().forget(node, 1);
                }
                break;
            }
        }
        Ok(())
    }
}

impl Filesystem for Mount {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Plain directory enumeration only needs names and d_type. Requesting READDIRPLUS here
        // makes every small getdents64 fetch full attributes and blob sizes even for glob/listdir.
        let mut flags = vec![
            InitFlags::FUSE_PARALLEL_DIROPS,
            InitFlags::FUSE_CACHE_SYMLINKS,
            InitFlags::FUSE_NO_OPENDIR_SUPPORT,
        ];
        if self.0.writeback && !self.0.daemon_readonly {
            flags.push(InitFlags::FUSE_WRITEBACK_CACHE);
            flags.push(InitFlags::FUSE_HANDLE_KILLPRIV);
        } else {
            flags.push(InitFlags::FUSE_NO_OPEN_SUPPORT);
        }
        for flag in flags {
            let _ = config.add_capabilities(flag);
        }
        // All workspaces share one kernel background queue. Once congested, Linux
        // skips asynchronous writepages for the entire connection.
        let background = std::env::var("GIV_MAX_BACKGROUND")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|v| (2..=1024).contains(v))
            .unwrap_or(16);
        let threshold = background * 3 / 4;
        let _ = config.set_max_background(background);
        let _ = config.set_congestion_threshold(threshold);
        log::info!(
            "FUSE writeback={} max_background={background} congestion_threshold={threshold}",
            self.0.writeback
        );
        let _ = config.set_max_readahead(1 << 20);
        let _ = config.set_max_write(1 << 20);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.0.count(Count::Lookup);
        match self.lookup_in(parent.0, name.as_bytes()) {
            Ok(Some(attr)) => {
                let (gen, is_dyn_virt) = self
                    .0
                    .workspace(attr.ino.0)
                    .map(|ws| {
                        let nodes = ws.nodes.lock().unwrap();
                        let dyn_v = nodes
                            .at(attr.ino.0)
                            .is_some_and(|(p, _)| Shared::is_dynamic_virtual(&p));
                        (nodes.gen_of(attr.ino.0), dyn_v)
                    })
                    .unwrap_or((0, false));
                let ttl = if is_dyn_virt {
                    Duration::ZERO
                } else if parent.0 == 1 {
                    BRIEF
                } else {
                    KEEP
                };
                reply.entry(&ttl, &attr, Generation(gen));
            }
            Ok(None) => reply.entry(&KEEP, &self.0.directory(0, 0, 0), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn forget(&self, _req: &Request, id: INodeNo, count: u64) {
        let Ok(ws) = self.0.workspace(id.0) else { return };
        let forgotten = ws.nodes.lock().unwrap().forget(id.0, count);
        if let Some(orphan) = forgotten {
            self.0.dirty_mtime.lock().unwrap().remove(&id.0);
            self.0.files.close(id.0);
            if let Some(Orphan::File(kept)) = orphan {
                let _ = fs::remove_file(&**kept);
            }
        }
    }

    fn getattr(&self, _req: &Request, id: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        self.0.count(Count::Attr);
        if id.0 == 1 {
            return reply.attr(&BRIEF, &self.0.mount_attr());
        }
        let is_dyn_virt = self
            .0
            .workspace(id.0)
            .ok()
            .and_then(|ws| ws.nodes.lock().unwrap().at(id.0))
            .is_some_and(|(p, _)| Shared::is_dynamic_virtual(&p));
        let ttl = if is_dyn_virt { Duration::ZERO } else { KEEP };
        answer!(self.attr_of(id.0), reply, |a| reply.attr(&ttl, &a))
    }

    fn setattr(
        &self,
        _req: &Request,
        id: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        self.0.count(Count::Change);
        if id.0 == 1 {
            return reply.error(Errno::EPERM);
        }
        answer!(
            self.set_attr(id.0, mode, uid, gid, size, atime, mtime),
            reply,
            |a| reply.attr(&KEEP, &a)
        )
    }

    fn readlink(&self, _req: &Request, id: INodeNo, reply: ReplyData) {
        answer!(self.read_link(id.0), reply, |t| reply.data(&t))
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        device: u32,
        reply: ReplyEntry,
    ) {
        self.0.count(Count::Change);
        let made = self.make(parent.0, name.as_bytes(), false, |ws, rel| {
            longpath::mknod(&ws.upper_dir, ws.upper_fd().raw(), rel, mode, device)?;
            Ok(None)
        });
        answer!(made, reply, |a| reply.entry(&KEEP, &a, Generation(0)))
    }

    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, mode: u32, _umask: u32, reply: ReplyEntry) {
        self.0.count(Count::Change);
        let made = self.make(parent.0, name.as_bytes(), true, |ws, rel| {
            longpath::mkdir(&ws.upper_dir, ws.upper_fd().raw(), rel, mode & 0o7777)?;
            Ok(None)
        });
        // A generation change on the next LOOKUP invalidates an open directory inode.
        answer!(made, reply, |a| {
            let gen = self
                .0
                .workspace(a.ino.0)
                .map(|ws| ws.nodes.lock().unwrap().gen_of(a.ino.0))
                .unwrap_or(0);
            reply.entry(&KEEP, &a, Generation(gen))
        })
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.0.count(Count::Change);
        answer!(self.remove(parent.0, name.as_bytes(), false), reply, |()| reply.ok())
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.0.count(Count::Change);
        answer!(self.remove(parent.0, name.as_bytes(), true), reply, |()| reply.ok())
    }

    fn symlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, target: &Path, reply: ReplyEntry) {
        self.0.count(Count::Change);
        let made = self.make(parent.0, name.as_bytes(), false, |ws, rel| {
            longpath::symlink(&ws.upper_dir, ws.upper_fd().raw(), target.as_os_str().as_bytes(), rel)?;
            Ok(None)
        });
        answer!(made, reply, |a| reply.entry(&KEEP, &a, Generation(0)))
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        self.0.count(Count::Change);
        let mut r = self.rename_in(parent.0, name.as_bytes(), new_parent.0, new_name.as_bytes(), flags);
        if r == Err(Errno::EAGAIN) {
            r = self.rename_in(parent.0, name.as_bytes(), new_parent.0, new_name.as_bytes(), flags);
        }
        answer!(r, reply, |()| reply.ok())
    }

    fn link(
        &self,
        _req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        self.0.count(Count::Change);
        answer!(self.link_in(ino.0, newparent.0, newname.as_bytes()), reply, |(a, gen)| {
            reply.entry(&KEEP, &a, Generation(gen))
        })
    }

    fn open(&self, _req: &Request, id: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        if let Ok(ws) = self.0.workspace(id.0) {
            if flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
                let _gate = ws.gate.read().unwrap();
                if ws.write_blocked() {
                    reply.error(Errno::EROFS);
                    return;
                }
            }
            if ws.trace_enabled.load(Ordering::Relaxed) {
                if let Some((path, None)) = ws.nodes.lock().unwrap().at(id.0) {
                    ws.record_read_file(&path);
                }
            }
        }
        if self.0.writeback && !self.0.daemon_readonly {
            let is_dyn_virt = self
                .0
                .workspace(id.0)
                .ok()
                .and_then(|ws| ws.nodes.lock().unwrap().at(id.0))
                .is_some_and(|(p, _)| Shared::is_dynamic_virtual(&p));
            let flags = if is_dyn_virt {
                FopenFlags::FOPEN_DIRECT_IO
            } else {
                FopenFlags::FOPEN_KEEP_CACHE
            };
            reply.opened(FileHandle(0), flags);
        } else {
            reply.error(Errno::ENOSYS);
        }
    }

    fn read(
        &self,
        _req: &Request,
        id: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.0.count(Count::Read);
        let ws = enter!(self.0, id.0, reply);
        let _gate = ws.gate.read().unwrap();
        if ws.trace_enabled.load(Ordering::Relaxed) {
            if let Some((path, None)) = ws.nodes.lock().unwrap().at(id.0) {
                ws.record_read_file(&path);
            }
        }
        match self.0.file(&ws, id.0, FileAccess::Read) {
            Ok(Data::Range(oid)) => match self.0.store.blob_range(&oid, offset, size as usize) {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(e.into()),
            },
            Ok(Data::Blob(content)) => {
                let start = (offset as usize).min(content.len());
                reply.data(&content[start..(start + size as usize).min(content.len())]);
            }
            Ok(Data::File(file)) => READ_BUF.with(|buf| {
                let mut buf = buf.borrow_mut();
                buf.resize(size as usize, 0);
                let mut filled = 0;
                while filled < buf.len() {
                    match file.read_at(&mut buf[filled..], offset + filled as u64) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return reply.error(e.into()),
                    }
                }
                reply.data(&buf[..filled]);
            }),
            Err(e) => reply.error(e),
        }
    }

    fn write(
        &self,
        _req: &Request,
        id: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        wflags: WriteFlags,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let start = Instant::now();
        self.0.count(Count::Write);
        let ws = enter!(self.0, id.0, reply);
        let _gate = ws.gate.read().unwrap();
        let entered = Instant::now();
        let fail = |err: Errno, reply: ReplyWrite| {
            if wflags.contains(WriteFlags::FUSE_WRITE_CACHE) {
                ws.record_writeback_error(id.0, err);
            }
            reply.error(err);
        };
        match self.0.file(&ws, id.0, FileAccess::Write) {
            Ok(Data::File(file)) => {
                let resolved = Instant::now();
                let result = file.write_all_at(data, offset);
                self.0
                    .write_times
                    .record(start, entered, resolved, if result.is_ok() { data.len() } else { 0 });
                match result {
                    Ok(()) => {
                        if self.0.late_times {
                            self.0.dirty_mtime.lock().unwrap().insert(id.0);
                        }
                        ws.mark_dirty();
                        reply.written(data.len() as u32)
                    }
                    Err(e) => fail(e.into(), reply),
                }
            }
            Ok(Data::Blob(_) | Data::Range(_)) => fail(Errno::EIO, reply),
            Err(e) => fail(e, reply),
        }
    }

    fn flush(&self, _req: &Request, id: INodeNo, _fh: FileHandle, _owner: LockOwner, reply: ReplyEmpty) {
        if self.0.writeback && !self.0.daemon_readonly {
            let ws = enter!(self.0, id.0, reply);
            let _gate = ws.gate.read().unwrap();
            // Wait for a cooperating rename or unlink before checking the
            // path whose inode the kernel is closing.
            let _stable = ws.copy.lock().unwrap();
            let expected = self.0.files.identity(id.0);
            answer!(self.0.verify_node(&ws, id.0, expected), reply, |()| reply.ok())
        } else {
            reply.error(Errno::ENOSYS);
        }
    }

    fn release(
        &self,
        _req: &Request,
        _id: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsync(&self, _req: &Request, id: INodeNo, _fh: FileHandle, data_only: bool, reply: ReplyEmpty) {
        let start = Instant::now();
        let ws = enter!(self.0, id.0, reply);
        let _gate = ws.gate.read().unwrap();
        let entered = Instant::now();
        match self.0.file(&ws, id.0, FileAccess::Sync) {
            Ok(Data::File(file)) => {
                let resolved = Instant::now();
                let r = if data_only { file.sync_data() } else { file.sync_all() };
                self.0.fsync_times.record(start, entered, resolved, 0);
                answer!(r.map_err(Errno::from), reply, |()| reply.ok())
            }
            Ok(Data::Blob(_) | Data::Range(_)) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn opendir(&self, _req: &Request, _id: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.error(Errno::ENOSYS);
    }

    fn readdir(&self, _req: &Request, id: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        self.0.count(Count::List);
        let r = self.list(id.0, offset, false, |node, next, name, kind, _attr| {
            reply.add(INodeNo(node), next, kind, OsStr::from_bytes(name))
        });
        answer!(r, reply, |()| reply.ok())
    }

    fn readdirplus(&self, _req: &Request, id: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        self.0.count(Count::List);
        let ttl = if id.0 == 1 { BRIEF } else { KEEP };
        let ws_opt = if id.0 == 1 { None } else { self.0.workspace(id.0).ok() };
        let r = self.list(id.0, offset, true, |node, next, name, _kind, attr| {
            let attr = attr.expect("readdirplus entry without FileAttr");
            let gen = if id.0 == 1 {
                if node == 1 {
                    0
                } else {
                    self.0
                        .workspace(node)
                        .ok()
                        .map(|ws| ws.nodes.lock().unwrap().gen_of(node))
                        .unwrap_or(0)
                }
            } else {
                ws_opt
                    .as_ref()
                    .map(|ws| ws.nodes.lock().unwrap().gen_of(node))
                    .unwrap_or(0)
            };
            reply.add(INodeNo(node), next, OsStr::from_bytes(name), &ttl, &attr, Generation(gen))
        });
        answer!(r, reply, |()| reply.ok())
    }

    fn fsyncdir(&self, _req: &Request, id: INodeNo, _fh: FileHandle, _data_only: bool, reply: ReplyEmpty) {
        if id.0 == 1 {
            return answer!(
                crate::transaction::sync_dir(&self.0.state).map_err(Errno::from),
                reply,
                |()| reply.ok()
            );
        }
        let ws = enter!(self.0, id.0, reply);
        let _gate = ws.gate.read().unwrap();
        let result = (|| -> Res<()> {
            let (path, orphan) = ws.nodes.lock().unwrap().at(id.0).ok_or_else(stale)?;
            match orphan {
                // A detached empty directory has no live entries to flush.
                Some(Orphan::Directory(_)) => return Ok(()),
                Some(_) => return Err(Errno::ENOENT),
                None => {}
            }
            let view = ws.view.read().unwrap();
            if !ws.readonly && view.has_dir(&path) {
                ws.check_upper_dir(&view, &path)?;
                let (real, _parent) = ws.upper_path(&path)?;
                crate::transaction::sync_dir(&real)?;
            }
            Ok(())
        })();
        answer!(result, reply, |()| reply.ok())
    }

    fn statfs(&self, _req: &Request, _id: INodeNo, reply: ReplyStatfs) {
        let Ok(path) = CString::new(self.0.state.as_os_str().as_bytes()) else {
            return reply.error(Errno::EINVAL);
        };
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
            return reply.error(io::Error::last_os_error().into());
        }
        reply.statfs(
            stat.f_blocks,
            stat.f_bfree,
            stat.f_bavail,
            stat.f_files,
            stat.f_ffree,
            stat.f_bsize as u32,
            255,
            stat.f_frsize as u32,
        );
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        self.0.count(Count::Change);
        let made = self.make(parent.0, name.as_bytes(), false, |ws, rel| {
            let f = longpath::open_file(
                &ws.upper_dir,
                ws.upper_fd().raw(),
                rel,
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                mode & 0o7777,
            )?;
            let _ = f.set_permissions(fs::Permissions::from_mode(mode & 0o7777));
            Ok(Some(f))
        });
        match made {
            Ok(attr) => {
                let gen = self
                    .0
                    .workspace(attr.ino.0)
                    .map(|ws| ws.nodes.lock().unwrap().gen_of(attr.ino.0))
                    .unwrap_or(0);
                let fopen = if self.0.writeback && !self.0.daemon_readonly {
                    FopenFlags::FOPEN_KEEP_CACHE
                } else {
                    FopenFlags::empty()
                };
                reply.created(&KEEP, &attr, Generation(gen), FileHandle(0), fopen);
            }
            Err(e) => reply.error(e),
        }
    }
}
