//! Read a batch through a single read-only object store. No per-blob RPC,
//! hex encoding, or collection of the whole response in memory.
use super::{call, read::open_marker_store, WorkspaceMarker};
use crate::{
    oid::{ObjKind, Oid},
    store::{EntryKind, ObjectStore},
};
use serde_json::json;
use std::collections::BTreeSet;
use std::io::{self, BufRead, Write};

fn resolve(marker: &WorkspaceMarker, spec: &str) -> io::Result<Oid> {
    let v = call(
        marker,
        json!({"op":"resolve_rev","workspace":marker.workspace,"rev":spec}),
    )
    .map_err(|e| {
        if e.contains("unknown revision") || e.contains("has no parent") {
            io::Error::new(io::ErrorKind::NotFound, e)
        } else {
            io::Error::other(e)
        }
    })?;
    Oid::from_hex(v["oid"].as_str().unwrap_or(""))
}

fn tree(store: &ObjectStore, id: Oid) -> io::Result<Oid> {
    match store.object_header(&id)?.0 {
        ObjKind::Tree => Ok(id),
        ObjKind::Commit => store.commit_tree(&id),
        _ => Err(io::Error::other("expected a tree or commit")),
    }
}

fn batch(marker: &WorkspaceMarker, prefix: &str, data: bool, format: &str, buffered: bool) -> io::Result<()> {
    let mut rest = format;
    while let Some((_, tail)) = rest.split_once('%') {
        rest = if let Some(t) = tail.strip_prefix('%') {
            t
        } else if let Some(t) = tail
            .strip_prefix("(objectname)")
            .or_else(|| tail.strip_prefix("(objecttype)"))
            .or_else(|| tail.strip_prefix("(objectsize)"))
        {
            t
        } else {
            return Err(io::Error::other("unsupported cat-file batch format"));
        };
    }
    let store = open_marker_store(marker).map_err(io::Error::other)?;
    let mut last_tree: Option<(Oid, Oid)> = None;
    let mut out = io::BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let input = line?;
        let spec = super::read::object_spec(prefix, &input);
        let mut lookup = || -> io::Result<Option<Oid>> {
            if let Some((rev, path)) = spec.split_once(':') {
                let rev = if rev.is_empty() { "HEAD" } else { rev };
                // Only object identities are immutable across requests. A
                // long-lived client may observe a new HEAD on the next line.
                let id = Oid::from_hex(rev).or_else(|_| resolve(marker, rev))?;
                if last_tree.is_none_or(|(r, _)| r != id) {
                    last_tree = Some((id, tree(&store, id)?));
                }
                let root = last_tree.as_ref().unwrap().1;
                return if path.is_empty() {
                    Ok(Some(root))
                } else {
                    Ok(store
                        .lookup_path_shallow(&root, path.trim_end_matches('/').as_bytes())?
                        .filter(|e| !path.ends_with('/') || e.kind == EntryKind::Dir)
                        .map(|e| e.oid))
                };
            }
            if let Ok(oid) = Oid::from_hex(&spec) {
                return Ok(Some(oid));
            }
            resolve(marker, &spec).map(Some)
        };
        let mut request = || lookup().and_then(|oid| oid.map(|o| store.object_header(&o).map(|h| (o, h))).transpose());
        let result = match request() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                store.refresh()?;
                request()
            }
            result => result,
        };
        match result {
            Ok(Some((oid, (kind, size)))) => {
                let mut fmt = format;
                while let Some((literal, tail)) = fmt.split_once('%') {
                    out.write_all(literal.as_bytes())?;
                    if let Some(t) = tail.strip_prefix('%') {
                        out.write_all(b"%")?;
                        fmt = t;
                    } else if let Some(t) = tail.strip_prefix("(objectname)") {
                        write!(out, "{oid}")?;
                        fmt = t;
                    } else if let Some(t) = tail.strip_prefix("(objecttype)") {
                        out.write_all(kind.git_name().as_bytes())?;
                        fmt = t;
                    } else if let Some(t) = tail.strip_prefix("(objectsize)") {
                        write!(out, "{size}")?;
                        fmt = t;
                    }
                }
                writeln!(out, "{fmt}")?;
                if data {
                    let (_, body) = store.read_raw(&oid)?;
                    if body.len() as u64 != size {
                        return Err(io::Error::other("object size mismatch"));
                    }
                    out.write_all(&body)?;
                    out.write_all(b"\n")?;
                }
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => writeln!(out, "{input} missing")?,
        }
        if !buffered {
            out.flush()?;
        }
    }
    out.flush()
}

pub(super) fn cat_batch(marker: &WorkspaceMarker, prefix: &str, args: &[String]) -> io::Result<()> {
    let mut mode = None;
    let mut buffered = false;
    let mut format = "%(objectname) %(objecttype) %(objectsize)";
    for a in args {
        if a == "--buffer" {
            buffered = true;
            continue;
        }
        if mode.is_some() {
            return Err(io::Error::other("multiple cat-file modes"));
        }
        let (key, f) = a.split_once('=').map_or((a.as_str(), None), |(k, f)| (k, Some(f)));
        mode = Some(match key {
            "--batch" => true,
            "--batch-check" => false,
            _ => return Err(io::Error::other(format!("unsupported option {a}"))),
        });
        if let Some(f) = f {
            format = f;
        }
    }
    batch(
        marker,
        prefix,
        mode.ok_or_else(|| io::Error::other("missing batch mode"))?,
        format,
        buffered,
    )
}

