//! 100% GitLab-compatible bidirectional Git bridge.
//!
//! - Import: reads commits/trees/blobs from any compliant Git repository (or bare mirror fetched from GitLab)
//!   via `gix`, verifies giv admission policy on the active tree, and ingests objects into giv's pack slab
//!   (or links read-only base packs for instant zero-copy startup).
//! - Export: collects only new reachable commits/trees/blobs since the target Git ref, emits a canonical
//!   Git packfile v2 (`PACK\0\0\0\2...` + zlib + trailing SHA-1 checksum), installs it into the target bare
//!   or working Git repo via `git index-pack --stdin` (0 loose objects!), updates the ref fast-forward, and
//!   optionally pushes to a remote (auto-handling non-FF by importing + in-memory rebasing).

use crate::admission;
use crate::merge;
use crate::meta::MetaStore;
use crate::oid::{ObjKind, Oid};
use crate::store::{CommitObj, EntryKind, ObjectStore};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use sha1::{Digest, Sha1};
use std::collections::{HashSet, VecDeque};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static PACK_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, serde::Serialize)]
pub struct ImportReport {
    pub ref_name: String,
    pub commit_oid: Oid,
    pub tree_oid: Oid,
    pub imported_objects: usize,
    pub fast_linked: bool,
    pub main_rev: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ExportReport {
    pub ref_name: String,
    pub from_oid: Option<Oid>,
    pub to_oid: Oid,
    pub exported_commits: usize,
    pub exported_objects: usize,
    pub pack_bytes: usize,
    pub rebased_on_remote: bool,
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

fn open_git_repo(git_path: &Path) -> io::Result<gix::Repository> {
    let opts = gix::open::Options::default()
        .config_overrides(["core.deltaBaseCacheLimit=0"])
        .object_store_slots(gix::odb::store::init::Slots::AsNeededByDiskState {
            multiplier: 1.5,
            minimum: 256,
        });
    gix::open_opts(git_path, opts).map_err(other)
}

fn unique_pack_name(tip: &Oid) -> String {
    let seq = PACK_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    format!("giv-export-{}-{}-{seq}-{nanos:x}.pack", tip.short(12), std::process::id())
}

/// Resolves a ref or commit hex in a Git repo via `gix`.
pub fn resolve_git_ref(git_path: &Path, ref_spec: &str) -> io::Result<(gix::Repository, Oid)> {
    let repo = open_git_repo(git_path)?;
    if let Ok(oid) = Oid::from_hex(ref_spec) {
        return Ok((repo, oid));
    }
    if ref_spec == "HEAD" {
        let oid = {
            let id = repo
                .head_id()
                .map_err(|e| io::Error::new(io::ErrorKind::NotFound, format!("cannot resolve HEAD in {}: {e}", git_path.display())))?;
            let obj = repo.find_object(id.detach()).map_err(other)?;
            let commit = obj.peel_to_commit().map_err(other)?;
            Oid::from(commit.id)
        };
        return Ok((repo, oid));
    }
    let oid = {
        let mut reference = repo
            .find_reference(ref_spec)
            .map_err(|e| io::Error::new(io::ErrorKind::NotFound, format!("cannot resolve {ref_spec} in {}: {e}", git_path.display())))?;
        let id = reference.peel_to_id().map_err(other)?;
        let obj = repo.find_object(id.detach()).map_err(other)?;
        let commit = obj.peel_to_commit().map_err(other)?;
        Oid::from(commit.id)
    };
    Ok((repo, oid))
}

/// Checks whether a Git repo's target tree passes giv admission rules.
pub fn check_git_admission(git_path: &Path, ref_spec: &str) -> io::Result<(Oid, Vec<admission::Violation>)> {
    let (repo, commit_oid) = resolve_git_ref(git_path, ref_spec)?;
    let commit = repo.find_commit(gix::ObjectId::from(commit_oid)).map_err(other)?;
    let root_tree = Oid::from(commit.tree_id().map_err(other)?.detach());
    let mut violations = Vec::new();
    check_gix_tree(&repo, gix::ObjectId::from(root_tree), b"", &mut violations)?;
    Ok((commit_oid, violations))
}

fn check_gix_tree(
    repo: &gix::Repository,
    tree_id: gix::ObjectId,
    prefix: &[u8],
    out: &mut Vec<admission::Violation>,
) -> io::Result<()> {
    let obj = repo.find_object(tree_id).map_err(other)?;
    let tree = obj.try_into_tree().map_err(other)?;
    let decoded = tree.decode().map_err(other)?;
    for e in &decoded.entries {
        let mut path = Vec::with_capacity(prefix.len() + 1 + e.filename.len());
        if !prefix.is_empty() {
            path.extend_from_slice(prefix);
            path.push(b'/');
        }
        path.extend_from_slice(e.filename.as_ref());
        let rel = String::from_utf8_lossy(&path).into_owned();
        match ObjectStore::gix_kind(e.mode.kind()) {
            EntryKind::Module => out.push(admission::Violation {
                path: rel,
                reason: "submodule entry (160000) is not supported in giv".into(),
            }),
            EntryKind::Link => out.push(admission::Violation {
                path: rel,
                reason: "tracked symlink (120000) is not supported in giv".into(),
            }),
            EntryKind::Dir => check_gix_tree(repo, e.oid.to_owned(), &path, out)?,
            EntryKind::File | EntryKind::Exec => {
                if &*e.filename == b".gitattributes" {
                    let blob = repo.find_object(e.oid.to_owned()).map_err(other)?;
                    out.extend(admission::check_attributes_bytes(&rel, &blob.data));
                }
            }
        }
    }
    Ok(())
}

/// Imports commits & reachable objects from `git_path` (`src_ref`) into `store` + `meta` (`dst_ref`).
/// If `copy_objects == false` and the store already has `base_git` pointing at `git_path`,
/// only verifies admission and advances the ref in milliseconds (zero-copy onboarding!).
pub fn import_from_git(
    store: &ObjectStore,
    meta: &MetaStore,
    git_path: &Path,
    src_ref: &str,
    dst_ref: &str,
    copy_objects: bool,
    skip_admission: bool,
) -> io::Result<ImportReport> {
    let (repo, commit_oid) = resolve_git_ref(git_path, src_ref)?;
    let commit = repo.find_commit(gix::ObjectId::from(commit_oid)).map_err(other)?;
    let root_tree = Oid::from(commit.tree_id().map_err(other)?.detach());

    if !skip_admission {
        let mut violations = Vec::new();
        check_gix_tree(&repo, gix::ObjectId::from(root_tree), b"", &mut violations)?;
        if !violations.is_empty() {
            let preview: Vec<String> = violations
                .iter()
                .take(5)
                .map(|v| format!("{}: {}", v.path, v.reason))
                .collect();
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "admission check failed ({} violation(s)): {}",
                    violations.len(),
                    preview.join("; ")
                ),
            ));
        }
    }

    let mut imported_objects = 0usize;
    if copy_objects || !store.has_object(&commit_oid) {
        // Stream reachable missing commits, trees, and blobs into giv's pack-only slab.
        let mut seen_commits = HashSet::new();
        let mut seen_objs = HashSet::new();
        let mut cqueue = VecDeque::new();
        cqueue.push_back(commit_oid);
        seen_commits.insert(commit_oid);

        while let Some(cid) = cqueue.pop_front() {
            if store.has_in_slab(&cid) || (!copy_objects && store.has_object(&cid)) {
                continue;
            }
            let obj = repo.find_object(gix::ObjectId::from(cid)).map_err(other)?;
            let raw = obj.data.clone();
            let parsed = CommitObj::parse(&raw)?;
            store.put_object_with_oid(ObjKind::Commit, cid, &raw)?;
            imported_objects += 1;

            // Ingest commit's tree & blobs if missing.
            ingest_gix_tree(&repo, store, parsed.tree, &mut seen_objs, &mut imported_objects, copy_objects)?;
            for p in parsed.parents {
                if seen_commits.insert(p) {
                    cqueue.push_back(p);
                }
            }
        }
        store.sync_slab()?;
    }

    let (_, main_rev) = meta.set_ref_cas(
        dst_ref,
        None,
        commit_oid,
        "git-bridge",
        "import",
        serde_json::json!({
            "source": git_path.to_string_lossy(),
            "src_ref": src_ref,
            "imported_objects": imported_objects,
        }),
    )?;

    Ok(ImportReport {
        ref_name: dst_ref.to_string(),
        commit_oid,
        tree_oid: root_tree,
        imported_objects,
        fast_linked: !copy_objects,
        main_rev,
    })
}

