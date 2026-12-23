//! 100% GitLab-compatible bidirectional Git bridge.
//!
//! - Import: reads commits/trees/blobs from any compliant Git repository (or bare mirror fetched from GitLab)
//!   via `gix`, verifies giv admission policy on the active tree, and ingests objects into giv's pack slab
//!   (or links read-only base packs for instant zero-copy startup).
//! - Export: collects only new reachable commits/trees/blobs since the target Git ref, emits a canonical
//!   Git packfile v2 (`PACK\0\0\0\2...` + zlib + trailing SHA-1 checksum), installs it into the target bare
//!   or working Git repo via `git index-pack --stdin` (0 loose objects!), updates the ref fast-forward, and
//!   optionally pushes to a remote (auto-handling non-FF by importing + in-memory rebasing).

#![cfg_attr(not(unix), allow(dead_code))]

use crate::admission;
use crate::lfs::{LfsExport, LfsStore};
use crate::merge;
use crate::meta::{ExportRewrite, MetaStore};
use crate::oid::{ObjKind, Oid};
use crate::store::{CommitObj, EntryKind, ObjectStore};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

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
    // The control protocol reports this separately alongside the export report.
    #[serde(skip)]
    pub lfs_copied: usize,
}

const MAX_REPLAY_COMMITS: usize = 10_000;
const MAX_EXPORT_COMMITS: usize = 100_000;

fn history_limit_error(operation: &str, limit: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{operation} exceeds the {limit}-commit limit; refusing to publish incomplete history"),
    )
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

fn strip_rewritten_headers(headers: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(headers.len());
    let mut skipping = false;
    for h in headers {
        if h.starts_with(' ') {
            if !skipping {
                out.push(h);
            }
            continue;
        }
        skipping = h.starts_with("gpgsig ")
            || h.starts_with("gpgsig-sha256 ")
            || h.starts_with("mergetag ");
        if !skipping {
            out.push(h);
        }
    }
    out
}

/// Atomically installs a Git Packfile v2 stream into `target_repo` using `git index-pack --stdin`,
/// producing standard `pack-<sha1>.pack`/`.idx` filenames (so `git gc`/`repack` properly collects them)
/// and feeding stdin on a scoped thread so large packs never deadlock or leave zombie processes.
fn install_pack_into_git(real_git: &Path, target_repo: &gix::Repository, pack: &[u8]) -> io::Result<()> {
    let pack_dir = target_repo.common_dir().join("objects").join("pack");
    fs::create_dir_all(&pack_dir)?;
    let mut child = Command::new(real_git)
        .arg("--git-dir")
        .arg(target_repo.git_dir())
        .args(["index-pack", "--stdin"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or_else(|| io::Error::other("missing index-pack stdin"))?;
    let (write_res, wait_res) = std::thread::scope(|s| {
        let writer = s.spawn(move || -> io::Result<()> {
            let r = stdin.write_all(pack);
            drop(stdin);
            r
        });
        let output = child.wait_with_output();
        let wr = writer
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("index-pack stdin writer panicked")));
        (wr, output)
    });
    let output = wait_res?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git index-pack failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    if let Err(e) = write_res {
        if e.kind() != io::ErrorKind::BrokenPipe {
            return Err(e);
        }
    }
    Ok(())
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

/// Checks whether a Git repo's target tree passes giv admission rules and returns detected repo features.
pub fn check_git_admission_detailed(
    git_path: &Path,
    ref_spec: &str,
) -> io::Result<(Oid, Vec<admission::Violation>, admission::TreeFeatures)> {
    let (repo, commit_oid) = resolve_git_ref(git_path, ref_spec)?;
    let commit = repo.find_commit(gix::ObjectId::from(commit_oid)).map_err(other)?;
    let root_tree = Oid::from(commit.tree_id().map_err(other)?.detach());
    let mut violations = Vec::new();
    let mut features = admission::TreeFeatures::default();
    check_gix_tree(&repo, gix::ObjectId::from(root_tree), b"", &mut violations, &mut features)?;
    Ok((commit_oid, violations, features))
}

/// Checks whether a Git repo's target tree passes giv admission rules (with feature summary).

fn check_gix_tree(
    repo: &gix::Repository,
    tree_id: gix::ObjectId,
    prefix: &[u8],
    out: &mut Vec<admission::Violation>,
    features: &mut admission::TreeFeatures,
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
            EntryKind::Module => features.submodules.push(rel),
            EntryKind::Link => features.symlinks += 1,
            EntryKind::Dir => check_gix_tree(repo, e.oid.to_owned(), &path, out, features)?,
            EntryKind::File | EntryKind::Exec => {
                if &*e.filename == b".gitattributes" {
                    let blob = repo.find_object(e.oid.to_owned()).map_err(other)?;
                    if admission::has_lfs_attribute(&blob.data) {
                        features.has_lfs = true;
                    }
                    out.extend(admission::check_attributes_bytes(&rel, &blob.data));
                }
            }
        }
    }
    Ok(())
}

