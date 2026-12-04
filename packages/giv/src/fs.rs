//! FUSE3 mount serving CitC-style thin workspaces and read-only snapshots from `givd`.
//!
//! Improvements baked in from wsfs production measurements:
//! - 128 KiB `blksize` (cuts small-write syscall storms on network FS / Python / cp)
//! - 2048 open-file LRU cache (avoids open/close thrashing at 200+ workspaces)
//! - No `.git` file, no Git index, no `index.lock`; hidden lookup-only `.giv-ws` marker
//! - First-class read-only snapshot mounts (zero upper dir, EROFS on writes)

use crate::lfs::{self, LfsStore};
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
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const KEEP: Duration = Duration::from_secs(365 * 24 * 3600);
const BRIEF: Duration = Duration::from_secs(1);
const OPEN_FILES: usize = 2048;
const BLKSIZE: u32 = 128 * 1024;

type Res<T> = Result<T, Errno>;

fn stale() -> Errno {
    Errno::from_i32(libc::ESTALE)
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

type OpenMap = HashMap<u64, (Arc<File>, bool, u64)>;

#[derive(Default)]
pub struct Files {
    open: Mutex<(OpenMap, u64)>,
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
        {
            let mut open = self.open.lock().unwrap();
            open.1 += 1;
            let tick = open.1;
            if let Some((file, writable, used)) = open.0.get_mut(&id) {
                if *writable || !write {
                    *used = tick;
                    return Ok(file.clone());
                }
            }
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
        Ok(self.put(id, file, writable, late_times, dirty_mtime))
    }

    fn put(
        &self,
        id: u64,
        file: File,
        writable: bool,
        late_times: bool,
        dirty_mtime: &Mutex<HashSet<u64>>,
    ) -> Arc<File> {
        let file = Arc::new(file);
        let (replaced, evicted) = {
            let mut open = self.open.lock().unwrap();
            open.1 += 1;
            let tick = open.1;
            let replaced = open.0.insert(id, (file.clone(), writable, tick));
            let oldest = if open.0.len() > OPEN_FILES {
                open.0
                    .iter()
                    .filter(|(&k, _)| k != id)
                    .min_by_key(|(_, (_, _, u))| *u)
                    .map(|(&k, _)| k)
            } else {
                None
            };
            let evicted = oldest.and_then(|k| open.0.remove(&k).map(|v| (k, v)));
            (replaced, evicted)
        };
        if late_times {
            if let Some((ev_id, (ev_file, _, _))) = evicted {
                if dirty_mtime.lock().unwrap().remove(&ev_id) {
                    let _ = ev_file.sync_all();
                }
            }
        }
        drop(replaced);
        file
    }

    pub fn close(&self, id: u64) {
        let _closed = self.open.lock().unwrap().0.remove(&id);
    }

    pub fn sync_if_open(&self, id: u64) {
        let file = self.open.lock().unwrap().0.get(&id).map(|(f, _, _)| f.clone());
        if let Some(f) = file {
            let _ = f.sync_all();
        }
    }

    pub fn close_slot(&self, slot: u64) {
        let _closed: Vec<_> = {
            let mut open = self.open.lock().unwrap();
            let ids: Vec<u64> = open.0.keys().copied().filter(|id| id >> HASH_BITS == slot).collect();
            ids.into_iter().filter_map(|id| open.0.remove(&id)).collect()
        };
    }

    pub fn len(&self) -> usize {
        self.open.lock().unwrap().0.len()
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct MaintenanceConfig {
    /// Seconds between background maintenance ticks (0 disables automatic periodic GC/checkpoint).
    pub gc_interval_secs: u64,
    /// Max age in seconds of unpinned snapshots before background pruning (0 disables age pruning).
    pub snapshot_ttl_secs: u64,
    /// Minimum newest snapshots always preserved during background pruning.
    pub keep_snapshots: usize,
    /// Grace period in seconds before unlinking compacted segments (`manifest.json` retired list).
    pub compact_grace_secs: u64,
    /// Live segment count threshold triggering background slab compaction.
    pub auto_compact_segments: usize,
    /// `meta/events.jsonl` size threshold (bytes) triggering background checkpoint compaction.
    pub auto_compact_events_bytes: u64,
    /// Optional VmRSS watermark (MiB) triggering proactive LRU cache trimming (0 disables).
    pub max_rss_mb: u64,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            gc_interval_secs: 0,
            snapshot_ttl_secs: 86_400,
            keep_snapshots: 256,
            compact_grace_secs: 3_600,
            auto_compact_segments: 16,
            auto_compact_events_bytes: 16 << 20,
            max_rss_mb: 0,
        }
    }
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
    pub loaded: (Mutex<bool>, Condvar),
    pub notifier: OnceLock<Notifier>,
    pub files: Files,
    pub paths: Arc<Paths>,
    pub listed: AtomicU64,
    pub requests: [AtomicU64; 6],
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

    pub fn wait_loaded(&self) {
        let (lock, cv) = &self.loaded;
        let mut g = lock.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }
    }

    pub fn mark_loaded(&self) {
        let (lock, cv) = &self.loaded;
        *lock.lock().unwrap() = true;
        cv.notify_all();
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
            nlink: 1,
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
            nlink: if meta.is_dir() { 2 } else { meta.nlink().max(1) as u32 },
            uid: meta.uid(),
            gid: meta.gid(),
            rdev: meta.rdev() as u32,
            blksize: BLKSIZE,
            flags: 0,
        }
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
            Found::Lower(low) => self.lower_attr(id, low, generation, ws.modified(path), ws.readonly),
            Found::Upper { .. } => {
                if ws.readonly {
                    self.directory(id, FILE_TIME + generation, 0o555)
                } else {
                    if self.late_times && self.dirty_mtime.lock().unwrap().remove(&id) {
                        self.files.sync_if_open(id);
                    }
                    self.upper_attr(id, &fs::symlink_metadata(ws.real(path))?)
                }
            }
        })
    }

    fn find(&self, ws: &Workspace, path: &[u8]) -> Res<(Option<Found>, u64)> {
        let view = ws.view.read().unwrap();
        let ctx = self.read_ctx();
        Ok((view.find(&ctx, path)?, view.generation))
    }

    fn stat(&self, ws: &Workspace, path: &[u8], id: u64) -> Res<FileAttr> {
        let (found, gen) = self.find(ws, path)?;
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
        match view.find(&ctx, &dir)? {
            Some(f) if f.is_dir() => {}
            Some(_) => return Err(Errno::ENOTDIR),
            None => return Err(Errno::ENOENT),
        }
        if view.find(&ctx, &path)?.is_some() {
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
        if matches!(self.find(ws, path)?.0, Some(Found::Upper { .. })) {
            return Ok(());
        }
        ws.ensure_dirs(split(path).0)?;
        let ctx = self.read_ctx();
        ws.materialize(&ctx, low, &ws.real(path), true, ws.modified(path))?;
        ws.view.write().unwrap().add_upper(path, false);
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
            (v.base, v.root, v.generation, v.sparse.clone())
        };
        let target_ref = ws.target_ref.read().unwrap().clone();
        let auto_snaps = ws.list_auto_snaps();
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

    fn virtual_snapshot_ids(&self, ws: &Workspace) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for entry in ws.list_auto_snaps().into_iter().rev() {
            if seen.insert(entry.snapshot_id.clone()) {
                out.push(entry.snapshot_id);
            }
        }
        for snap in self.meta.list_snapshots() {
            if snap.workspace == ws.name && snap.tree_oid.is_some() && seen.insert(snap.id.clone()) {
                out.push(snap.id);
            }
        }
        out
    }

    fn resolve_virtual_snapshot<'a>(&self, rest: &'a [u8]) -> Res<(crate::oid::Oid, &'a [u8])> {
        let (sid_bytes, sub) = match rest.iter().position(|&b| b == b'/') {
            Some(pos) => (&rest[..pos], &rest[pos + 1..]),
            None => (rest, &b""[..]),
        };
        let sid = std::str::from_utf8(sid_bytes).map_err(|_| Errno::ENOENT)?;
        let snap = self.meta.get_snapshot(sid).ok_or(Errno::ENOENT)?;
        let tree_oid = snap.tree_oid.ok_or(Errno::ENOENT)?;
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
            let entry = self.store.lookup_path(&tree_oid, sub)?.ok_or(Errno::ENOENT)?;
            return Ok(self.lower_attr(
                id,
                &Low::main(entry.kind, entry.oid, entry.size),
                0,
                FILE_NANOS,
                true,
            ));
        }
        Err(Errno::ENOENT)
    }

    fn read_virtual_bytes(&self, ws: &Workspace, path: &[u8]) -> Res<Vec<u8>> {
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
            let entry = self.store.lookup_path(&tree_oid, sub)?.ok_or(Errno::ENOENT)?;
            if entry.kind.is_dir() {
                return Err(Errno::EISDIR);
            }
            return Ok((*self.store.blob(&entry.oid)?).clone());
        }
        Err(Errno::ENOENT)
    }

    fn list_virtual_dir(&self, ws: &Workspace, path: &[u8]) -> Res<Vec<(Vec<u8>, FileAttr)>> {
        let mut out = Vec::new();
        if path == crate::workspace::VIRTUAL_DIR {
            for name in [&b"base"[..], &b"modified"[..], &b"status"[..], &b"snapshots"[..]] {
                let child = join(path, name);
                let node = ws.nodes.lock().unwrap().peek(&child).unwrap_or(ws.root_id() | natural(&child));
                if let Ok(attr) = self.virtual_attr(ws, &child, node) {
                    out.push((name.to_vec(), attr));
                }
            }
            return Ok(out);
        }
        if path == b".giv/snapshots" {
            for sid in self.virtual_snapshot_ids(ws) {
                let child = join(path, sid.as_bytes());
                let node = ws.nodes.lock().unwrap().peek(&child).unwrap_or(ws.root_id() | natural(&child));
                out.push((sid.into_bytes(), self.directory(node, FILE_TIME, 0o555)));
            }
            return Ok(out);
        }
        if let Some(rest) = path.strip_prefix(b".giv/snapshots/") {
            let (tree_oid, sub) = self.resolve_virtual_snapshot(rest)?;
            let dir_oid = if sub.is_empty() {
                tree_oid
            } else {
                let entry = self.store.lookup_path(&tree_oid, sub)?.ok_or(Errno::ENOENT)?;
                if !entry.kind.is_dir() {
                    return Err(Errno::ENOTDIR);
                }
                entry.oid
            };
            let tree = self.store.tree(&dir_oid)?;
            for e in &tree.entries {
                let child = join(path, &e.name);
                let node = ws.nodes.lock().unwrap().peek(&child).unwrap_or(ws.root_id() | natural(&child));
                let attr = self.lower_attr(node, &Low::main(e.kind, e.oid, e.size), 0, FILE_NANOS, true);
                out.push((e.name.to_vec(), attr));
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
        Ok(Data::Blob(ctx.blob(low.store_id, &low.oid)?))
    }

    fn file(&self, ws: &Workspace, id: u64, write: bool) -> Res<Data> {
        if write && ws.readonly {
            return Err(Errno::EROFS);
        }
        for _ in 0..4 {
            let (path, orphan) = ws.nodes.lock().unwrap().at(id).ok_or_else(stale)?;
            let opened = match orphan {
                Some(Orphan::Gone) => return Err(stale()),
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
                None => match self.find(ws, &path)?.0 {
                    None => return Err(Errno::ENOENT),
                    Some(Found::GivMarker) if write => return Err(Errno::EACCES),
                    Some(Found::GivMarker) => return Ok(Data::Blob(Arc::new(ws.marker_bytes.clone()))),
                    Some(Found::GivVirtual { .. }) if write => return Err(Errno::EROFS),
                    Some(Found::GivVirtual { .. }) => return Ok(Data::Blob(Arc::new(self.read_virtual_bytes(ws, &path)?))),
                    Some(f) if f.is_dir() => return Err(Errno::EISDIR),
                    Some(Found::Lower(low)) if write => {
                        self.copy_up(ws, &path, &low)?;
                        continue;
                    }
                    Some(Found::Lower(low)) => return self.read_lower_data(&low),
                    Some(Found::Upper { .. }) => {
                        self.files
                            .get(id, write, self.late_times, &self.dirty_mtime, || ws.real(&path))
                    }
                },
            };
            match opened {
                Ok(f) => return Ok(Data::File(f)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(Errno::ENOENT)
    }
}

enum Data {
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
    fn lookup_in(&self, parent: u64, name: &[u8]) -> Res<FileAttr> {
        if name.len() > 255 {
            return Err(Errno::ENAMETOOLONG);
        }
        let shared = &self.0;
        if parent == 1 {
            let ws = shared.named(name)?;
            return Ok(shared.directory(ws.root_id(), FILE_TIME, if ws.readonly { 0o555 } else { 0o755 }));
        }
        let ws = shared.workspace(parent)?;
        let _gate = ws.gate.read().unwrap();
        let dir = shared.path(&ws, parent)?;
        let path = join(&dir, name);
        let (found, gen) = shared.find(&ws, &path)?;
        let Some(found) = found else {
            ws.record_missing_path(&path);
            return Err(Errno::ENOENT);
        };
        if !found.is_dir() && !matches!(found, Found::GivMarker | Found::GivVirtual { .. }) {
            ws.record_read_file(&path);
        }
        let id = ws.nodes.lock().unwrap().enter(&path);
        shared.attr(&ws, &path, id, &found, gen).inspect_err(|_| {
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
            Some(Orphan::Blob(low)) => Ok(shared.lower_attr(id, &low, 0, ws.modified(&path), ws.readonly)),
            Some(Orphan::File(kept)) => {
                if shared.late_times && shared.dirty_mtime.lock().unwrap().remove(&id) {
                    shared.files.sync_if_open(id);
                }
                Ok(shared.upper_attr(id, &fs::symlink_metadata(&**kept)?))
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
            None => match shared.find(&ws, &path)?.0 {
                Some(Found::Lower(low)) if low.kind == EntryKind::Link => {
                    Ok(shared.read_ctx().blob(low.store_id, &low.oid)?.to_vec())
                }
                Some(Found::GivVirtual { .. }) => {
                    if let Some(rest) = path.strip_prefix(b".giv/snapshots/") {
                        let (tree_oid, sub) = shared.resolve_virtual_snapshot(rest)?;
                        let entry = shared.store.lookup_path(&tree_oid, sub)?.ok_or(Errno::ENOENT)?;
                        if entry.kind == EntryKind::Link {
                            return Ok((*shared.store.blob(&entry.oid)?).clone());
                        }
                    }
                    Err(Errno::EINVAL)
                }
                Some(Found::Upper { .. }) => Ok(fs::read_link(ws.real(&path))?.into_os_string().into_vec()),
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
        if ws.readonly {
            return Err(Errno::EROFS);
        }
        let _gate = ws.gate.read().unwrap();
        let (path, orphan) = ws.nodes.lock().unwrap().at(id).ok_or_else(stale)?;
        let real = match orphan {
            Some(Orphan::Gone) => return Err(stale()),
            Some(Orphan::File(kept)) => kept.to_path_buf(),
            Some(Orphan::Blob(low)) => {
                let _one = ws.copy.lock().unwrap();
                let cur = ws.nodes.lock().unwrap().at(id);
                match cur {
                    Some((_, Some(Orphan::File(kept)))) => kept.to_path_buf(),
                    Some((_, Some(Orphan::Blob(_)))) => {
                        let p = ws.orphan_path(id);
                        let ctx = shared.read_ctx();
                        ws.materialize(&ctx, &low, &p, true, ws.modified(&path))?;
                        ws.nodes.lock().unwrap().set_orphan(id, Orphan::File(Arc::new(p.clone())));
                        p
                    }
                    _ => return Err(stale()),
                }
            }
            None => match shared.find(&ws, &path)?.0 {
                None => return Err(Errno::ENOENT),
                Some(Found::GivMarker) | Some(Found::GivVirtual { .. }) => return Err(Errno::EROFS),
                Some(Found::Lower(low)) if low.kind.is_dir() => {
                    ws.ensure_dirs(&path)?;
                    ws.real(&path)
                }
                Some(Found::Lower(low)) => {
                    shared.copy_up(&ws, &path, &low)?;
                    ws.real(&path)
                }
                Some(Found::Upper { .. }) => ws.real(&path),
            },
        };

        if let Some(new_size) = size {
            let f = shared
                .files
                .get(id, true, shared.late_times, &shared.dirty_mtime, || real.clone())?;
            f.set_len(new_size)?;
            if shared.late_times {
                let _ = f.sync_all();
                shared.dirty_mtime.lock().unwrap().remove(&id);
            }
        }
        if let Some(m) = mode {
            fs::set_permissions(&real, fs::Permissions::from_mode(m & 0o7777))?;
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
            let cpath = CString::new(real.as_os_str().as_bytes()).map_err(|_| Errno::EINVAL)?;
            unsafe {
                if libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), specs.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) != 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
        }
        if size.is_some() || mode.is_some() {
            ws.mark_dirty();
        }
        Ok(shared.upper_attr(id, &fs::symlink_metadata(&real)?))
    }

    fn make(
        &self,
        parent: u64,
        name: &[u8],
        dir: bool,
        build: impl FnOnce(&Path) -> io::Result<Option<File>>,
    ) -> Res<FileAttr> {
        let shared = &self.0;
        if parent == 1 {
            return Err(Errno::EPERM);
        }
        let ws = shared.workspace(parent)?;
        if ws.readonly {
            return Err(Errno::EROFS);
        }
        let _gate = ws.gate.read().unwrap();
        let _one = ws.copy.lock().unwrap();
        let path = shared.vacant(&ws, parent, name)?;
        ws.ensure_dirs(split(&path).0)?;
        let opened = build(&ws.real(&path))?;
        ws.view.write().unwrap().add_upper(&path, dir);
        let attr = shared.entered(&ws, &path)?;
        if let Some(f) = opened {
            shared
                .files
                .put(attr.ino.0, f, true, shared.late_times, &shared.dirty_mtime);
        }
        ws.mark_dirty();
        Ok(attr)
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
        if ws.readonly {
            return Err(Errno::EROFS);
        }
        let _gate = ws.gate.read().unwrap();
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
            if !view.list(&ctx, &path, &found)?.is_none_or(|l| l.is_empty()) {
                return Err(Errno::ENOTEMPTY);
            }
        }
        match found {
            Found::GivMarker | Found::GivVirtual { .. } => Err(Errno::EROFS),
            Found::Lower(low) => {
                ws.delete(&mut ws.view.write().unwrap(), &path)?;
                ws.nodes
                    .lock()
                    .unwrap()
                    .orphan(&path, if dir { Orphan::Gone } else { Orphan::Blob(low) });
                ws.mark_dirty();
                Ok(())
            }
            Found::Upper { under, .. } => {
                let real = ws.real(&path);
                let has_remaining_alias = !dir && ws.nodes.lock().unwrap().unlink_alias(&path);
                if has_remaining_alias {
                    fs::remove_file(&real)?;
                    let mut view = ws.view.write().unwrap();
                    view.remove_upper(&path);
                    if under.is_some() {
                        ws.delete(&mut view, &path)?;
                    }
                    return Ok(());
                }
                let kept = match ws.nodes.lock().unwrap().peek(&path) {
                    Some(id) if !dir => Some(Arc::new(ws.orphan_path(id))),
                    _ => None,
                };
                match &kept {
                    Some(kept) => fs::rename(&real, &***kept)?,
                    None if dir => ws.remove_dir(&path)?,
                    None => fs::remove_file(&real)?,
                }
                let mut view = ws.view.write().unwrap();
                view.remove_upper(&path);
                if under.is_some() {
                    ws.delete(&mut view, &path)?;
                }
                ws.nodes
                    .lock()
                    .unwrap()
                    .orphan(&path, kept.map_or(Orphan::Gone, Orphan::File));
                ws.mark_dirty();
                Ok(())
            }
        }
    }

    fn rename_in(&self, parent: u64, name: &[u8], new_parent: u64, new_name: &[u8], flags: RenameFlags) -> Res<()> {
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
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            return Err(Errno::EINVAL);
        }
        let ws = shared.workspace(parent)?;
        if ws.readonly {
            return Err(Errno::EROFS);
        }
        let moves_dir = {
            let _gate = ws.gate.read().unwrap();
            let from = join(&shared.path(&ws, parent)?, name);
            shared.find(&ws, &from)?.0.ok_or(Errno::ENOENT)?.is_dir()
        };
        let (_rg, _wg) = if moves_dir {
            (None, Some(ws.gate.write().unwrap()))
        } else {
            (Some(ws.gate.read().unwrap()), None)
        };
        let from = join(&shared.path(&ws, parent)?, name);
        let to = join(&shared.path(&ws, new_parent)?, new_name);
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
        if target.is_some() && flags.contains(RenameFlags::RENAME_NOREPLACE) {
            return Err(Errno::EEXIST);
        }
        if source.is_dir() != moves_dir {
            return Err(Errno::EAGAIN);
        }
        let covered = |f: &Found| matches!(f, Found::Lower(_) | Found::Upper { under: Some(_), .. });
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
                if !view.list(&ctx, &to, target)?.is_none_or(|l| l.is_empty()) {
                    return Err(Errno::ENOTEMPTY);
                }
            }
            if matches!(source, Found::Upper { dir: true, under: None }) {
                ws.ensure_dirs(split(&to).0)?;
                fs::rename(ws.real(&from), ws.real(&to))?;
                let mut view = ws.view.write().unwrap();
                view.remove_upper(&to);
                view.rename_tree(&from, &to);
                if target.as_ref().is_some_and(covered) {
                    ws.delete(&mut view, &to)?;
                }
                let mut nodes = ws.nodes.lock().unwrap();
                nodes.orphan(&to, Orphan::Gone);
                nodes.rename_tree(&from, &to);
                ws.mark_dirty();
                return Ok(());
            }
            // Lower-backed directory rename: materialize lower subtree into `upper/<to>`, move any
            // existing upper entries from `<from>` into `<to>`, and whiteout `<from>` cleanly (no EXDEV!).
            let mut entries_to_move: Vec<(Vec<u8>, Option<Low>, bool)> = Vec::new();
            {
                let view = ws.view.read().unwrap();
                let ctx = shared.read_ctx();
                fn collect_dir(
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
                        let Some((name, child_found)) = listing.get(i) else {
                            continue;
                        };
                        let child_path = join(cur, name);
                        match child_found {
                            Found::GivMarker | Found::GivVirtual { .. } => {}
                            Found::Lower(low) if low.kind.is_dir() => {
                                out.push((child_path.clone(), Some(low), true));
                                collect_dir(view, ctx, &child_path, &child_found, out)?;
                            }
                            Found::Lower(low) => {
                                out.push((child_path, Some(low), false));
                            }
                            Found::Upper { dir: true, .. } => {
                                out.push((child_path.clone(), None, true));
                                collect_dir(view, ctx, &child_path, &child_found, out)?;
                            }
                            Found::Upper { dir: false, .. } => {
                                out.push((child_path, None, false));
                            }
                        }
                    }
                    Ok(())
                }
                collect_dir(&view, &ctx, &from, &source, &mut entries_to_move)?;
            }
            ws.ensure_dirs(split(&to).0)?;
            let to_real = ws.real(&to);
            if target.is_some() && to_real.exists() {
                let _ = fs::remove_dir(&to_real);
            }
            crate::workspace::make_dir(&to_real, true)?;
            let ctx = shared.read_ctx();
            let mut added_upper: Vec<(Vec<u8>, bool)> = vec![(to.clone(), true)];
            for (src_p, low_opt, is_dir) in &entries_to_move {
                let suffix = &src_p[from.len()..];
                let mut dst_p = Vec::with_capacity(to.len() + suffix.len());
                dst_p.extend_from_slice(&to);
                dst_p.extend_from_slice(suffix);
                let dst_real = ws.real(&dst_p);
                if *is_dir {
                    crate::workspace::make_dir(&dst_real, true)?;
                    added_upper.push((dst_p, true));
                } else {
                    if let Some(p) = dst_real.parent() {
                        crate::workspace::make_dir(p, true)?;
                    }
                    if let Some(low) = low_opt {
                        ws.materialize(&ctx, low, &dst_real, false, ws.modified(src_p))?;
                    } else {
                        let src_real = ws.real(src_p);
                        if src_real.exists() || fs::symlink_metadata(&src_real).is_ok() {
                            fs::rename(&src_real, &dst_real)?;
                        }
                    }
                    added_upper.push((dst_p, false));
                }
            }
            // Remove leftover upper directory tree at `from` if any existed.
            let from_real = ws.real(&from);
            if from_real.exists() {
                let _ = fs::remove_dir_all(&from_real);
            }
            let mut view = ws.view.write().unwrap();
            view.remove_upper(&to);
            // Strip any old upper/white entries under `from`.
            let old_uppers: Vec<Vec<u8>> = view
                .uppers()
                .into_iter()
                .filter(|(p, _)| crate::workspace::within(p, &from))
                .map(|(p, _)| p)
                .collect();
            for p in old_uppers {
                view.remove_upper(&p);
            }
            view.remove_upper(&from);
            for (p, is_dir) in added_upper {
                view.add_upper(&p, is_dir);
            }
            ws.delete(&mut view, &from)?;
            if target.as_ref().is_some_and(covered) {
                ws.delete(&mut view, &to)?;
            }
            let mut nodes = ws.nodes.lock().unwrap();
            nodes.orphan(&to, Orphan::Gone);
            nodes.rename_tree(&from, &to);
            ws.mark_dirty();
            return Ok(());
        }
        if target.as_ref().is_some_and(Found::is_dir) {
            return Err(Errno::EISDIR);
        }
        ws.ensure_dirs(split(&to).0)?;
        let replaced = match (&target, ws.nodes.lock().unwrap().peek(&to)) {
            (Some(Found::Upper { .. }), Some(id)) => {
                let kept = Arc::new(ws.orphan_path(id));
                fs::rename(ws.real(&to), &**kept)?;
                Some(Orphan::File(kept))
            }
            (Some(Found::Lower(low)), _) => Some(Orphan::Blob(*low)),
            _ => None,
        };
        let move_res = match &source {
            Found::Lower(low) => {
                let ctx = shared.read_ctx();
                ws.materialize(&ctx, low, &ws.real(&to), false, ws.modified(&from))
            }
            _ => fs::rename(ws.real(&from), ws.real(&to)),
        };
        if let Err(e) = move_res {
            if let Some(Orphan::File(ref kept)) = replaced {
                let _ = fs::rename(&**kept, ws.real(&to));
            }
            return Err(e.into());
        }
        let mut view = ws.view.write().unwrap();
        view.remove_upper(&from);
        view.add_upper(&to, false);
        if covered(&source) {
            ws.delete(&mut view, &from)?;
        }
        let mut nodes = ws.nodes.lock().unwrap();
        if let Some(r) = replaced {
            nodes.orphan(&to, r);
        }
        nodes.rename(&from, &to);
        ws.mark_dirty();
        Ok(())
    }

    fn link_in(&self, ino: u64, new_parent: u64, new_name: &[u8]) -> Res<(FileAttr, u64)> {
        let shared = &self.0;
        if new_parent == 1 {
            return Err(Errno::EPERM);
        }
        if ino >> HASH_BITS != new_parent >> HASH_BITS {
            return Err(Errno::EXDEV);
        }
        let ws = shared.workspace(ino)?;
        if ws.readonly {
            return Err(Errno::EROFS);
        }
        let _gate = ws.gate.read().unwrap();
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
                ws.materialize(&ctx, &low, &ws.real(&src_path), true, ws.modified(&src_path))?;
                ws.view.write().unwrap().add_upper(&src_path, false);
            }
            Found::Upper { .. } => {}
        }
        ws.ensure_dirs(split(&dst_path).0)?;
        fs::hard_link(ws.real(&src_path), ws.real(&dst_path))?;
        ws.view.write().unwrap().add_upper(&dst_path, false);
        let gen = ws
            .nodes
            .lock()
            .unwrap()
            .link_path(ino, &dst_path)
            .ok_or_else(stale)?;
        let attr = shared.upper_attr(ino, &fs::symlink_metadata(ws.real(&dst_path))?);
        ws.mark_dirty();
        Ok((attr, gen))
    }

    fn list(
        &self,
        id: u64,
        offset: u64,
        plus: bool,
        mut add: impl FnMut(u64, u64, &[u8], &FileAttr) -> bool,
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
                if add(attr.ino.0, index as u64 + 1, name, &attr) {
                    break;
                }
            }
            return Ok(());
        }
        let ws = shared.workspace(id)?;
        let _gate = ws.gate.read().unwrap();
        let path = shared.path(&ws, id)?;
        if crate::workspace::is_virtual_path(&path) {
            let entries = shared.list_virtual_dir(&ws, &path)?;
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
                let (name, node, attr) = match index {
                    0 => (&b"."[..], id, here_attr),
                    1 => (&b".."[..], parent_id, parent_attr),
                    _ => {
                        let (ref n, a) = entries[index - fixed];
                        let child = join(&path, n);
                        let node = if plus {
                            ws.nodes.lock().unwrap().enter(&child)
                        } else {
                            a.ino.0
                        };
                        let mut a = a;
                        a.ino = INodeNo(node);
                        (n.as_slice(), node, a)
                    }
                };
                if add(node, index as u64 + 1, name, &attr) {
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
            let found = view.find(&ctx, &path)?.ok_or(Errno::ENOENT)?;
            let listing = view.list(&ctx, &path, &found)?.ok_or(Errno::ENOTDIR)?;
            (found, listing, view.generation)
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
            let attr = match shared.attr(&ws, &child, node, &found, gen) {
                Ok(a) => a,
                Err(_) => {
                    if named && plus {
                        ws.nodes.lock().unwrap().forget(node, 1);
                    }
                    continue;
                }
            };
            if add(node, index as u64 + 1, name, &attr) {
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
        let mut flags = vec![
            InitFlags::FUSE_DO_READDIRPLUS,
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
        let _ = config.set_max_readahead(1 << 20);
        let _ = config.set_max_write(1 << 20);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.0.count(Count::Lookup);
        match self.lookup_in(parent.0, name.as_bytes()) {
            Ok(attr) => {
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
            Err(e) if e == Errno::ENOENT && parent.0 != 1 => {
                // Never cache negative dentries inside `.giv/` (snapshots appear dynamically).
                let under_virt = self
                    .0
                    .workspace(parent.0)
                    .ok()
                    .and_then(|ws| ws.nodes.lock().unwrap().at(parent.0))
                    .is_some_and(|(p, _)| crate::workspace::is_virtual_path(&p));
                if under_virt || name.as_bytes() == crate::workspace::VIRTUAL_DIR {
                    reply.error(Errno::ENOENT);
                } else {
                    reply.entry(&KEEP, &self.0.directory(0, 0, 0), Generation(0));
                }
            }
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
        let made = self.make(parent.0, name.as_bytes(), false, |real| {
            let path = CString::new(real.as_os_str().as_bytes())?;
            match unsafe { libc::mknod(path.as_ptr(), mode, libc::dev_t::from(device)) } {
                0 => {
                    let _ = fs::set_permissions(real, fs::Permissions::from_mode(mode & 0o7777));
                    Ok(None)
                }
                _ => Err(io::Error::last_os_error()),
            }
        });
        answer!(made, reply, |a| reply.entry(&KEEP, &a, Generation(0)))
    }

    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, mode: u32, _umask: u32, reply: ReplyEntry) {
        self.0.count(Count::Change);
        let made = self.make(parent.0, name.as_bytes(), true, |real| {
            fs::DirBuilder::new().mode(mode & 0o7777).create(real)?;
            let _ = fs::set_permissions(real, fs::Permissions::from_mode(mode & 0o7777));
            Ok(None)
        });
        answer!(made, reply, |a| reply.entry(&KEEP, &a, Generation(0)))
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
        let made = self.make(parent.0, name.as_bytes(), false, |real| {
            std::os::unix::fs::symlink(target, real)?;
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

    fn open(&self, _req: &Request, id: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        if let Ok(ws) = self.0.workspace(id.0) {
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
        match self.0.file(&ws, id.0, false) {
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
        _wflags: WriteFlags,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        self.0.count(Count::Write);
        let ws = enter!(self.0, id.0, reply);
        let _gate = ws.gate.read().unwrap();
        match self.0.file(&ws, id.0, true) {
            Ok(Data::File(file)) => match file.write_all_at(data, offset) {
                Ok(()) => {
                    if self.0.late_times {
                        self.0.dirty_mtime.lock().unwrap().insert(id.0);
                    }
                    ws.mark_dirty();
                    reply.written(data.len() as u32)
                }
                Err(e) => reply.error(e.into()),
            },
            Ok(Data::Blob(_)) => reply.error(Errno::EIO),
            Err(e) => reply.error(e),
        }
    }

    fn flush(&self, _req: &Request, _id: INodeNo, _fh: FileHandle, _owner: LockOwner, reply: ReplyEmpty) {
        if self.0.writeback && !self.0.daemon_readonly {
            reply.ok();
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
        let ws = enter!(self.0, id.0, reply);
        let _gate = ws.gate.read().unwrap();
        match self.0.file(&ws, id.0, false) {
            Ok(Data::File(file)) => {
                let r = if data_only { file.sync_data() } else { file.sync_all() };
                answer!(r.map_err(Errno::from), reply, |()| reply.ok())
            }
            Ok(Data::Blob(_)) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn opendir(&self, _req: &Request, _id: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.error(Errno::ENOSYS);
    }

    fn readdir(&self, _req: &Request, id: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        self.0.count(Count::List);
        let r = self.list(id.0, offset, false, |node, next, name, attr| {
            reply.add(INodeNo(node), next, attr.kind, OsStr::from_bytes(name))
        });
        answer!(r, reply, |()| reply.ok())
    }

    fn readdirplus(&self, _req: &Request, id: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        self.0.count(Count::List);
        let ttl = if id.0 == 1 { BRIEF } else { KEEP };
        let ws_opt = if id.0 == 1 { None } else { self.0.workspace(id.0).ok() };
        let r = self.list(id.0, offset, true, |node, next, name, attr| {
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
            reply.add(INodeNo(node), next, OsStr::from_bytes(name), &ttl, attr, Generation(gen))
        });
        answer!(r, reply, |()| reply.ok())
    }

    fn fsyncdir(&self, _req: &Request, _id: INodeNo, _fh: FileHandle, _data_only: bool, reply: ReplyEmpty) {
        reply.ok();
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
        let made = self.make(parent.0, name.as_bytes(), false, |real| {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(mode & 0o7777)
                .open(real)?;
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