fn ingest_gix_tree(
    repo: &gix::Repository,
    store: &ObjectStore,
    tree_oid: Oid,
    seen: &mut HashSet<Oid>,
    count: &mut usize,
    copy_objects: bool,
) -> io::Result<()> {
    if !seen.insert(tree_oid) {
        return Ok(());
    }
    if store.has_in_slab(&tree_oid) || (!copy_objects && store.has_object(&tree_oid)) {
        return Ok(());
    }
    let obj = repo.find_object(gix::ObjectId::from(tree_oid)).map_err(other)?;
    let raw = obj.data.clone();
    store.put_object_with_oid(ObjKind::Tree, tree_oid, &raw)?;
    *count += 1;

    let tree = obj.try_into_tree().map_err(other)?;
    let decoded = tree.decode().map_err(other)?;
    for e in &decoded.entries {
        let child_oid = Oid::from(e.oid.to_owned());
        match ObjectStore::gix_kind(e.mode.kind()) {
            EntryKind::Dir => {
                ingest_gix_tree(repo, store, child_oid, seen, count, copy_objects)?;
            }
            EntryKind::Module => {}
            EntryKind::File | EntryKind::Exec | EntryKind::Link => {
                if !seen.insert(child_oid) {
                    continue;
                }
                if store.has_in_slab(&child_oid) || (!copy_objects && store.has_object(&child_oid)) {
                    continue;
                }
                let bobj = repo.find_object(e.oid.to_owned()).map_err(other)?;
                store.put_object_with_oid(ObjKind::Blob, child_oid, &bobj.data)?;
                *count += 1;
            }
        }
    }
    Ok(())
}