/// Imports `refs/tags/*` (peeling annotated tags to commit OIDs) from a Git repository into `MetaStore`.
/// Used on onboarding (`giv init --from-git`) so `giv describe` / `git describe --tags` work immediately.
pub fn import_tags_from_git(meta: &MetaStore, git_path: &Path) -> io::Result<usize> {
    import_tags(meta, git_path, None)
}

/// The primary ref is already committed. Report tag failure explicitly so a
/// caller can retry the import, including when the primary ref already exists.
pub fn import_requested_tags(
    store: &ObjectStore,
    meta: &MetaStore,
    git_path: &Path,
    copy_objects: bool,
    dst_ref: &str,
) -> io::Result<usize> {
    import_tags(meta, git_path, Some((store, copy_objects)))
        .map_err(|e| io::Error::new(e.kind(), format!("imported {dst_ref}, but tag import failed: {e}")))
}

fn import_tags(meta: &MetaStore, git_path: &Path, requested: Option<(&ObjectStore, bool)>) -> io::Result<usize> {
    let repo = open_git_repo(git_path)?;
    let refs = repo.references().map_err(other)?;
    let iter = refs.prefixed("refs/tags/").map_err(other)?;
    let mut batch = Vec::new();
    for r in iter {
        let read_tag = || -> io::Result<Option<(String, Oid)>> {
            let mut reference = r.map_err(other)?;
            let name = reference.name().as_bstr().to_string();
            if meta.get_ref(&name).is_some() {
                return Ok(None);
            }
            let id = reference.peel_to_id().map_err(other)?;
            let obj = repo.find_object(id.detach()).map_err(other)?;
            // Tags pointing at blobs or trees are valid but cannot name a GIV revision.
            Ok((obj.kind == gix::object::Kind::Commit).then(|| (name, Oid::from(obj.id))))
        };
        match read_tag() {
            Ok(Some(tag)) => batch.push(tag),
            Err(e) if requested.is_some() => return Err(e),
            _ => {} // Implicit onboarding keeps its best-effort tag discovery.
        }
    }
    if let Some((store, copy_objects)) = requested {
        // A tag may point outside the primary ref's history.
        ingest_gix_commits(&repo, store, batch.iter().map(|(_, oid)| *oid), copy_objects)?;
    }
    meta.set_refs_batch(&batch)
}

/// Reads `remote.origin.url` from a source Git repository if configured.
pub fn read_origin_remote_url(git_path: &Path) -> Option<String> {
    let repo = open_git_repo(git_path).ok()?;
    let cfg = repo.config_snapshot();
    cfg.string("remote.origin.url")
        .map(|v| String::from_utf8_lossy(v.as_ref()).into_owned())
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
    let (commit_oid, root_tree, imported_objects) =
        import_git_objects(store, git_path, src_ref, copy_objects, skip_admission)?;
    let main_rev = publish_import(meta, git_path, src_ref, dst_ref, commit_oid, imported_objects)?;
    Ok(ImportReport {
        ref_name: dst_ref.to_string(),
        commit_oid,
        tree_oid: root_tree,
        imported_objects,
        fast_linked: !copy_objects,
        main_rev,
    })
}

