//! Long-path-safe POSIX filesystem helpers rooted at a workspace's `upper/` directory.
//!
//! Normal paths whose combined host length `< LONG_PATH_THRESHOLD` stay on the direct path fast
//! path (zero extra syscalls). Paths approaching Linux `PATH_MAX` (4096 bytes) transparently walk
//! parent components from `upper_fd` using `openat(O_PATH | O_DIRECTORY)` chunks and execute `*at`
//! syscalls on the final component, eliminating premature `ENAMETOOLONG` caused by the host
//! `<state>/workspaces/<ws>/upper/` prefix.

use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const LONG_PATH_THRESHOLD: usize = 3900;
const CHUNK_LIMIT: usize = 3500;

/// After rmdir some filesystems report a constant link count or fail fstat. Linux
/// returns ENOENT when iterating the dead directory, while a renamed or
/// empty directory still returns entries or EOF. readdir hides this errno.
#[cfg(target_os = "linux")]
pub(crate) fn directory_removed(dir: &File) -> io::Result<bool> {
    let mut buf = [0_u8; 4096];
    // The pinned directory is opened for reading and otherwise only used
    // as an *at anchor. No caller relies on its directory stream position.
    let rc = unsafe { libc::syscall(libc::SYS_getdents64, dir.as_raw_fd(), buf.as_mut_ptr(), buf.len()) };
    if rc >= 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ENOENT) {
        Ok(true)
    } else {
        Err(error)
    }
}

pub fn open_dir_fd(path: &Path) -> io::Result<OwnedFd> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[inline]
pub fn needs_dirfd(base: &Path, rel: &[u8]) -> bool {
    base.as_os_str().len() + 1 + rel.len() >= LONG_PATH_THRESHOLD
}

/// Walks `parent` relative to `base_fd` in component-aligned chunks `<= CHUNK_LIMIT` bytes,
/// returning an open directory FD for `parent` (or `None` when `parent` is empty, meaning use `base_fd`).
fn walk_parent_fd(base_fd: RawFd, parent: &[u8]) -> io::Result<Option<OwnedFd>> {
    if parent.is_empty() {
        return Ok(None);
    }
    let mut cur_owned: Option<OwnedFd> = None;
    let mut rest = parent;
    while !rest.is_empty() {
        let step = if rest.len() <= CHUNK_LIMIT {
            rest
        } else {
            let cut = rest[..CHUNK_LIMIT]
                .iter()
                .rposition(|&b| b == b'/')
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENAMETOOLONG))?;
            &rest[..cut]
        };
        let c = CString::new(step).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let dirfd = cur_owned.as_ref().map_or(base_fd, AsRawFd::as_raw_fd);
        let next = unsafe {
            libc::openat(
                dirfd,
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            return Err(io::Error::last_os_error());
        }
        cur_owned = Some(unsafe { OwnedFd::from_raw_fd(next) });
        if step.len() == rest.len() {
            break;
        }
        rest = &rest[step.len() + 1..];
    }
    Ok(cur_owned)
}

/// Resolves `rel` (relative to `base_fd`) into `(optional_parent_fd, raw_dirfd, leaf_cstr)`.
/// The returned `Option<OwnedFd>` must stay alive for the duration of using `raw_dirfd`.
pub fn resolve_parent(base_fd: RawFd, rel: &[u8]) -> io::Result<(Option<OwnedFd>, RawFd, CString)> {
    let (parent, leaf) = match rel.iter().rposition(|&b| b == b'/') {
        Some(at) => (&rel[..at], &rel[at + 1..]),
        None => (&[][..], rel),
    };
    let leaf_c = CString::new(leaf).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let owned = walk_parent_fd(base_fd, parent)?;
    let raw = owned.as_ref().map_or(base_fd, AsRawFd::as_raw_fd);
    Ok((owned, raw, leaf_c))
}

