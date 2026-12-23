//! Persist the existence of upper files independently of the directory scan.
//! Namespace intents allow only the names explicitly being removed or moved to
//! disappear across a crash. Missing unrelated files are never inferred clean.
use super::*;

const NAME: &str = "upper-inventory.jsonl";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Move {
    from: Vec<u8>,
    to: Vec<u8>,
    exchange: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    whites: Option<MoveWhites>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MoveWhites {
    hide: [bool; 2],
    // Exchanges leave both names present, so names alone cannot select the layout.
    exchange_source: Option<u64>,
}

impl Move {
    fn recover_whites(&self, dir: &Path, view: &mut View) -> io::Result<()> {
        let Some(whites) = &self.whites else {
            return Ok(());
        };
        if !exchange::valid_path(&self.from) || !exchange::valid_path(&self.to) {
            return Err(io::Error::other("invalid upper rename path"));
        }
        let moved = if self.exchange {
            let upper = dir.join("upper");
            let fd = longpath::open_dir_fd(&upper)?;
            let inode = |path: &[u8]| -> io::Result<u64> {
                if !view.has_upper(path) {
                    return Err(io::Error::other("missing upper exchange endpoint"));
                }
                Ok(longpath::lstat(&upper, Some(fd.as_raw_fd()), path)?.st_ino)
            };
            let endpoints = (inode(&self.from)?, inode(&self.to)?);
            if Some(endpoints.0) == whites.exchange_source {
                false
            } else if Some(endpoints.1) == whites.exchange_source {
                true
            } else {
                return Err(io::Error::other("missing upper exchange source"));
            }
        } else {
            !view.has_upper(&self.from)
        };
        if moved {
            if !view.has_upper(&self.to) {
                return Err(io::Error::other("missing upper rename destination"));
            }
            // A previous process may have failed before either parent was synced.
            for path in [&self.from, &self.to] {
                exchange::sync_parents(dir, &join(b"upper", path))?;
            }
        }
        // Only previously visible lower entries are selected. Before the move
        // none of these names was white, even if the append reached disk.
        for (path, hide) in [&self.from, &self.to].into_iter().zip(whites.hide) {
            if hide {
                if moved {
                    view.add_white(path);
                } else {
                    view.remove_white(path);
                }
            }
        }
        let mut bytes = Vec::new();
        for path in view.whites() {
            encode_whiteout(&mut bytes, &path);
        }
        crate::transaction::write_record(&dir.join("white.log"), &bytes)
    }

    fn destination(&self, path: &[u8]) -> Option<Vec<u8>> {
        let (from, to) = if within(path, &self.from) {
            (&self.from, &self.to)
        } else if self.exchange && within(path, &self.to) {
            (&self.to, &self.from)
        } else {
            return None;
        };
        let mut next = to.clone();
        next.extend_from_slice(&path[from.len()..]);
        Some(next)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Record {
    Checkpoint { files: BTreeSet<Vec<u8>> },
    Track { path: Vec<u8> },
    Forget { path: Vec<u8> },
    Moving { movement: Move },
    Moved { success: bool },
}

#[derive(Default)]
pub(super) struct Inventory {
    files: BTreeSet<Vec<u8>>,
    moving: Option<Move>,
    records: usize,
}

impl Inventory {
    fn apply(&mut self, record: Record) -> io::Result<()> {
        match record {
            Record::Checkpoint { files } => {
                self.files = files;
                self.moving = None;
                self.records = 0;
            }
            Record::Track { path } => {
                self.files.insert(path);
            }
            Record::Forget { path } => self.files.retain(|p| !within(p, &path)),
            Record::Moving { movement } => {
                if self.moving.is_some() {
                    return Err(io::Error::other("overlapping upper inventory moves"));
                }
                self.moving = Some(movement);
            }
            Record::Moved { success } => {
                let movement = self
                    .moving
                    .take()
                    .ok_or_else(|| io::Error::other("missing upper inventory move"))?;
                if success {
                    self.files = self
                        .files
                        .iter()
                        .filter_map(|path| {
                            movement
                                .destination(path)
                                .or_else(|| (!within(path, &movement.to)).then(|| path.clone()))
                        })
                        .collect();
                }
            }
        }
        self.records += 1;
        Ok(())
    }

    fn checkpoint(&mut self, dir: &Path, files: BTreeSet<Vec<u8>>) -> io::Result<()> {
        let record = Record::Checkpoint { files };
        let mut bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
        bytes.push(b'\n');
        crate::transaction::write_record(&dir.join(NAME), &bytes)?;
        self.apply(record)
    }

    fn append(&mut self, dir: &Path, record: Record) -> io::Result<()> {
        // A partial suffix is repaired only on the next startup, under the
        // state lock. The caller fences this workspace on any append error.
        let mut bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
        bytes.push(b'\n');
        let mut file = OpenOptions::new().append(true).open(dir.join(NAME))?;
        file.write_all(&bytes)?;
        file.sync_data()?;
        self.apply(record)?;
        if self.moving.is_none() && self.records > self.files.len().saturating_mul(2) + 1024 {
            self.checkpoint(dir, self.files.clone())?;
        }
        Ok(())
    }

    pub(super) fn open(dir: &Path, view: &mut View, required: bool) -> io::Result<Self> {
        let mut inventory = Self::default();
        match fs::read(dir.join(NAME)) {
            Ok(bytes) => {
                for line in bytes.split_inclusive(|&b| b == b'\n') {
                    if !line.ends_with(b"\n") {
                        break;
                    }
                    let record = serde_json::from_slice(line).map_err(|e| {
                        io::Error::new(io::ErrorKind::InvalidData, format!("invalid upper inventory: {e}"))
                    })?;
                    inventory.apply(record)?;
                }
                if inventory.records == 0 {
                    return Err(io::Error::other("missing complete upper inventory checkpoint"));
                }
                inventory.validate(view)?;
                if let Some(movement) = &inventory.moving {
                    movement.recover_whites(dir, view)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && !required => {}
            Err(e) => return Err(io::Error::new(e.kind(), format!("cannot read upper inventory: {e}"))),
        }
        inventory.checkpoint(dir, Self::of_view(view))?;
        Ok(inventory)
    }

    fn of_view(view: &View) -> BTreeSet<Vec<u8>> {
        view.uppers()
            .into_iter()
            .filter_map(|(path, dir)| (!dir).then_some(path))
            .collect()
    }

    fn validate(&self, view: &View) -> io::Result<()> {
        let exists = |path: &[u8]| view.has_upper(path) && !view.has_dir(path);
        // One syscall selects a single layout for the entire tree. In particular,
        // one surviving exchange endpoint cannot stand in for both files.
        let mut before = true;
        let mut after = self.moving.as_ref().filter(|m| m.exchange || !view.has_upper(&m.from));
        for path in &self.files {
            let present = exists(path);
            before &= present;
            after = after.filter(|m| match m.destination(path) {
                Some(to) => exists(&to),
                None => present || (!m.exchange && within(path, &m.to)),
            });
            if !before && after.is_none() {
                return Err(io::Error::other(format!(
                    "lost persistent upper file near {:?}; restore workspace data before restarting",
                    String::from_utf8_lossy(path)
                )));
            }
        }
        Ok(())
    }
}

impl Workspace {
    pub(super) fn inventory_result<T>(&self, result: io::Result<T>) -> io::Result<T> {
        result.map_err(|e| {
            self.recovery_required.store(true, Ordering::Release);
            io::Error::new(
                e.kind(),
                format!("upper inventory update failed: {e}; restart givd before writing"),
            )
        })
    }

    pub(crate) fn sync_upper_parents(&self, path: &[u8]) -> io::Result<()> {
        let mut parent = split(path).0;
        loop {
            let (real, _hold) = self.upper_path(parent)?;
            crate::transaction::sync_dir(&real)?;
            if parent.is_empty() {
                break;
            }
            parent = split(parent).0;
        }
        Ok(())
    }

    pub(crate) fn track_upper(&self, path: &[u8]) -> io::Result<()> {
        if !self.persist || self.readonly || split(path).1.starts_with(HIDDEN) {
            return Ok(());
        }
        let mut inventory = self.inventory.lock().unwrap();
        if inventory.files.contains(path) {
            return Ok(());
        }
        self.inventory_result(self.sync_upper_parents(path))?;
        self.inventory_result(inventory.append(&self.dir, Record::Track { path: path.to_vec() }))
    }

    pub(crate) fn inventory_from_view(&self, view: &View) -> io::Result<()> {
        if !self.persist || self.readonly {
            return Ok(());
        }
        let files = Inventory::of_view(view);
        // The clone is still private and its view is locked. Sync each
        // ancestor once, children first, before recording the complete set.
        let mut parents = BTreeSet::new();
        for path in &files {
            let mut parent = split(path).0;
            loop {
                if !parents.insert(parent.to_vec()) || parent.is_empty() {
                    break;
                }
                parent = split(parent).0;
            }
        }
        for parent in parents.iter().rev() {
            let (real, _hold) = self.upper_path(parent)?;
            self.inventory_result(crate::transaction::sync_dir(&real))?;
        }
        self.inventory_result(self.inventory.lock().unwrap().checkpoint(&self.dir, files))
    }

    // Persist deletion permission before unlink. On a definite syscall failure
    // restore the requirements; a crash before unlink merely keeps the old file.
    pub(crate) fn remove_upper_recorded<T>(
        &self,
        path: &[u8],
        remove: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        if !self.persist || self.readonly {
            return remove();
        }
        let mut inventory = self.inventory.lock().unwrap();
        let old: Vec<_> = inventory.files.iter().filter(|p| within(p, path)).cloned().collect();
        if !old.is_empty() {
            self.inventory_result(inventory.append(&self.dir, Record::Forget { path: path.to_vec() }))?;
        }
        let result = remove();
        if result.is_err() {
            for path in old {
                self.inventory_result(inventory.append(&self.dir, Record::Track { path }))?;
            }
        }
        result
    }

    pub(crate) fn rename_upper_recorded<'a>(
        &self,
        from: &'a [u8],
        to: &'a [u8],
        flags: u32,
        hide: [bool; 2],
        on_moved: impl FnOnce(Whiteouts<'a>),
    ) -> io::Result<()> {
        let rename = || {
            let result = longpath::rename_rel(&self.upper_dir, self.upper_fd().raw(), from, to, flags);
            if flags == libc::RENAME_EXCHANGE
                && result
                    .as_ref()
                    .err()
                    .is_some_and(|e| matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)))
            {
                // Even a failed journal sync can have become visible. Keep the
                // inventory intent and fence instead of recording a failed move.
                return self.exchange_fallback(from, to);
            }
            result
        };
        let mut whites = self.open_whiteouts([hide[0].then_some(from), hide[1].then_some(to)])?;
        if !self.persist || self.readonly {
            whites.append()?;
            rename()?;
            on_moved(whites);
            return Ok(());
        }
        let exchange = flags == libc::RENAME_EXCHANGE;
        let mut inventory = self.inventory.lock().unwrap();
        let inode = |path| longpath::lstat(&self.upper_dir, self.upper_fd().raw(), path).map(|st| st.st_ino);
        let source = inode(from)?;
        let movement = Move {
            from: from.to_vec(),
            to: to.to_vec(),
            exchange,
            whites: if hide.contains(&true) {
                Some(MoveWhites {
                    hide,
                    exchange_source: exchange.then_some(source),
                })
            } else {
                None
            },
        };
        // The intent covers both the log append and the backing syscall.
        self.inventory_result(inventory.append(&self.dir, Record::Moving { movement }))?;
        let result = match whites.append() {
            Ok(()) => {
                let result = rename();
                // An I/O error may arrive after the backing filesystem moved the
                // name. Only roll back if the original inode is still in place.
                // Otherwise retain the intent for restart, including partial
                // fallback exchanges where neither name holds the source yet.
                if result.is_err() && !inode(from).is_ok_and(|ino| ino == source) {
                    self.recovery_required.store(true, Ordering::Release);
                    if inode(to).is_ok_and(|ino| ino == source) {
                        drop(inventory);
                        on_moved(whites);
                    }
                    return result;
                }
                result
            }
            Err(error) => Err(error),
        };
        let recorded = (|| {
            if self.recovery_required.load(Ordering::Acquire) {
                return Ok(());
            }
            if result.is_ok() {
                self.inventory_result(self.sync_upper_parents(from))?;
                self.inventory_result(self.sync_upper_parents(to))?;
            }
            if let Some((file, len)) = &whites.rollback {
                if result.is_err() {
                    self.inventory_result(file.set_len(*len))?;
                }
                self.inventory_result(file.sync_data())?;
                self.inventory_result(crate::transaction::sync_dir(&self.dir))?;
                whites.rollback = None;
            }
            self.inventory_result(inventory.append(
                &self.dir,
                Record::Moved {
                    success: result.is_ok(),
                },
            ))
        })();
        drop(inventory);
        // A sync failure fences writes but cannot undo the syscall. Existing
        // descriptors and the in-memory view must follow the actual move.
        if result.is_ok() {
            on_moved(whites);
        }
        recorded.and(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_move_requires_a_complete_layout_before_checkpointing() {
        let dir = std::env::temp_dir().join(format!("giv-inventory-{}", crate::meta::unique_suffix()));
        fs::create_dir(&dir).unwrap();
        let mut unexpected = Vec::new();
        for exchange in [false, true] {
            let journal = format!(
                "{{\"op\":\"checkpoint\",\"files\":[[97],[98]]}}\n\
                 {{\"op\":\"moving\",\"movement\":{{\"from\":[97],\"to\":[98],\"exchange\":{exchange}}}}}\n"
            );
            for mask in 0..4 {
                fs::write(dir.join(NAME), &journal).unwrap();
                let mut view = View::new(Oid::ZERO, Oid::ZERO, 1);
                if mask & 1 != 0 {
                    view.add_upper(b"a", false);
                }
                if mask & 2 != 0 {
                    view.add_upper(b"b", false);
                }
                let allowed = mask == 3 || (!exchange && mask == 2);
                let result = Inventory::open(&dir, &mut view, true);
                if result.is_ok() != allowed {
                    unexpected.push((exchange, mask));
                } else if !allowed {
                    assert_eq!(fs::read(dir.join(NAME)).unwrap(), journal.as_bytes());
                }
            }
        }
        fs::remove_dir_all(dir).unwrap();
        assert!(
            unexpected.is_empty(),
            "invalid decisions (exchange, mask): {unexpected:?}"
        );
    }

    #[test]
    fn rename_recovery_checks_each_required_file_outside_the_move() {
        let mut inventory = Inventory::default();
        for path in [b"a/one".to_vec(), b"a/two".to_vec(), b"local/keep".to_vec()] {
            inventory.apply(Record::Track { path }).unwrap();
        }
        inventory
            .apply(Record::Moving {
                movement: Move {
                    from: b"a".to_vec(),
                    to: b"b".to_vec(),
                    exchange: false,
                    whites: None,
                },
            })
            .unwrap();
        let mut mixed = View::new(Oid::ZERO, Oid::ZERO, 1);
        for path in ["a/one", "b/two", "local/keep"] {
            mixed.add_upper(path.as_bytes(), false);
        }
        assert!(inventory.validate(&mixed).is_err());
        for prefix in ["a", "b"] {
            let mut view = View::new(Oid::ZERO, Oid::ZERO, 1);
            for path in [format!("{prefix}/one"), format!("{prefix}/two"), "local/keep".into()] {
                view.add_upper(path.as_bytes(), false);
            }
            assert!(inventory.validate(&view).is_ok());
            view.remove_upper(format!("{prefix}/two").as_bytes());
            assert!(inventory.validate(&view).is_err());
            view.add_upper(format!("{prefix}/two").as_bytes(), false);
            view.remove_upper(b"local/keep");
            assert!(inventory.validate(&view).is_err());
        }
    }
}