// Divergent exports need remote objects to validate the replay before publishing any refs.
fn import_git_objects(
    store: &ObjectStore,
    git_path: &Path,
    src_ref: &str,
    copy_objects: bool,
    skip_admission: bool,
) -> io::Result<(Oid, Oid, usize)> {
    let (repo, commit_oid) = resolve_git_ref(git_path, src_ref)?;
    let commit = repo.find_commit(gix::ObjectId::from(commit_oid)).map_err(other)?;
    let root_tree = Oid::from(commit.tree_id().map_err(other)?.detach());

    if !skip_admission {
        let mut violations = Vec::new();
        let mut features = admission::TreeFeatures::default();
        check_gix_tree(&repo, gix::ObjectId::from(root_tree), b"", &mut violations, &mut features)?;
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

    let imported_objects = ingest_gix_commits(&repo, store, [commit_oid], copy_objects)?;
    Ok((commit_oid, root_tree, imported_objects))
}

fn ingest_gix_commits(
    repo: &gix::Repository,
    store: &ObjectStore,
    tips: impl IntoIterator<Item = Oid>,
    copy_objects: bool,
) -> io::Result<usize> {
    // Iterative postorder: shared parents can occur at different depths in a
    // merge, so reversing a breadth-first walk does not order these writes.
    enum Visit {
        Enter(Oid),
        Write(Oid, Vec<u8>),
    }
    let mut stack: Vec<_> = tips.into_iter().map(Visit::Enter).collect();
    let mut seen_commits = HashSet::new();
    let mut seen_objs = HashSet::new();
    let mut count = 0;
    while let Some(visit) = stack.pop() {
        let cid = match visit {
            Visit::Enter(cid) => cid,
            Visit::Write(cid, raw) => {
                store.put_object_with_oid(ObjKind::Commit, cid, &raw)?;
                count += 1;
                continue;
            }
        };
        if !seen_commits.insert(cid) {
            continue;
        }
        let commit = if store.has_in_slab(&cid) {
            // Older interrupted imports could leave a child without its
            // parents. Follow those edges even when the tip itself exists.
            store.read_commit(&cid)?
        } else if !copy_objects && store.has_object(&cid)? {
            // The immutable base Git repository supplies this whole history.
            continue;
        } else {
            let obj = repo.find_commit(gix::ObjectId::from(cid)).map_err(other)?;
            let parsed = CommitObj::parse(&obj.data)?;
            stack.push(Visit::Write(cid, obj.data.clone()));
            parsed
        };
        ingest_gix_tree(repo, store, commit.tree, &mut seen_objs, &mut count, copy_objects)?;
        stack.extend(commit.parents.into_iter().map(Visit::Enter));
    }
    if !seen_objs.is_empty() {
        store.sync_slab()?;
    }
    Ok(count)
}

fn publish_import(
    meta: &MetaStore,
    git_path: &Path,
    src_ref: &str,
    dst_ref: &str,
    commit_oid: Oid,
    imported_objects: usize,
) -> io::Result<u64> {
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

    Ok(main_rev)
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
    if store.has_in_slab(&tree_oid) || (!copy_objects && store.has_object(&tree_oid)?) {
        return Ok(());
    }
    let obj = repo.find_object(gix::ObjectId::from(tree_oid)).map_err(other)?;
    let raw = obj.data.clone();

    // Ingest children (subtrees & blobs) BEFORE writing the parent tree so crashes never leave dangling trees.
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
                if store.has_in_slab(&child_oid) || (!copy_objects && store.has_object(&child_oid)?) {
                    continue;
                }
                let bobj = repo.find_object(e.oid.to_owned()).map_err(other)?;
                store.put_object_with_oid(ObjKind::Blob, child_oid, &bobj.data)?;
                *count += 1;
            }
        }
    }
    store.put_object_with_oid(ObjKind::Tree, tree_oid, &raw)?;
    *count += 1;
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

// A merge cannot be replayed as a series of first-parent diffs: this would
// reintroduce changes that its resolution explicitly discarded.
fn linear_replay(store: &ObjectStore, mut tip: Oid, base: Oid) -> io::Result<Vec<Oid>> {
    let mut pending = Vec::new();
    while tip != base {
        if pending.len() == MAX_REPLAY_COMMITS {
            return Err(history_limit_error("git export replay", MAX_REPLAY_COMMITS));
        }
        let commit = store.read_commit(&tip)?;
        let [parent] = commit.parents.as_slice() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot replay non-linear git export history at {tip}"),
            ));
        };
        pending.push(tip);
        tip = *parent;
    }
    pending.reverse();
    Ok(pending)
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
    lfs: &LfsStore,
    target_git: &Path,
    src_ref: &str,
    dst_git_ref: &str,
    real_git: &Path,
) -> io::Result<ExportReport> {
    export_to_git_inner(
        store,
        meta,
        lfs,
        ExportTarget::Local(target_git),
        src_ref,
        dst_git_ref,
        real_git,
    )
}

enum ExportTarget<'a> {
    Local(&'a Path),
    Mirror { dir: &'a Path, url: &'a str, fetched: bool },
}