fn cstr_abs(base: &Path, rel: &[u8]) -> io::Result<CString> {
    let full = if rel.is_empty() {
        base.to_path_buf()
    } else {
        base.join(OsStr::from_bytes(rel))
    };
    CString::new(full.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

pub fn lstat(base: &Path, base_fd: Option<RawFd>, rel: &[u8]) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if rel.is_empty() {
        if let Some(fd) = base_fd {
            if unsafe { libc::fstat(fd, &mut st) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(st);
        }
    }
    if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            if unsafe { libc::fstatat(dfd, leaf.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0
            {
                return Err(io::Error::last_os_error());
            }
            return Ok(st);
        }
    }
    let c = cstr_abs(base, rel)?;
    if unsafe { libc::fstatat(libc::AT_FDCWD, c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

pub fn open_file(
    base: &Path,
    base_fd: Option<RawFd>,
    rel: &[u8],
    flags: libc::c_int,
    mode: u32,
) -> io::Result<File> {
    let flags = flags | libc::O_CLOEXEC;
    let fd = if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            unsafe { libc::openat(dfd, leaf.as_ptr(), flags, mode as libc::c_uint) }
        } else {
            let c = cstr_abs(base, rel)?;
            unsafe { libc::open(c.as_ptr(), flags, mode as libc::c_uint) }
        }
    } else {
        let c = cstr_abs(base, rel)?;
        unsafe { libc::open(c.as_ptr(), flags, mode as libc::c_uint) }
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub fn mkdir(base: &Path, base_fd: Option<RawFd>, rel: &[u8], mode: u32) -> io::Result<()> {
    let rc = if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            let r = unsafe { libc::mkdirat(dfd, leaf.as_ptr(), mode & 0o7777) };
            if r == 0 {
                unsafe {
                    libc::fchmodat(dfd, leaf.as_ptr(), mode & 0o7777, 0);
                }
            }
            r
        } else {
            let c = cstr_abs(base, rel)?;
            unsafe { libc::mkdir(c.as_ptr(), mode & 0o7777) }
        }
    } else {
        let c = cstr_abs(base, rel)?;
        let r = unsafe { libc::mkdir(c.as_ptr(), mode & 0o7777) };
        if r == 0 {
            unsafe {
                libc::chmod(c.as_ptr(), mode & 0o7777);
            }
        }
        r
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn mknod(
    base: &Path,
    base_fd: Option<RawFd>,
    rel: &[u8],
    mode: u32,
    dev: u32,
) -> io::Result<()> {
    if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            if unsafe { libc::mknodat(dfd, leaf.as_ptr(), mode, libc::dev_t::from(dev)) } != 0 {
                return Err(io::Error::last_os_error());
            }
            unsafe {
                libc::fchmodat(dfd, leaf.as_ptr(), mode & 0o7777, 0);
            }
            return Ok(());
        }
    }
    let c = cstr_abs(base, rel)?;
    if unsafe { libc::mknod(c.as_ptr(), mode, libc::dev_t::from(dev)) } != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        libc::chmod(c.as_ptr(), mode & 0o7777);
    }
    Ok(())
}

pub fn symlink(
    base: &Path,
    base_fd: Option<RawFd>,
    target: &[u8],
    rel: &[u8],
) -> io::Result<()> {
    let tc = CString::new(target).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            if unsafe { libc::symlinkat(tc.as_ptr(), dfd, leaf.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
    }
    let c = cstr_abs(base, rel)?;
    if unsafe { libc::symlink(tc.as_ptr(), c.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn readlink(base: &Path, base_fd: Option<RawFd>, rel: &[u8]) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 4096];
    loop {
        let n = if needs_dirfd(base, rel) {
            if let Some(bfd) = base_fd {
                let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
                unsafe {
                    libc::readlinkat(
                        dfd,
                        leaf.as_ptr(),
                        buf.as_mut_ptr() as *mut libc::c_char,
                        buf.len(),
                    )
                }
            } else {
                let c = cstr_abs(base, rel)?;
                unsafe {
                    libc::readlink(
                        c.as_ptr(),
                        buf.as_mut_ptr() as *mut libc::c_char,
                        buf.len(),
                    )
                }
            }
        } else {
            let c = cstr_abs(base, rel)?;
            unsafe {
                libc::readlink(
                    c.as_ptr(),
                    buf.as_mut_ptr() as *mut libc::c_char,
                    buf.len(),
                )
            }
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(buf);
        }
        buf.resize(buf.len() * 2, 0);
    }
}

pub fn unlink(base: &Path, base_fd: Option<RawFd>, rel: &[u8]) -> io::Result<()> {
    if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            if unsafe { libc::unlinkat(dfd, leaf.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
    }
    let c = cstr_abs(base, rel)?;
    if unsafe { libc::unlink(c.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn rmdir(base: &Path, base_fd: Option<RawFd>, rel: &[u8]) -> io::Result<()> {
    if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            if unsafe { libc::unlinkat(dfd, leaf.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
    }
    let c = cstr_abs(base, rel)?;
    if unsafe { libc::rmdir(c.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn rename_rel(
    base: &Path,
    base_fd: Option<RawFd>,
    from_rel: &[u8],
    to_rel: &[u8],
    flags: u32,
) -> io::Result<()> {
    if flags == 0 && !needs_dirfd(base, from_rel) && !needs_dirfd(base, to_rel) {
        let a = base.join(OsStr::from_bytes(from_rel));
        let b = base.join(OsStr::from_bytes(to_rel));
        return fs::rename(a, b);
    }
    if let Some(bfd) = base_fd {
        let (_h1, d1, l1) = resolve_parent(bfd, from_rel)?;
        let (_h2, d2, l2) = resolve_parent(bfd, to_rel)?;
        let rc = if flags == 0 {
            unsafe { libc::renameat(d1, l1.as_ptr(), d2, l2.as_ptr()) }
        } else {
            unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    d1,
                    l1.as_ptr(),
                    d2,
                    l2.as_ptr(),
                    flags as libc::c_uint,
                ) as libc::c_int
            }
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok(());
    }
    let c1 = cstr_abs(base, from_rel)?;
    let c2 = cstr_abs(base, to_rel)?;
    let rc = if flags == 0 {
        unsafe { libc::rename(c1.as_ptr(), c2.as_ptr()) }
    } else {
        unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                c1.as_ptr(),
                libc::AT_FDCWD,
                c2.as_ptr(),
                flags as libc::c_uint,
            ) as libc::c_int
        }
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn hard_link(
    base: &Path,
    base_fd: Option<RawFd>,
    src_rel: &[u8],
    dst_rel: &[u8],
) -> io::Result<()> {
    if !needs_dirfd(base, src_rel) && !needs_dirfd(base, dst_rel) {
        return fs::hard_link(
            base.join(OsStr::from_bytes(src_rel)),
            base.join(OsStr::from_bytes(dst_rel)),
        );
    }
    if let Some(bfd) = base_fd {
        let (_h1, d1, l1) = resolve_parent(bfd, src_rel)?;
        let (_h2, d2, l2) = resolve_parent(bfd, dst_rel)?;
        if unsafe { libc::linkat(d1, l1.as_ptr(), d2, l2.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok(());
    }
    fs::hard_link(
        base.join(OsStr::from_bytes(src_rel)),
        base.join(OsStr::from_bytes(dst_rel)),
    )
}

pub fn chmod(base: &Path, base_fd: Option<RawFd>, rel: &[u8], mode: u32) -> io::Result<()> {
    if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            if unsafe { libc::fchmodat(dfd, leaf.as_ptr(), mode & 0o7777, 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
    }
    let c = cstr_abs(base, rel)?;
    if unsafe { libc::chmod(c.as_ptr(), mode & 0o7777) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn utimens(
    base: &Path,
    base_fd: Option<RawFd>,
    rel: &[u8],
    specs: &[libc::timespec; 2],
) -> io::Result<()> {
    if needs_dirfd(base, rel) {
        if let Some(bfd) = base_fd {
            let (_hold, dfd, leaf) = resolve_parent(bfd, rel)?;
            if unsafe {
                libc::utimensat(dfd, leaf.as_ptr(), specs.as_ptr(), libc::AT_SYMLINK_NOFOLLOW)
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
    }
    let c = cstr_abs(base, rel)?;
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            specs.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;

    #[cfg(target_os = "linux")]
    #[test]
    fn live_empty_directory_and_renamed_directory_are_not_deleted() {
        let root = std::env::temp_dir().join(format!("giv-dir-fd-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dir = root.join("upper");
        let moved = root.join("upper (deleted)");
        fs::create_dir(&dir).unwrap();
        let file = File::from(open_dir_fd(&dir).unwrap());
        assert!(!directory_removed(&file).unwrap());
        fs::rename(&dir, &moved).unwrap();
        assert!(!directory_removed(&file).unwrap());
        fs::remove_dir(&moved).unwrap();
        assert!(directory_removed(&file).unwrap());
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn longpath_operations_succeed_past_path_max() {
        let base = std::env::temp_dir().join(format!(
            "giv-longpath-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let base_fd = open_dir_fd(&base).unwrap();
        let bfd = Some(base_fd.as_raw_fd());

        // Build a nested relative path exceeding PATH_MAX (4096 bytes) on the host.
        let seg = "d".repeat(120);
        let mut rel = Vec::new();
        let mut dirs = Vec::new();
        for i in 0..38 {
            if !rel.is_empty() {
                rel.push(b'/');
            }
            rel.extend_from_slice(format!("{seg}_{i:02}").as_bytes());
            mkdir(&base, bfd, &rel, 0o755).unwrap();
            dirs.push(rel.clone());
        }
        assert!(base.as_os_str().len() + 1 + rel.len() > 4200);

        let mut file_a = rel.clone();
        file_a.extend_from_slice(b"/alpha.txt");
        let mut f = open_file(&base, bfd, &file_a, libc::O_CREAT | libc::O_RDWR | libc::O_TRUNC, 0o644).unwrap();
        f.write_all(b"deep-ok\n").unwrap();
        drop(f);

        let st = lstat(&base, bfd, &file_a).unwrap();
        assert_eq!(st.st_size, 8);
        chmod(&base, bfd, &file_a, 0o755).unwrap();
        assert_eq!(lstat(&base, bfd, &file_a).unwrap().st_mode & 0o777, 0o755);

        let mut link_b = rel.clone();
        link_b.extend_from_slice(b"/beta.txt");
        hard_link(&base, bfd, &file_a, &link_b).unwrap();
        assert_eq!(lstat(&base, bfd, &link_b).unwrap().st_nlink, 2);

        let mut sym_c = rel.clone();
        sym_c.extend_from_slice(b"/sym");
        symlink(&base, bfd, b"alpha.txt", &sym_c).unwrap();
        assert_eq!(readlink(&base, bfd, &sym_c).unwrap(), b"alpha.txt");

        let mut file_d = rel.clone();
        file_d.extend_from_slice(b"/delta.txt");
        rename_rel(&base, bfd, &link_b, &file_d, 0).unwrap();
        assert!(lstat(&base, bfd, &link_b).is_err());
        assert_eq!(lstat(&base, bfd, &file_d).unwrap().st_nlink, 2);

        unlink(&base, bfd, &sym_c).unwrap();
        unlink(&base, bfd, &file_d).unwrap();
        unlink(&base, bfd, &file_a).unwrap();
        for d in dirs.into_iter().rev() {
            rmdir(&base, bfd, &d).unwrap();
        }
        drop(base_fd);
        fs::remove_dir(&base).unwrap();
    }
}
