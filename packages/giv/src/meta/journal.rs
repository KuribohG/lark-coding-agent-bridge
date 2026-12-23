//! The offset always points just past a complete operation or event batch.
//! Readers sample the published length outside the writer's append/rollback window.

use super::{apply_event, unique_suffix, MetaEvent, OpRecord, Receipt, State};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::path::Path;

#[derive(Default)]
#[cfg_attr(test, derive(Debug))]
pub(super) struct Cursor {
    offset: u64,
    ino: u64,
    // Keep the sampled file alive across refreshes. Otherwise a peer missing
    // two checkpoints may see the same inode and length for a different log.
    pin: Option<File>,
}

#[cfg(test)]
impl PartialEq for Cursor {
    fn eq(&self, other: &Self) -> bool {
        (self.offset, self.ino) == (other.offset, other.ino)
    }
}

impl Cursor {
    fn of(file: &File) -> io::Result<Self> {
        let md = file.metadata()?;
        #[cfg(unix)]
        let ino = crate::sys::file_identity(&md).1;
        #[cfg(not(unix))]
        let ino = crate::sys::file_identity_of(file)?.1;
        Ok(Self {
            offset: md.len(),
            ino,
            pin: None,
        })
    }

    fn replaced_by(&self, current: &Self) -> bool {
        (self.ino != 0 && current.ino != self.ino) || current.offset < self.offset
    }

    fn check(&self, path: &Path, file: &File) -> io::Result<Self> {
        let current = Self::of(file)?;
        if self.replaced_by(&current) || self.offset != current.offset {
            return Err(io::Error::other(format!(
                "unexpected journal change at {} (expected {} bytes, found {}), inspect before retrying",
                path.display(),
                self.offset,
                current.offset
            )));
        }
        Ok(current)
    }

    fn append(&mut self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create(self.ino == 0 && self.offset == 0)
            .read(true)
            .append(true)
            .open(path)?;
        let current = self.check(path, &file)?;
        if self.ino == 0 {
            if let Some(parent) = path.parent() {
                crate::transaction::sync_dir(parent)?;
            }
        }
        append_with_rollback(&mut file, current.offset, |f| {
            f.write_all(bytes)?;
            f.sync_data()
        })?;
        self.offset += bytes.len() as u64;
        self.ino = current.ino;
        Ok(())
    }

    pub(super) fn append_op(&mut self, dir: &Path, op: &OpRecord) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(op).map_err(io::Error::other)?;
        bytes.push(b'\n');
        self.append(&dir.join("ops.jsonl"), &bytes)
    }

    pub(super) fn append_events(
        &mut self,
        dir: &Path,
        events: &[MetaEvent],
        receipt: Option<&Receipt>,
    ) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(events.len() * 256);
        for (i, event) in events.iter().enumerate() {
            let line = EventLine {
                batch: (events.len() > 1).then_some([i, events.len()]),
                receipts: if i + 1 == events.len() {
                    receipt.into_iter().cloned().collect()
                } else {
                    Vec::new()
                },
                event,
            };
            serde_json::to_writer(&mut bytes, &line).map_err(io::Error::other)?;
            bytes.push(b'\n');
        }
        self.append(&dir.join("events.jsonl"), &bytes)
    }

    // The caller must apply the matching in-memory changes and sync the
    // directory before releasing the state lock, even for an empty file.
    pub(super) fn install_checkpoint(&mut self, path: &Path, bytes: &[u8]) -> io::Result<Option<io::Error>> {
        match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.ino == 0 && self.offset == 0 => {}
            result => {
                self.check(path, &result?)?;
            }
        }
        let temp = path.with_added_extension(format!("tmp.{}", unique_suffix()));
        let mut file = OpenOptions::new().create_new(true).write(true).open(&temp)?;
        let install = || -> io::Result<Option<io::Error>> {
            file.write_all(bytes)?;
            file.sync_all()?;
            let next = Self::of(&file)?;
            drop(file);
            let late_error = crate::transaction::replace_publication(&temp, path)?;
            if let Some(error) = late_error {
                // An unreadable temporary name does not prove installation.
                // Compare the visible file with both known generations.
                match File::open(path) {
                    Ok(visible) if next.check(path, &visible).is_ok() => {
                        *self = next;
                        return Ok(Some(error));
                    }
                    Ok(visible) if self.ino != 0 && self.check(path, &visible).is_ok() => return Err(error),
                    Err(e) if e.kind() == io::ErrorKind::NotFound && self.ino == 0 => return Err(error),
                    _ => {
                        return Err(io::Error::other(super::UncertainPublication(format!(
                            "cannot identify visible checkpoint {} after rename failed: {error}",
                            path.display()
                        ))));
                    }
                }
            }
            *self = next;
            Ok(None)
        };
        let result = install();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