fn export_to_git_inner(
    store: &ObjectStore,
    meta: &MetaStore,
    lfs: &LfsStore,
    target: ExportTarget<'_>,
    src_ref: &str,
    dst_git_ref: &str,
    real_git: &Path,
) -> io::Result<ExportReport> {
    let (target_git, remote_url, missing_remote_ref) = match target {
        ExportTarget::Local(dir) => (dir, None, false),
        ExportTarget::Mirror { dir, url, fetched } => (dir, Some(url), !fetched),
    };
    let original_tip = meta
        .get_ref(src_ref)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("giv ref {src_ref} not found")))?;

    let mut giv_tip = original_tip;
    let target_repo = open_git_repo(target_git)?;

    let deliver_lfs = |trees| {
        let export = lfs.copy_objects_to_git(store, target_repo.common_dir(), trees)?;
        if let Some(url) = remote_url {
            push_lfs(real_git, target_git, url, &export)?;
        }
        Ok::<_, io::Error>(export.copied)
    };

    // Inspect target Git repo's current ref (propagate I/O errors; only treat NotFound as absent branch).
    let cached_tip = match resolve_git_ref(target_git, dst_git_ref) {
        Ok((_, oid)) => Some(oid),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    // A missing upstream ref makes the full source history newly reachable,
    // even if an earlier sync left that exact tip in the private mirror.
    let mut target_tip = if missing_remote_ref { None } else { cached_tip };
    if target_tip == Some(giv_tip) {
        return Ok(ExportReport {
            ref_name: dst_git_ref.to_string(),
            from_oid: target_tip,
            to_oid: giv_tip,
            exported_commits: 0,
            exported_objects: 0,
            pack_bytes: 0,
            rebased_on_remote: false,
            lfs_copied: deliver_lfs(vec![store.commit_tree(&giv_tip)?])?,
        });
    }

    let mut pending_import = None;
    let mut rewrites = HashMap::new();
    // Check fast-forward against target_tip; if target moved (human pushed to GitLab), import & replay!
    if let Some(orig_remote_oid) = target_tip {
        if !store.has_object(&orig_remote_oid)? || !merge::is_ancestor(store, &orig_remote_oid, &giv_tip)? {
            // Import remote commits into giv first (copying objects so we can merge in-memory),
            // and use the freshly imported commit OID as our rebase target & CAS expectation.
            let (remote_oid, _, imported_objects) = import_git_objects(store, target_git, dst_git_ref, true, false)?;
            target_tip = Some(remote_oid);
            let base = merge::merge_base(store, &remote_oid, &giv_tip)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unrelated histories between {src_ref} ({giv_tip}) and {dst_git_ref} ({remote_oid})"),
                )
            })?;
            // Collect linear commits from base..giv_tip in oldest-first order and replay onto remote_oid.
            let to_replay = linear_replay(store, giv_tip, base)?;
            let mut cur_parent = remote_oid;
            for old_cid in to_replay {
                let c = store.read_commit(&old_cid)?;
                let parent_tree = match c.parents.first() {
                    Some(p) => Some(store.commit_tree(p)?),
                    None => None,
                };
                let cur_tree = store.commit_tree(&cur_parent)?;
                let merge_opts = merge::MergeOptions::for_commit_replay(
                    merge::commit_timestamp(store, &cur_parent),
                    merge::parse_git_timestamp(&c.committer),
                );
                let merged = merge::merge_trees_with_options(
                    store,
                    parent_tree,
                    Some(cur_tree),
                    Some(c.tree),
                    merge_opts,
                )?;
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
                    extra_headers: strip_rewritten_headers(c.extra_headers),
                };
                let commit_oid = store.write_commit(&new_commit)?;
                rewrites.insert(
                    old_cid,
                    ExportRewrite {
                        base_commit: cur_parent,
                        commit_oid,
                        tree_oid: merged.tree_oid,
                    },
                );
                cur_parent = commit_oid;
            }
            store.sync_slab()?;
            giv_tip = cur_parent;
            pending_import = Some((remote_oid, imported_objects));
        }
    }

    // Determine which objects are missing in `target_git`.
    let mut trees = Vec::new();
    // Neither index-pack nor update-ref guarantees connectivity. Prove that every
    // edge outside this walk leads back to the history already on the target.
    let commits = merge::rev_walk(store, &giv_tip, target_tip.as_ref(), MAX_EXPORT_COMMITS + 1)?;
    if commits.len() > MAX_EXPORT_COMMITS {
        return Err(history_limit_error("git export", MAX_EXPORT_COMMITS));
    }
    let included: HashSet<_> = commits.iter().copied().collect();
    if target_tip != Some(giv_tip) && !included.contains(&giv_tip) {
        return Err(io::Error::other(format!("git export omitted tip {giv_tip}")));
    }
    let mut objects: Vec<(ObjKind, Vec<u8>)> = Vec::new();
    let mut visited: HashSet<Oid> = HashSet::new();

    for cid in &commits {
        if !visited.insert(*cid) {
            continue;
        }
        let (kind, raw) = store.read_raw(cid)?;
        let parsed = CommitObj::parse(&raw)?;
        trees.push(parsed.tree);
        for parent in parsed.parents {
            if included.contains(&parent) {
                continue;
            }
            if let Some(stop) = target_tip {
                if merge::is_ancestor(store, &parent, &stop)? {
                    continue;
                }
            }
            return Err(io::Error::other(format!("git export omitted parent {parent} of {cid}")));
        }
        // A dangling, preloaded commit or tree need not have its children.
        if target_repo
            .try_find_header(gix::ObjectId::from(*cid))
            .map_err(other)?
            .is_none()
        {
            objects.push((kind, raw));
        }
        collect_missing_tree(store, &target_repo, parsed.tree, &mut visited, &mut objects)?;
    }

    let lfs_copied = deliver_lfs(trees)?;
    let exported_objects = objects.len();
    let mut pack_bytes = 0usize;
    if !objects.is_empty() {
        let pack = build_git_packfile_v2(&objects)?;
        pack_bytes = pack.len();
        install_pack_into_git(real_git, &target_repo, &pack)?;
    }

    let rebased_on_remote = pending_import.is_some();
    if let Some((remote_oid, imported_objects)) = pending_import {
        meta.publish_export_rebase(src_ref, original_tip, giv_tip, remote_oid, &rewrites)?;
        if src_ref != "refs/giv/remote-import" {
            publish_import(
                meta,
                target_git,
                dst_git_ref,
                "refs/giv/remote-import",
                remote_oid,
                imported_objects,
            )?;
        }
    }

    // Atomically update target ref (strict CAS against expected old tip, or 40 zeros for brand-new ref).
    let expected_old = target_tip
        .or(cached_tip)
        .map(|o| o.to_hex())
        .unwrap_or_else(|| "0000000000000000000000000000000000000000".to_string());
    let out = Command::new(real_git)
        .arg("--git-dir")
        .arg(target_repo.git_dir())
        .arg("update-ref")
        .arg(dst_git_ref)
        .arg(giv_tip.to_hex())
        .arg(expected_old)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()?;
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
        lfs_copied,
    })
}

