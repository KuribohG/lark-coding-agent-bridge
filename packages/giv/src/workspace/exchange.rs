//! Recoverable exchange for backing filesystems without RENAME_EXCHANGE.
//! The exclusive workspace gate hides the intermediate namespace in-process;
//! the journal and inode identities complete it before startup scans upper/.
use super::*;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

const RECORD: &str = "exchange.json";
const KEPT: &[u8] = b"exchange-data";

#[derive(Serialize, Deserialize)]
struct Exchange {
    from: Vec<u8>,
    to: Vec<u8>,
    source: u64,
    target: u64,
}

fn identity(dir: &Path, path: &[u8]) -> io::Result<Option<u64>> {
    match longpath::lstat(dir, None, path) {
        Ok(st) => Ok(Some(st.st_ino)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn sync_parents(dir: &Path, path: &[u8]) -> io::Result<()> {
    let mut parent = split(path).0;
    loop {
        let fd = longpath::open_dir_fd(dir)?;
        let (_hold, pfd, leaf) = longpath::resolve_parent(fd.as_raw_fd(), &join(parent, b"."))?;
        let target = PathBuf::from(format!("/proc/self/fd/{pfd}")).join(OsStr::from_bytes(leaf.to_bytes()));
        crate::transaction::sync_dir(&target)?;
        if parent.is_empty() {
            break;
        }
        parent = split(parent).0;
    }
    Ok(())
}

impl Exchange {
    fn paths(&self) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let valid = |path: &[u8]| {
            !path.is_empty()
                && !path.contains(&0)
                && !is_virtual_path(path)
                && path
                    .split(|&b| b == b'/')
                    .all(|part| !part.is_empty() && part != b"." && part != b".." && !part.starts_with(HIDDEN))
        };
        if !valid(&self.from)
            || !valid(&self.to)
            || within(&self.from, &self.to)
            || within(&self.to, &self.from)
            || self.source == self.target
        {
            return Err(io::Error::other("invalid exchange journal"));
        }
        Ok((join(b"upper", &self.from), join(b"upper", &self.to)))
    }

    fn finish(&self, dir: &Path) -> io::Result<()> {
        let (from, to) = self.paths()?;
        loop {
            let state = (identity(dir, &from)?, identity(dir, &to)?, identity(dir, KEPT)?);
            let a = Some(self.source);
            let b = Some(self.target);
            let movement = if state == (a, b, None) {
                Some((from.as_slice(), KEPT))
            } else if state == (None, b, a) {
                Some((to.as_slice(), from.as_slice()))
            } else if state == (b, None, a) {
                Some((KEPT, to.as_slice()))
            } else if state == (b, a, None) {
                None
            } else {
                return Err(io::Error::other(
                    "exchange data differs from journal; preserve workspace for repair",
                ));
            };
            // A preceding process can have stopped after rename but before
            // syncing it. Fence the observed prefix before the next mutation.
            sync_parents(dir, &from)?;
            sync_parents(dir, &to)?;
            crate::transaction::sync_dir(dir)?;
            if let Some((src, dst)) = movement {
                longpath::rename_rel(dir, None, src, dst, libc::RENAME_NOREPLACE)?;
            }
            if movement.is_none() {
                crate::transaction::remove(&dir.join(RECORD))?;
                return Ok(());
            }
        }
    }
}

pub(super) fn recover(dir: &Path) -> io::Result<()> {
    match read_optional_json::<Exchange>(dir, RECORD)? {
        Some(exchange) => exchange.finish(dir),
        None if identity(dir, KEPT)?.is_some() => Err(io::Error::other(
            "exchange data has no journal; preserve workspace for repair",
        )),
        None => Ok(()),
    }
}

impl Workspace {
    pub(super) fn exchange_fallback(&self, from: &[u8], to: &[u8]) -> io::Result<()> {
        if self.dir.join(RECORD).symlink_metadata().is_ok() || identity(&self.dir, KEPT)?.is_some() {
            return Err(io::Error::other("unfinished exchange; restart givd before writing"));
        }
        let source = identity(&self.upper_dir, from)?.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let target = identity(&self.upper_dir, to)?.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        if source == target {
            return Ok(());
        }
        let exchange = Exchange {
            from: from.to_vec(),
            to: to.to_vec(),
            source,
            target,
        };
        exchange.paths()?;
        // Reject a predictable permission failure before leaving a replayable
        // intent. The user must still be able to chmod the parent through FUSE.
        for path in [from, to] {
            let (parent, _hold) = self.upper_path(split(path).0)?;
            let name = std::ffi::CString::new(parent.as_os_str().as_bytes()).map_err(io::Error::other)?;
            let access = libc::R_OK | libc::W_OK | libc::X_OK;
            if unsafe { libc::faccessat(libc::AT_FDCWD, name.as_ptr(), access, libc::AT_EACCESS) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let bytes = serde_json::to_vec(&exchange).map_err(io::Error::other)?;
        self.inventory_result(crate::transaction::write_record(&self.dir.join(RECORD), &bytes))?;
        self.inventory_result(exchange.finish(&self.dir))
    }
}