fn append_with_rollback(
    file: &mut File,
    offset: u64,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    // Keep the exclusive lock until the append handle closes. A complete
    // record is still provisional until sync succeeds or rollback finishes.
    file.lock()?;
    if let Err(error) = write(file) {
        if let Err(rollback) = file.set_len(offset).and_then(|_| file.sync_data()) {
            return Err(io::Error::other(super::UncertainPublication(format!(
                "metadata write failed: {error}; rollback failed: {rollback}. Publication uncertain, inspect history before retrying"
            ))));
        }
        return Err(error);
    }
    Ok(())
}

// Keep one ordinary tagged MetaEvent per line. Legacy lines have no batch
// coordinates. Older readers ignore the additional field on complete writes.
#[derive(Serialize, Deserialize)]
struct EventLine<T> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch: Option<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    receipts: Vec<Receipt>,
    #[serde(flatten)]
    event: T,
}

// A commit batch may append one revision alongside a snapshot and a ref.
// Check its base before exposing any part of the batch to a refreshing peer.
fn validate_revision(st: &State, batch: &[EventLine<MetaEvent>]) -> io::Result<()> {
    for line in batch {
        let MetaEvent::AppendRevision {
            id,
            previous,
            parent_change_id,
            revision,
        } = &line.event
        else {
            continue;
        };
        if batch
            .iter()
            .filter(|e| {
                matches!(
                    e.event,
                    MetaEvent::UpsertChange { .. } | MetaEvent::AppendRevision { .. }
                )
            })
            .count()
            != 1
        {
            return Err(io::Error::other("multiple change edits in revision batch"));
        }
        let change = st
            .changes
            .get(id)
            .ok_or_else(|| io::Error::other(format!("missing change {id}")))?;
        let tip = change.latest().map(|r| (r.rev, r.commit_oid));
        if change.status != super::ChangeStatus::Open
            || tip.map(|(_, oid)| oid) != *previous
            || super::next_revision(tip)? != revision.rev
        {
            return Err(io::Error::other(format!("invalid revision base for change {id}")));
        }
        st.check_parent(id, parent_change_id.as_ref())?;
    }
    Ok(())
}

pub(super) fn checkpoint_line(event: &MetaEvent, receipts: Vec<Receipt>) -> io::Result<String> {
    serde_json::to_string(&EventLine {
        batch: None,
        receipts,
        event,
    })
    .map_err(io::Error::other)
}

#[derive(Clone, Copy)]
enum Log {
    Events,
    Ops,
}

impl Log {
    fn cursor(self, st: &mut State) -> &mut Cursor {
        match self {
            Self::Events => &mut st.events,
            Self::Ops => &mut st.ops_log,
        }
    }

    fn load(self, dir: &Path, st: &mut State, repair: bool) -> io::Result<usize> {
        let path = dir.join(match self {
            Self::Events => "events.jsonl",
            Self::Ops => "ops.jsonl",
        });
        let previous = self.cursor(st);
        let mut file = match OpenOptions::new().read(true).write(repair).open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && previous.ino == 0 && previous.offset == 0 => return Ok(0),
            result => result?,
        };
        // Length and inode alone cannot detect an append rolled back and
        // rewritten at the same offset. Only take a length from a stable
        // prefix. Later appends cannot alter it, so replay need not block them.
        file.lock_shared()?;
        let current = Cursor::of(&file)?;
        file.unlock()?;
        let replaced = previous.replaced_by(&current);
        // Validate a replacement checkpoint before discarding the live view.
        let mut replacement = State::default();
        if replaced {
            replacement.config = st.config.clone();
        }
        let dest = if replaced { &mut replacement } else { &mut *st };
        let cursor = self.cursor(dest);
        if cursor.pin.is_none() {
            cursor.pin = Some(file.try_clone()?);
        }
        cursor.ino = current.ino;
        let start = cursor.offset;
        file.seek(io::SeekFrom::Start(start))?;
        let mut reader = BufReader::new((&file).take(current.offset - start));
        let mut pending = Vec::new();
        let mut total = 0;
        let mut loaded = 0;
        let mut pos = start;
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 || !buf.ends_with(b"\n") {
                break;
            }
            let invalid = |reason: &str| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid {} record at byte {pos}: {reason}", path.display()),
                )
            };
            let line = buf.trim_ascii();
            if !line.is_empty() {
                match self {
                    Self::Events => {
                        let event: EventLine<MetaEvent> =
                            serde_json::from_slice(line).map_err(|e| invalid(&e.to_string()))?;
                        let [i, count] = event.batch.unwrap_or([0, 1]);
                        if i != pending.len() || i >= count || (i != 0 && count != total) {
                            return Err(invalid("inconsistent event batch"));
                        }
                        total = count;
                        pending.push(event);
                        if pending.len() == total {
                            validate_revision(dest, &pending).map_err(|e| invalid(&e.to_string()))?;
                            loaded += total;
                            for event in pending.drain(..) {
                                for receipt in event.receipts {
                                    dest.record_receipt(receipt);
                                }
                                apply_event(dest, event.event);
                            }
                        }
                    }
                    Self::Ops => dest.push_op(serde_json::from_slice(line).map_err(|e| invalid(&e.to_string()))?),
                }
            }
            pos += n as u64;
            if pending.is_empty() {
                self.cursor(dest).offset = pos;
            }
        }
        if reader.get_ref().limit() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("short read of {}", path.display()),
            ));
        }
        let end = self.cursor(dest).offset;
        if repair && end < current.offset {
            log::warn!(
                "truncating incomplete tail in {} from {} to {end} bytes",
                path.display(),
                current.offset
            );
            file.set_len(end)?;
        }
        if repair {
            // A prior writer may have failed both sync and rollback. Make the
            // recovered prefix durable before it can determine the next GC.
            file.sync_all()?;
        }
        if replaced {
            // Keep the independent log intact when just one file is compacted.
            if matches!(self, Self::Events) {
                std::mem::swap(&mut st.ops, &mut replacement.ops);
                std::mem::swap(&mut st.ops_log, &mut replacement.ops_log);
                std::mem::swap(&mut st.last_op_id, &mut replacement.last_op_id);
                *st = replacement;
            } else {
                st.ops = replacement.ops;
                st.last_op_id = replacement.last_op_id;
                st.ops_log = replacement.ops_log;
            }
        }
        Ok(loaded)
    }
}