/// Exports an arbitrary commit OID (and any ancestors/trees/blobs missing from `target_git`)
/// via a single canonical Git packfile (`git index-pack`, 0 loose objects), and optionally updates `dst_git_ref`.
/// When `dst_git_ref` is `None`, installs the pack and required LFS payloads,
/// leaving ref CAS/reflog updates to the caller.
pub fn export_commit_to_git(
    store: &ObjectStore,
    lfs: &LfsStore,
    target_git: &Path,
    commit_oid: Oid,
    dst_git_ref: Option<&str>,
    real_git: &Path,
) -> io::Result<ExportReport> {
    export_commit_to_git_inner(store, lfs, target_git, commit_oid, dst_git_ref, real_git, None)
}

fn export_commit_to_git_inner(
    store: &ObjectStore,
    lfs: &LfsStore,
    target_git: &Path,
    commit_oid: Oid,
    dst_git_ref: Option<&str>,
    real_git: &Path,
    remote_url: Option<&str>,
) -> io::Result<ExportReport> {
    let target_repo = open_git_repo(target_git)?;
    let from_oid = dst_git_ref.and_then(|r| resolve_git_ref(target_git, r).ok().map(|(_, oid)| oid));

    // BFS ancestors stopping whenever `target_repo` already holds the commit.
    let mut packed_tips = Vec::new();
    let mut queue = VecDeque::new();
    let mut visited_commits = HashSet::new();
    let mut visited_objs = HashSet::new();
    let mut objects: Vec<(ObjKind, Vec<u8>)> = Vec::new();
    let mut exported_commits = 0usize;

    let mut trees = vec![store.commit_tree(&commit_oid)?];
    queue.push_back(commit_oid);
    visited_commits.insert(commit_oid);

    while let Some(cid) = queue.pop_front() {
        if target_repo
            .try_find_header(gix::ObjectId::from(cid))
            .ok()
            .flatten()
            .is_some()
        {
            if Some(cid) != from_oid {
                packed_tips.push(cid);
            }
            continue;
        }
        if !visited_objs.insert(cid) {
            continue;
        }
        let (kind, raw) = store.read_raw(&cid)?;
        let parsed = CommitObj::parse(&raw)?;
        if cid != commit_oid {
            trees.push(parsed.tree);
        }
        objects.push((kind, raw));
        exported_commits += 1;
        collect_missing_tree(store, &target_repo, parsed.tree, &mut visited_objs, &mut objects)?;
        for p in parsed.parents {
            if visited_commits.insert(p) {
                queue.push_back(p);
            }
        }
    }

    // The pack walk stops at existing objects. A previous objects-only
    // export may have installed an entire unpublished history there. Check
    // its trees as well. Only local destination refs prove prior publication:
    // a private mirror may cache refs from a previous push or a different remote.
    for tips in packed_tips.chunks(128) {
        let mut walk = Command::new(real_git);
        walk.arg("--git-dir")
            .arg(target_repo.git_dir())
            .args(["rev-list", "--format=%T", "--no-commit-header"])
            .args(tips.iter().map(Oid::to_hex));
        if remote_url.is_none() {
            walk.args(["--not", "--all"]);
        }
        let out = walk
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "cannot inspect preinstalled Git history: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        for tree in std::str::from_utf8(&out.stdout).map_err(other)?.lines() {
            let tree = Oid::from_hex(tree)?;
            // An unpublished commit may be present without its tree or blobs.
            // Reuse the same visited set as the initial pack walk.
            collect_missing_tree(store, &target_repo, tree, &mut visited_objs, &mut objects)?;
            trees.push(tree);
        }
    }

    let export = lfs.copy_objects_to_git(store, target_repo.common_dir(), trees)?;
    if let Some(url) = remote_url {
        push_lfs(real_git, target_git, url, &export)?;
    }
    let lfs_copied = export.copied;
    let exported_objects = objects.len();
    let mut pack_bytes = 0usize;
    if !objects.is_empty() {
        let pack = build_git_packfile_v2(&objects)?;
        pack_bytes = pack.len();
        install_pack_into_git(real_git, &target_repo, &pack)?;
    }

    if let Some(dst_ref) = dst_git_ref {
        let out = Command::new(real_git)
            .arg("--git-dir")
            .arg(target_repo.git_dir())
            .arg("update-ref")
            .arg(dst_ref)
            .arg(commit_oid.to_hex())
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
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
        lfs_copied,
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
    // Repository::try_find_header synthesizes the empty tree even in a
    // completely empty ODB. Git fsck requires an actual object in the pack.
    use gix::odb::Header;
    if target_repo
        .objects
        .try_header(&gix::ObjectId::from(tree_oid))
        .map_err(other)?
        .is_none()
    {
        out.push(store.read_raw(&tree_oid)?);
    }
    let tree = store.tree_shallow(&tree_oid)?;
    for e in &tree.entries {
        if e.kind == EntryKind::Dir {
            collect_missing_tree(store, target_repo, e.oid, visited, out)?;
        } else if e.kind != EntryKind::Module {
            if !visited.insert(e.oid) {
                continue;
            }
            if target_repo
                .try_find_header(gix::ObjectId::from(e.oid))
                .map_err(other)?
                .is_some()
            {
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

// A bare mirror has no pre-push hook. Upload every required object, even on a retry
// where none were newly copied, before allowing either mirror or remote publication.
fn push_lfs(real_git: &Path, mirror: &Path, remote_url: &str, export: &LfsExport) -> io::Result<()> {
    if export.required.is_empty() {
        return Ok(());
    }
    for batch in export.required.chunks(128) {
        let out = Command::new(real_git)
            .arg("--git-dir")
            .arg(mirror)
            .arg("-c")
            .arg(format!("remote.giv-lfs.url={remote_url}"))
            .args([
                "-c",
                "lfs.allowincompletepush=false",
                "lfs",
                "push",
                "--object-id",
                "giv-lfs",
            ])
            .args(batch.iter().map(|ptr| &ptr.sha256))
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "Git LFS upload failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    // Git LFS's local adapter can report success for a pre-existing corrupt object.
    let url = gix::url::parse(remote_url).map_err(other)?;
    if url.scheme == gix::url::Scheme::File {
        let repo = open_git_repo(Path::new(std::str::from_utf8(&url.path).map_err(other)?))?;
        for ptr in &export.required {
            ptr.verify_in(repo.common_dir())?;
        }
    }
    Ok(())
}

fn open_mirror(meta: &MetaStore, repo_dir: &Path, real_git: &Path) -> io::Result<(std::path::PathBuf, impl Drop)> {
    // Serialize all mirror operations with an exclusive flock so concurrent sync-remote calls never race.
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(repo_dir.join("git-mirror.lock"))?;
    crate::sys::lock_exclusive(&lock_file)?;
    struct FlockGuard(fs::File);
    impl Drop for FlockGuard {
        fn drop(&mut self) {
            crate::sys::unlock_file(&self.0);
        }
    }
    let guard = FlockGuard(lock_file);

    let mirror = repo_dir.join("git-mirror.git");
    if !mirror.exists() {
        let tmp_mirror = repo_dir.join(format!("git-mirror.git.tmp.{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_mirror);
        let out = Command::new(real_git)
            .args(["init", "-q", "--bare"])
            .arg(&tmp_mirror)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&tmp_mirror);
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
                let alt_dir = tmp_mirror.join("objects").join("info");
                fs::create_dir_all(&alt_dir)?;
                fs::write(alt_dir.join("alternates"), format!("{}\n", objs.display()))?;
            }
        }
        if let Err(e) = fs::rename(&tmp_mirror, &mirror) {
            let _ = fs::remove_dir_all(&tmp_mirror);
            if !mirror.exists() {
                return Err(e);
            }
        }
    }

    Ok((mirror, guard))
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
    let (mirror, _guard) = open_mirror(meta, repo_dir, real_git)?;
    // Fetch remote ref into private mirror; only tolerate missing remote ref (new branch), not auth/network errors!
    let fetch_spec = format!("+{remote_ref}:{remote_ref}");
    let fetch_out = Command::new(real_git)
        .arg("--git-dir")
        .arg(&mirror)
        .args(["fetch", "--no-tags", "-q", remote_url, &fetch_spec])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()?;
    let fetched = if fetch_out.status.success() {
        true
    } else {
        let stderr = String::from_utf8_lossy(&fetch_out.stderr);
        if stderr.contains("couldn't find remote ref") || stderr.contains("does not match any") {
            false
        } else {
            return Err(io::Error::other(format!(
                "git fetch from {remote_url} failed: {}",
                stderr.trim()
            )));
        }
    };

    // Export giv -> mirror (auto-imports remote human commits & rebases in-memory if non-FF!).
    let lfs = LfsStore::open(Some(repo_dir), meta.config().base_git_dir.as_deref().map(Path::new));
    let export = export_to_git_inner(
        store,
        meta,
        &lfs,
        ExportTarget::Mirror {
            dir: &mirror,
            url: remote_url,
            fetched,
        },
        src_ref,
        remote_ref,
        real_git,
    )?;

    // Push mirror -> remote strictly fast-forward (never --force!).
    let push_spec = format!("{remote_ref}:{remote_ref}");
    push_mirror(&mirror, real_git, remote_url, &push_spec)?;

    Ok(RemoteSyncReport {
        remote_url: remote_url.to_string(),
        src_ref: src_ref.to_string(),
        remote_ref: remote_ref.to_string(),
        fetched,
        pushed: true,
        export,
    })
}

fn push_mirror(mirror: &Path, real_git: &Path, remote_url: &str, push_spec: &str) -> io::Result<()> {
    let push_out = Command::new(real_git)
        .arg("--git-dir")
        .arg(mirror)
        .args(["push", "-q", "--", remote_url, push_spec])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()?;
    if !push_out.status.success() {
        return Err(io::Error::other(format!(
            "git push to {remote_url} failed: {}",
            String::from_utf8_lossy(&push_out.stderr)
        )));
    }

    // Keep mirror pack count bounded on long-running sync loops.
    let pack_count = fs::read_dir(mirror.join("objects").join("pack"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("pack"))
        .count();
    if pack_count > 20 {
        let _ = Command::new(real_git)
            .arg("--git-dir")
            .arg(mirror)
            .args(["repack", "-Ad", "-q"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output();
    }

    Ok(())
}

/// Publish exactly the workspace commit, without rewriting a source branch
/// or selecting a stale mirror ref when the histories have diverged.
pub(crate) fn push_head(
    store: &ObjectStore,
    meta: &MetaStore,
    lfs: &crate::lfs::LfsStore,
    repo_dir: &Path,
    oid: Oid,
    dst: &str,
    real_git: &Path,
) -> io::Result<()> {
    let config = meta.config();
    if let Some(path) = config.base_git_dir.as_deref().filter(|s| !s.is_empty()) {
        let target = Path::new(path);
        let expected = match resolve_git_ref(target, dst) {
            Ok((_, old)) => {
                if !merge::is_ancestor(store, &old, &oid)? {
                    return Err(io::Error::other(format!("non-fast-forward update of {dst}")));
                }
                old
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Oid::ZERO,
            Err(e) => return Err(e),
        };
        let report = export_commit_to_git(store, lfs, target, oid, None, real_git)?;
        let out = Command::new(real_git)
            .arg("--git-dir")
            .arg(open_git_repo(target)?.git_dir())
            .args(["update-ref", "--no-deref", dst, &oid.to_hex(), &expected.to_hex()])
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "git update-ref failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        if oid != expected {
            meta.set_last_exported(oid)?;
            meta.record_op(
                "export",
                "git-bridge",
                Some(dst.to_string()),
                (!expected.is_zero()).then_some(expected),
                Some(oid),
                serde_json::json!({
                    "target": path,
                    "exported_commits": report.exported_commits,
                    "exported_objects": report.exported_objects,
                    "pack_bytes": report.pack_bytes,
                    "rebased_on_remote": false,
                }),
            )?;
        }
        return Ok(());
    }
    let url = config
        .git_remote
        .filter(|s| !s.is_empty())
        .ok_or_else(|| io::Error::other("no origin configured"))?;
    let (mirror, _guard) = open_mirror(meta, repo_dir, real_git)?;
    export_commit_to_git_inner(store, lfs, &mirror, oid, None, real_git, Some(&url))?;
    push_mirror(&mirror, real_git, &url, &format!("{oid}:{dst}"))?;
    meta.set_last_exported(oid)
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
    if !store.list_files_for_literal_prefixes(root_tree, path_filters, &mut files)? {
        store.list_files_shallow(root_tree, b"", &mut files)?;
    }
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
        if entry.kind == EntryKind::Module {
            continue;
        }
        let full_name = if prefix.is_empty() {
            rel.into_owned()
        } else {
            format!("{prefix}{rel}")
        };
        let data = store.blob(&entry.oid)?;
        if entry.kind == EntryKind::Link {
            write_tar_symlink_entry(out, &full_name, &data)?;
        } else {
            let mode = if entry.kind == EntryKind::Exec { 0o755 } else { 0o644 };
            write_tar_entry(out, &full_name, mode, &data)?;
        }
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

fn pax_record(key: &str, value: &str) -> String {
    let body = format!(" {key}={value}\n");
    let mut len = body.len() + 1;
    loop {
        let total = len.to_string().len() + body.len();
        if total == len {
            return format!("{len}{body}");
        }
        len = total;
    }
}

fn write_tar_symlink_entry(out: &mut dyn Write, name: &str, target: &[u8]) -> io::Result<()> {
    let name_bytes = name.as_bytes();
    let target_str = String::from_utf8_lossy(target);
    let (hdr_name, hdr_prefix) = split_ustar_name(name_bytes);
    let need_pax = hdr_name.is_none() || target.len() > 100;
    if need_pax {
        let mut pax_payload = String::new();
        if hdr_name.is_none() {
            pax_payload.push_str(&pax_record("path", name));
        }
        if target.len() > 100 {
            pax_payload.push_str(&pax_record("linkpath", &target_str));
        }
        let fallback = &name_bytes[..name_bytes.len().min(99)];
        write_raw_tar_header_ext(out, fallback, b"", b"", 0o644, pax_payload.len() as u64, b'x')?;
        write_tar_padded(out, pax_payload.as_bytes())?;
        let link_fallback = &target[..target.len().min(99)];
        write_raw_tar_header_ext(out, fallback, b"", link_fallback, 0o777, 0, b'2')?;
    } else {
        write_raw_tar_header_ext(
            out,
            hdr_name.unwrap(),
            hdr_prefix.unwrap_or(b""),
            target,
            0o777,
            0,
            b'2',
        )?;
    }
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
        if b == b'/' && i > 0 && i <= 155 && name.len() - i - 1 <= 100 {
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
    write_raw_tar_header_ext(out, name, prefix, b"", mode, size, typeflag)
}

fn write_raw_tar_header_ext(
    out: &mut dyn Write,
    name: &[u8],
    prefix: &[u8],
    linkname: &[u8],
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
    let lcopy = linkname.len().min(100);
    hdr[157..157 + lcopy].copy_from_slice(&linkname[..lcopy]);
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
mod history_tests;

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