/// Encodes a set of Git objects `(kind, raw_payload)` into a canonical Git Packfile v2 byte stream.
pub fn build_git_packfile_v2(objects: &[(ObjKind, Vec<u8>)]) -> io::Result<Vec<u8>> {
    let mut pack = Vec::with_capacity(12 + objects.len() * 128 + 20);
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(objects.len() as u32).to_be_bytes());

    for (kind, raw) in objects {
        // Git pack entry header: MSB continuation, bits 6..4 = type, bits 3..0 = low 4 bits of size.
        let mut size = raw.len() as u64;
        let obj_type = kind.git_pack_type() & 0x07;
        let mut first = (obj_type << 4) | ((size & 0x0f) as u8);
        size >>= 4;
        if size > 0 {
            first |= 0x80;
        }
        pack.push(first);
        while size > 0 {
            let mut byte = (size & 0x7f) as u8;
            size >>= 7;
            if size > 0 {
                byte |= 0x80;
            }
            pack.push(byte);
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw)?;
        pack.extend_from_slice(&enc.finish()?);
    }

    let mut hasher = Sha1::new();
    hasher.update(&pack);
    let checksum = hasher.finalize();
    pack.extend_from_slice(&checksum);
    Ok(pack)
}

/// Exports `src_ref` from `giv` into a target Git repository (`target_git`, e.g. bare GitLab mirror)
/// using a single canonical Git packfile v2 (`git index-pack --stdin`, zero loose objects!).
///
/// If the target Git ref moved ahead (e.g. a human merged an MR on GitLab), automatically imports the
/// target tip, rebases unexported giv commits in-memory (preserving stable ChangeIds!), and exports
/// fast-forward without force-pushing.
pub fn export_to_git(
    store: &ObjectStore,
    meta: &MetaStore,
    target_git: &Path,
    src_ref: &str,
    dst_git_ref: &str,
    real_git: &Path,
) -> io::Result<ExportReport> {
    let mut giv_tip = meta
        .get_ref(src_ref)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("giv ref {src_ref} not found")))?;

    // Inspect target Git repo's current ref (if any).
    let target_tip = match resolve_git_ref(target_git, dst_git_ref) {
        Ok((_, oid)) => Some(oid),
        Err(_) => None,
    };

    if target_tip == Some(giv_tip) {
        return Ok(ExportReport {
            ref_name: dst_git_ref.to_string(),
            from_oid: target_tip,
            to_oid: giv_tip,
            exported_commits: 0,
            exported_objects: 0,
            pack_bytes: 0,
            rebased_on_remote: false,
        });
    }

    let mut rebased_on_remote = false;
    // Check fast-forward against target_tip; if target moved (human pushed to GitLab), import & replay!
    if let Some(remote_oid) = target_tip {
        if !store.has_object(&remote_oid) || !merge::is_ancestor(store, &remote_oid, &giv_tip)? {
            // Import remote commits into giv first (copying objects so we can merge in-memory).
            import_from_git(store, meta, target_git, dst_git_ref, "refs/giv/remote-import", true, false)?;
            let base = merge::merge_base(store, &remote_oid, &giv_tip)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unrelated histories between {src_ref} ({giv_tip}) and {dst_git_ref} ({remote_oid})"),
                )
            })?;
            // Collect linear commits from base..giv_tip in oldest-first order and replay onto remote_oid.
            let mut to_replay = merge::rev_walk(store, &giv_tip, Some(&base), 10_000)?;
            to_replay.reverse();
            let mut cur_parent = remote_oid;
            for old_cid in to_replay {
                let c = store.read_commit(&old_cid)?;
                let parent_tree = match c.parents.first() {
                    Some(p) => Some(store.commit_tree(p)?),
                    None => None,
                };
                let cur_tree = store.commit_tree(&cur_parent)?;
                let merged = merge::merge_trees(store, parent_tree, Some(cur_tree), Some(c.tree))?;
                if !merged.conflicts.is_empty() {
                    let paths: Vec<String> = merged.conflicts.iter().map(|x| x.path.clone()).collect();
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "export conflict rebasing {} onto remote {}: {}",
                            old_cid.short(12),
                            remote_oid.short(12),
                            paths.join(", ")
                        ),
                    ));
                }
                let new_commit = CommitObj {
                    tree: merged.tree_oid,
                    parents: vec![cur_parent],
                    author: c.author,
                    committer: c.committer,
                    message: c.message,
                    extra_headers: c.extra_headers,
                };
                cur_parent = store.write_commit(&new_commit)?;
            }
            store.sync_slab()?;
            meta.set_ref_cas(
                src_ref,
                Some(giv_tip),
                cur_parent,
                "git-bridge",
                "export_rebase",
                serde_json::json!({ "remote_tip": remote_oid, "old_tip": giv_tip }),
            )?;
            giv_tip = cur_parent;
            rebased_on_remote = true;
        }
    }

    // Determine which objects are missing in `target_git`.
    let target_repo = open_git_repo(target_git)?;
    let commits = merge::rev_walk(store, &giv_tip, target_tip.as_ref(), 100_000)?;
    let mut objects: Vec<(ObjKind, Vec<u8>)> = Vec::new();
    let mut visited: HashSet<Oid> = HashSet::new();

    for cid in &commits {
        if !visited.insert(*cid) {
            continue;
        }
        if target_repo.try_find_header(gix::ObjectId::from(*cid)).ok().flatten().is_some() {
            continue;
        }
        let (kind, raw) = store.read_raw(cid)?;
        let parsed = CommitObj::parse(&raw)?;
        objects.push((kind, raw));
        collect_missing_tree(store, &target_repo, parsed.tree, &mut visited, &mut objects)?;
    }

    let exported_objects = objects.len();
    let mut pack_bytes = 0usize;
    if !objects.is_empty() {
        let pack = build_git_packfile_v2(&objects)?;
        pack_bytes = pack.len();
        let pack_dir = target_repo.common_dir().join("objects").join("pack");
        std::fs::create_dir_all(&pack_dir)?;
        let out_pack = pack_dir.join(unique_pack_name(&giv_tip));
        let mut child = Command::new(real_git)
            .arg("--git-dir")
            .arg(target_repo.git_dir())
            .arg("index-pack")
            .arg("--stdin")
            .arg(&out_pack)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.as_mut().unwrap().write_all(&pack)?;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let _ = std::fs::remove_file(&out_pack);
            return Err(io::Error::other(format!(
                "git index-pack failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
    }

    // Atomically update target ref (CAS against expected old tip!).
    let mut cmd = Command::new(real_git);
    cmd.arg("--git-dir")
        .arg(target_repo.git_dir())
        .arg("update-ref")
        .arg(dst_git_ref)
        .arg(giv_tip.to_hex());
    if let Some(old) = target_tip {
        cmd.arg(old.to_hex());
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git update-ref failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    meta.set_last_exported(giv_tip)?;
    meta.record_op(
        "export",
        "git-bridge",
        Some(dst_git_ref.to_string()),
        target_tip,
        Some(giv_tip),
        serde_json::json!({
            "target": target_git.to_string_lossy(),
            "exported_commits": commits.len(),
            "exported_objects": exported_objects,
            "pack_bytes": pack_bytes,
            "rebased_on_remote": rebased_on_remote,
        }),
    )?;

    Ok(ExportReport {
        ref_name: dst_git_ref.to_string(),
        from_oid: target_tip,
        to_oid: giv_tip,
        exported_commits: commits.len(),
        exported_objects,
        pack_bytes,
        rebased_on_remote,
    })
}

/// Exports an arbitrary commit OID (and any ancestors/trees/blobs missing from `target_git`)
/// via a single canonical Git packfile (`git index-pack`, 0 loose objects), and optionally updates `dst_git_ref`.
/// When `dst_git_ref` is `None`, only installs the packfile into `<target_git>/objects/pack/` (zero loose objects,
/// leaving ref CAS/reflog updates to the caller).
pub fn export_commit_to_git(
    store: &ObjectStore,
    target_git: &Path,
    commit_oid: Oid,
    dst_git_ref: Option<&str>,
    real_git: &Path,
) -> io::Result<ExportReport> {
    let target_repo = open_git_repo(target_git)?;
    let from_oid = dst_git_ref.and_then(|r| resolve_git_ref(target_git, r).ok().map(|(_, oid)| oid));

    // BFS ancestors stopping whenever `target_repo` already holds the commit.
    let mut queue = VecDeque::new();
    let mut visited_commits = HashSet::new();
    let mut visited_objs = HashSet::new();
    let mut objects: Vec<(ObjKind, Vec<u8>)> = Vec::new();
    let mut exported_commits = 0usize;

    queue.push_back(commit_oid);
    visited_commits.insert(commit_oid);

    while let Some(cid) = queue.pop_front() {
        if target_repo
            .try_find_header(gix::ObjectId::from(cid))
            .ok()
            .flatten()
            .is_some()
        {
            continue;
        }
        if !visited_objs.insert(cid) {
            continue;
        }
        let (kind, raw) = store.read_raw(&cid)?;
        let parsed = CommitObj::parse(&raw)?;
        objects.push((kind, raw));
        exported_commits += 1;
        collect_missing_tree(store, &target_repo, parsed.tree, &mut visited_objs, &mut objects)?;
        for p in parsed.parents {
            if visited_commits.insert(p) {
                queue.push_back(p);
            }
        }
    }

    let exported_objects = objects.len();
    let mut pack_bytes = 0usize;
    if !objects.is_empty() {
        let pack = build_git_packfile_v2(&objects)?;
        pack_bytes = pack.len();
        let pack_dir = target_repo.common_dir().join("objects").join("pack");
        std::fs::create_dir_all(&pack_dir)?;
        let out_pack = pack_dir.join(unique_pack_name(&commit_oid));
        let mut child = Command::new(real_git)
            .arg("--git-dir")
            .arg(target_repo.git_dir())
            .arg("index-pack")
            .arg("--stdin")
            .arg(&out_pack)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.as_mut().unwrap().write_all(&pack)?;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let _ = std::fs::remove_file(&out_pack);
            return Err(io::Error::other(format!(
                "git index-pack failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
    }

    if let Some(dst_ref) = dst_git_ref {
        let out = Command::new(real_git)
            .arg("--git-dir")
            .arg(target_repo.git_dir())
            .arg("update-ref")
            .arg(dst_ref)
            .arg(commit_oid.to_hex())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "git update-ref failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
    }

    Ok(ExportReport {
        ref_name: dst_git_ref.unwrap_or("").to_string(),
        from_oid,
        to_oid: commit_oid,
        exported_commits,
        exported_objects,
        pack_bytes,
        rebased_on_remote: false,
    })
}

fn collect_missing_tree(
    store: &ObjectStore,
    target_repo: &gix::Repository,
    tree_oid: Oid,
    visited: &mut HashSet<Oid>,
    out: &mut Vec<(ObjKind, Vec<u8>)>,
) -> io::Result<()> {
    if !visited.insert(tree_oid) {
        return Ok(());
    }
    if target_repo.try_find_header(gix::ObjectId::from(tree_oid)).ok().flatten().is_some() {
        return Ok(());
    }
    let (kind, raw) = store.read_raw(&tree_oid)?;
    out.push((kind, raw));
    let tree = store.tree(&tree_oid)?;
    for e in &tree.entries {
        if e.kind == EntryKind::Dir {
            collect_missing_tree(store, target_repo, e.oid, visited, out)?;
        } else if e.kind != EntryKind::Module {
            if !visited.insert(e.oid) {
                continue;
            }
            if target_repo.try_find_header(gix::ObjectId::from(e.oid)).ok().flatten().is_some() {
                continue;
            }
            let (bk, braw) = store.read_raw(&e.oid)?;
            out.push((bk, braw));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct RemoteSyncReport {
    pub remote_url: String,
    pub src_ref: String,
    pub remote_ref: String,
    pub fetched: bool,
    pub pushed: bool,
    pub export: ExportReport,
}

/// Full bidirectional sync with a remote Git / GitLab URL (`ssh://...` or `file://...`)
/// via a private bare mirror stored inside `<repo_dir>/git-mirror.git` (never exposed to workers).
pub fn sync_remote(
    store: &ObjectStore,
    meta: &MetaStore,
    repo_dir: &Path,
    remote_url: &str,
    src_ref: &str,
    remote_ref: &str,
    real_git: &Path,
) -> io::Result<RemoteSyncReport> {
    let mirror = repo_dir.join("git-mirror.git");
    if !mirror.exists() {
        let out = Command::new(real_git)
            .args(["init", "-q", "--bare"])
            .arg(&mirror)
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "git init mirror failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        // If giv fast-links an existing local git repo, share its immutable packs via alternates.
        if let Some(base_dir) = meta.config().base_git_dir {
            let base_p = Path::new(&base_dir);
            let objs = if base_p.join("objects").is_dir() {
                base_p.join("objects")
            } else {
                base_p.join(".git").join("objects")
            };
            if objs.is_dir() {
                let alt_dir = mirror.join("objects").join("info");
                std::fs::create_dir_all(&alt_dir)?;
                std::fs::write(alt_dir.join("alternates"), format!("{}\n", objs.display()))?;
            }
        }
    }

    // Fetch remote ref into private mirror (non-fatal if remote branch doesn't exist yet).
    let fetch_spec = format!("+{remote_ref}:{remote_ref}");
    let fetch_out = Command::new(real_git)
        .arg("--git-dir")
        .arg(&mirror)
        .args(["fetch", "--no-tags", "-q", remote_url, &fetch_spec])
        .output()?;
    let fetched = fetch_out.status.success();

    // Export giv -> mirror (auto-imports remote human commits & rebases in-memory if non-FF!).
    let export = export_to_git(store, meta, &mirror, src_ref, remote_ref, real_git)?;

    // Push mirror -> remote strictly fast-forward (never --force!).
    let push_spec = format!("{remote_ref}:{remote_ref}");
    let push_out = Command::new(real_git)
        .arg("--git-dir")
        .arg(&mirror)
        .args(["push", "-q", remote_url, &push_spec])
        .output()?;
    if !push_out.status.success() {
        return Err(io::Error::other(format!(
            "git push to {remote_url} failed: {}",
            String::from_utf8_lossy(&push_out.stderr)
        )));
    }

    Ok(RemoteSyncReport {
        remote_url: remote_url.to_string(),
        src_ref: src_ref.to_string(),
        remote_ref: remote_ref.to_string(),
        fetched,
        pushed: true,
        export,
    })
}

/// Streams a canonical POSIX ustar tar archive of `root_tree` (optionally filtered by `path_filters`
/// and prefixed by `prefix`) directly from `ObjectStore` to `out` (powers `git archive` with 0 temp files).
pub fn write_posix_tar(
    store: &ObjectStore,
    root_tree: &Oid,
    prefix: &str,
    path_filters: &[String],
    out: &mut dyn Write,
) -> io::Result<usize> {
    let mut files = Vec::new();
    store.list_files(root_tree, b"", &mut files)?;
    let mut count = 0usize;
    for (rel_bytes, entry) in files {
        let rel = String::from_utf8_lossy(&rel_bytes);
        if !path_filters.is_empty()
            && !path_filters.iter().any(|pf| {
                let c = pf.trim_matches('/');
                c.is_empty() || c == "." || rel == c || rel.starts_with(&format!("{c}/"))
            })
        {
            continue;
        }
        let full_name = if prefix.is_empty() {
            rel.into_owned()
        } else {
            format!("{prefix}{rel}")
        };
        let data = store.blob(&entry.oid)?;
        let mode = if entry.kind == EntryKind::Exec { 0o755 } else { 0o644 };
        write_tar_entry(out, &full_name, mode, &data)?;
        count += 1;
    }
    // Two 512-byte zero blocks mark end-of-archive.
    out.write_all(&[0u8; 1024])?;
    Ok(count)
}

fn write_tar_entry(out: &mut dyn Write, name: &str, mode: u32, data: &[u8]) -> io::Result<()> {
    let name_bytes = name.as_bytes();
    // Use PAX extended header ('x') if path doesn't fit standard ustar name(100)+prefix(155).
    let (hdr_name, hdr_prefix) = split_ustar_name(name_bytes);
    if hdr_name.is_none() {
        let pax_rec = format!("{} path={}\n", 0, name);
        let len = pax_rec.len() - 1;
        let total_len = len + len.to_string().len();
        let final_len = if total_len.to_string().len() > len.to_string().len() {
            total_len + 1
        } else {
            total_len
        };
        let pax_payload = format!("{final_len} path={name}\n");
        let fallback = &name_bytes[..name_bytes.len().min(99)];
        write_raw_tar_header(out, fallback, b"", 0o644, pax_payload.len() as u64, b'x')?;
        write_tar_padded(out, pax_payload.as_bytes())?;
        write_raw_tar_header(out, fallback, b"", mode, data.len() as u64, b'0')?;
    } else {
        write_raw_tar_header(
            out,
            hdr_name.unwrap(),
            hdr_prefix.unwrap_or(b""),
            mode,
            data.len() as u64,
            b'0',
        )?;
    }
    write_tar_padded(out, data)?;
    Ok(())
}

fn split_ustar_name(name: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    if name.len() <= 100 {
        return (Some(name), None);
    }
    if name.len() > 256 {
        return (None, None);
    }
    for (i, &b) in name.iter().enumerate() {
        if b == b'/' && i <= 155 && name.len() - i - 1 <= 100 {
            return (Some(&name[i + 1..]), Some(&name[..i]));
        }
    }
    (None, None)
}

fn write_raw_tar_header(
    out: &mut dyn Write,
    name: &[u8],
    prefix: &[u8],
    mode: u32,
    size: u64,
    typeflag: u8,
) -> io::Result<()> {
    let mut hdr = [0u8; 512];
    hdr[..name.len()].copy_from_slice(name);
    write_octal(&mut hdr[100..108], u64::from(mode));
    write_octal(&mut hdr[108..116], 0);
    write_octal(&mut hdr[116..124], 0);
    write_octal(&mut hdr[124..136], size);
    write_octal(&mut hdr[136..148], crate::workspace::FILE_TIME);
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    hdr[345..345 + prefix.len()].copy_from_slice(prefix);

    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(chk.as_bytes());
    out.write_all(&hdr)
}

fn write_octal(slot: &mut [u8], val: u64) {
    let width = slot.len() - 1;
    let s = format!("{val:0width$o}");
    let bytes = s.as_bytes();
    let start = bytes.len().saturating_sub(width);
    slot[..width].copy_from_slice(&bytes[start..]);
    slot[width] = 0;
}

fn write_tar_padded(out: &mut dyn Write, data: &[u8]) -> io::Result<()> {
    out.write_all(data)?;
    let rem = data.len() % 512;
    if rem != 0 {
        let pad = [0u8; 512];
        out.write_all(&pad[..512 - rem])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{EntryKind, Tree, TreePatch};

    #[test]
    fn posix_tar_handles_regular_exec_and_long_paths() {
        let tmp = std::env::temp_dir().join(format!("giv-tar-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = ObjectStore::open(&tmp, None).unwrap();
        let b1 = store.write_blob(b"#!/bin/sh\necho ok\n").unwrap();
        let b2 = store.write_blob(b"deep file content\n").unwrap();
        let empty = store.write_tree(Tree::from_entries(vec![])).unwrap();
        let long_path = format!(
            "{}/deep_payload.txt",
            (0..15).map(|i| format!("subdir_{i:02}")).collect::<Vec<_>>().join("/")
        );
        assert!(long_path.len() > 120);
        let root = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set {
                        path: b"bin/run.sh".to_vec(),
                        kind: EntryKind::Exec,
                        oid: b1,
                        size: 18,
                    },
                    TreePatch::Set {
                        path: long_path.as_bytes().to_vec(),
                        kind: EntryKind::File,
                        oid: b2,
                        size: 18,
                    },
                ],
            )
            .unwrap();

        let mut tar_bytes = Vec::new();
        let count = write_posix_tar(&store, &root, "pkg/", &[], &mut tar_bytes).unwrap();
        assert_eq!(count, 2);
        assert_eq!(tar_bytes.len() % 512, 0);
        // Must end with two 512-byte zero EOF blocks.
        assert!(tar_bytes[tar_bytes.len() - 1024..].iter().all(|&b| b == 0));

        // Verify with system tar (`tar -tf`) if available.
        let mut child = Command::new("tar")
            .arg("-tf")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(&tar_bytes).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "tar -tf failed: {}", String::from_utf8_lossy(&out.stderr));
        let listing = String::from_utf8_lossy(&out.stdout);
        assert!(listing.contains("pkg/bin/run.sh"));
        assert!(listing.contains(&format!("pkg/{long_path}")));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