pub(super) fn load(dir: &Path, st: &mut State, repair: bool) -> io::Result<usize> {
    let loaded = Log::Events.load(dir, st, repair)?;
    Log::Ops.load(dir, st, repair)?;
    Ok(loaded)
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn failed_append_restores_original_bytes_before_retry() {
    let path = std::env::temp_dir().join(format!("giv-append-{}", unique_suffix()));
    let mut file = OpenOptions::new().create_new(true).append(true).open(&path).unwrap();
    file.write_all(b"old\n").unwrap();
    let mut full = OpenOptions::new().write(true).open("/dev/full").unwrap();
    // Return the kernel's ENOSPC after a prefix reached the journal. Also
    // model a delayed I/O error after a complete line was written.
    for code in [libc::ENOSPC, libc::EIO] {
        let error = append_with_rollback(&mut file, 4, |file| {
            if code == libc::ENOSPC {
                file.write_all(b"par")?;
                full.write_all(b"tial\n")
            } else {
                file.write_all(b"complete\n")?;
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(code));
        assert_eq!(fs::read(&path).unwrap(), b"old\n");
    }
    append_with_rollback(&mut file, 4, |f| f.write_all(b"retry\n")).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"old\nretry\n");
    fs::remove_file(path).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn peer_never_tails_an_append_rolled_back_before_equal_or_longer_retry() {
    use super::MetaStore;
    use crate::oid::Oid;
    use std::sync::mpsc;
    use std::time::Duration;

    for (name, accepted) in [
        ("events.jsonl", "refs/heads/b"),
        ("events.jsonl", "refs/heads/longer"),
        ("ops.jsonl", "refs/heads/b"),
        ("ops.jsonl", "refs/heads/longer"),
    ] {
        let repo = std::env::temp_dir().join(format!("giv-peer-rollback-{}", unique_suffix()));
        let dir = repo.join("meta");
        let rejected = "refs/heads/a";
        let write = |meta: &MetaStore, name: &str| {
            meta.create_ref(name, Oid([1; 20]), "me", serde_json::Value::Null)
                .unwrap();
        };
        // Generate a complete, parseable line for the failed transaction.
        write(&MetaStore::init(&repo, Default::default()).unwrap(), rejected);
        let path = dir.join(name);
        let bytes = fs::read(&path).unwrap();
        for log in ["events.jsonl", "ops.jsonl"] {
            fs::write(dir.join(log), b"").unwrap();
        }
        let primary = MetaStore::open(&repo).unwrap();
        let peer = MetaStore::open_readonly(&repo).unwrap();
        std::thread::scope(|scope| {
            let (start, started) = mpsc::channel();
            let (send, received) = mpsc::channel();
            let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
            let mut early = None;
            let error = append_with_rollback(&mut writer, 0, |file| {
                file.write_all(&bytes)?;
                let reader = &peer;
                scope.spawn(move || {
                    start.send(()).unwrap();
                    send.send(reader.refresh()).unwrap();
                });
                started.recv().unwrap();
                // Let the peer try to consume the complete but unsynced line.
                early = received.recv_timeout(Duration::from_millis(100)).ok();
                assert!(matches!(
                    File::open(&path)?.try_lock_shared(),
                    Err(std::fs::TryLockError::WouldBlock)
                ));
                Err(io::Error::from_raw_os_error(libc::EIO))
            })
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EIO));
            drop(writer);
            early.unwrap_or_else(|| received.recv().unwrap()).unwrap();
        });
        write(&primary, accepted);
        assert_eq!(
            fs::metadata(&path).unwrap().len() as usize,
            bytes.len() + accepted.len() - rejected.len()
        );
        for _ in 0..3 {
            peer.refresh().unwrap();
            assert_eq!(peer.list_refs(), primary.list_refs());
            assert_eq!(peer.op_log(2).len(), 1);
            assert_eq!(peer.op_log(2)[0].ref_name.as_deref(), Some(accepted));
        }
        fs::remove_dir_all(repo).unwrap();
    }
}