#[derive(Default)]
struct Listing {
    recursive: bool,
    dirs: bool,
    trees: bool,
    names: bool,
    long: bool,
    nul: bool,
    full: bool,
    paths: BTreeSet<String>,
}

impl Listing {
    fn walk(&self, store: &ObjectStore, oid: Oid, dir: &str, strip: &str, out: &mut dyn Write) -> io::Result<()> {
        let t = if self.long {
            store.tree(&oid)?
        } else {
            store.tree_shallow(&oid)?
        };
        for e in &t.entries {
            let name = std::str::from_utf8(&e.name).map_err(io::Error::other)?;
            let path = format!("{dir}{name}");
            let sub = format!("{path}/");
            let is_dir = e.kind == EntryKind::Dir;
            let below = is_dir
                && self
                    .paths
                    .range(sub.clone()..)
                    .next()
                    .is_some_and(|p| p.starts_with(&sub));
            let selected = self.paths.is_empty()
                || self.paths.contains("")
                || self.paths.contains(&path)
                || path
                    .match_indices('/')
                    .any(|(i, _)| self.paths.contains(&path[..i]) || self.paths.contains(&path[..=i]));
            if !selected && !below {
                continue;
            }
            let descend = is_dir && (below || self.recursive);
            if selected && (!descend || self.trees) && (is_dir || !self.dirs) {
                if !self.names {
                    let kind = match e.kind {
                        EntryKind::Module => "commit",
                        EntryKind::Dir => "tree",
                        _ => "blob",
                    };
                    write!(out, "{:06o} {kind} {}", e.kind.git_mode(), e.oid)?;
                    if self.long {
                        if kind == "blob" {
                            write!(out, " {:>7}", e.size)?;
                        } else {
                            write!(out, " {:>7}", "-")?;
                        }
                    }
                    out.write_all(b"\t")?;
                }
                out.write_all(path.strip_prefix(strip).unwrap_or(&path).as_bytes())?;
                out.write_all(if self.nul { b"\0" } else { b"\n" })?;
            }
            if descend {
                self.walk(store, e.oid, &sub, strip, out)?;
            }
        }
        Ok(())
    }
}

pub(super) fn ls_tree(marker: &WorkspaceMarker, prefix: &str, args: &[String]) -> io::Result<()> {
    let mut l = Listing::default();
    let mut rev = None;
    let mut paths = false;
    let mut roots = Vec::new();
    let mut cwd = prefix;
    for a in args {
        if paths {
            roots.push(a.clone());
            continue;
        }
        match a.as_str() {
            "--" => paths = true,
            "--name-only" | "--name-status" => l.names = true,
            "--full-name" => l.full = true,
            "--full-tree" => {
                l.full = true;
                cwd = "";
            }
            "--long" => l.long = true,
            s if s.starts_with('-') => {
                for flag in s[1..].chars() {
                    match flag {
                        'z' => l.nul = true,
                        'r' => l.recursive = true,
                        'l' => l.long = true,
                        't' => l.trees = true,
                        'd' => l.dirs = true,
                        _ => return Err(io::Error::other(format!("unsupported ls-tree option {a}"))),
                    }
                }
            }
            s if rev.is_none() => rev = Some(s),
            _ => roots.push(a.clone()),
        }
    }
    if l.long && l.names {
        return Err(io::Error::other("incompatible --long and --name-only"));
    }
    if l.dirs && l.recursive {
        l.trees = true;
    }
    if roots.is_empty() && !cwd.is_empty() {
        roots.push(".".into());
    }
    for path in &mut roots {
        let slash = path.ends_with('/') || path == ".";
        *path = crate::pathspec::qualify(cwd, path);
        if path.starts_with(':') {
            return Err(io::Error::other("unsupported ls-tree pathspec magic"));
        }
        if slash && !path.is_empty() && !path.ends_with('/') {
            path.push('/');
        }
    }
    l.paths = roots.into_iter().collect();
    let spec = rev.ok_or_else(|| io::Error::other("ls-tree requires a tree-ish"))?;
    let oid = if spec.contains(':') {
        let result = call(
            marker,
            json!({"op":"cat_file","workspace":marker.workspace,"spec":spec}),
        )
        .map_err(io::Error::other)?;
        Oid::from_hex(result["oid"].as_str().unwrap_or(""))?
    } else {
        resolve(marker, spec)?
    };
    let store = open_marker_store(marker).map_err(io::Error::other)?;
    let strip = if cwd.is_empty() || l.full {
        String::new()
    } else {
        format!("{cwd}/")
    };
    let mut out = io::BufWriter::new(io::stdout().lock());
    l.walk(&store, tree(&store, oid)?, "", &strip, &mut out)?;
    out.flush()
}
