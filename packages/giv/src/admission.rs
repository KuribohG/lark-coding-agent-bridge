//! Repository admission policy verifier.
//!
//! Enforces the giv repository contract on the active tree (not history):
//! - Regular files, executables, directories, tracked symlinks (`120000`), and submodules (`160000`)
//!   are supported natively (submodules are mounted read-only via `SubmoduleRegistry`, LFS objects
//!   are served transparently via `LfsStore`).
//! - Byte-transforming `.gitattributes` rules other than `filter=lfs` (`filter=<other>`, `eol=crlf`,
//!   `ident`, `working-tree-encoding=`) are rejected because they break 1:1 raw blob parity.

use crate::oid::Oid;
use crate::store::{EntryKind, ObjectStore};
use serde::Serialize;
use std::io;

#[derive(Clone, Debug, Serialize)]
pub struct Violation {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TreeFeatures {
    pub submodules: Vec<String>,
    pub symlinks: usize,
    pub has_lfs: bool,
}

pub(crate) enum AttributeTarget {
    Pattern(gix::glob::Pattern),
    Macro(Vec<u8>),
}

/// Share Git's C-quoted pattern boundary between admission and the LFS filter.
/// Attributes themselves are unquoted, whitespace-separated tokens.
pub(crate) fn attribute_lines(data: &[u8]) -> impl Iterator<Item = (usize, AttributeTarget, &[u8])> {
    data.strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(data)
        .split(|b| *b == b'\n')
        .enumerate()
        .filter_map(|(idx, raw)| {
            let line = raw.trim_ascii();
            if line.is_empty() || line.starts_with(b"#") {
                return None;
            }
            if let Some(definition) = line.strip_prefix(b"[attr]") {
                let definition = definition.trim_ascii_start();
                let n = definition
                    .iter()
                    .position(u8::is_ascii_whitespace)
                    .unwrap_or(definition.len());
                return (n > 0).then(|| {
                    (
                        idx + 1,
                        AttributeTarget::Macro(definition[..n].to_vec()),
                        &definition[n..],
                    )
                });
            }
            let (pattern, attrs) = match line.starts_with(b"\"").then(|| gix::quote::ansi_c::undo(line.into())) {
                Some(Ok((pattern, n))) => (gix::glob::Pattern::from_bytes(&pattern)?, &line[n..]),
                _ => {
                    let n = line.iter().position(u8::is_ascii_whitespace)?;
                    (gix::glob::Pattern::from_bytes(&line[..n])?, &line[n..])
                }
            };
            (!pattern.is_negative()).then_some((idx + 1, AttributeTarget::Pattern(pattern), attrs))
        })
}

/// Checks `.gitattributes` bytes for unsupported byte-altering attributes.
/// `filter=lfs` is supported natively by `LfsStore`; other filters/encodings/CRLF transforms are rejected.
pub fn check_attributes_bytes(rel_path: &str, data: &[u8]) -> Vec<Violation> {
    let mut out = Vec::new();
    for (line, _, attrs) in attribute_lines(data) {
        for tok in String::from_utf8_lossy(attrs).split_ascii_whitespace() {
            let lower = tok.to_ascii_lowercase();
            let bad = (tok.starts_with("filter=") && tok != "filter=lfs")
                || lower == "ident"
                || lower == "eol=crlf"
                || lower.starts_with("working-tree-encoding=");
            if bad {
                out.push(Violation {
                    path: format!("{rel_path}:{line}"),
                    reason: format!("byte-transforming .gitattributes rule `{tok}` is not allowed"),
                });
            }
        }
    }
    out
}

/// Returns true if `.gitattributes` bytes declare any `filter=lfs` pattern.
pub fn has_lfs_attribute(data: &[u8]) -> bool {
    attribute_lines(data).any(|(_, _, attrs)| attrs.split(u8::is_ascii_whitespace).any(|tok| tok == b"filter=lfs"))
}

/// Verifies an entire tree stored in `ObjectStore` against giv admission rules.
#[allow(dead_code)]
pub fn verify_tree(store: &ObjectStore, root_tree: &Oid) -> io::Result<Vec<Violation>> {
    let mut violations = Vec::new();
    let mut features = TreeFeatures::default();
    walk_tree(store, root_tree, b"", &mut violations, &mut features)?;
    Ok(violations)
}

fn walk_tree(
    store: &ObjectStore,
    tree_oid: &Oid,
    prefix: &[u8],
    out: &mut Vec<Violation>,
    features: &mut TreeFeatures,
) -> io::Result<()> {
    let tree = store.tree_shallow(tree_oid)?;
    for entry in &tree.entries {
        let mut path = Vec::with_capacity(prefix.len() + 1 + entry.name.len());
        if !prefix.is_empty() {
            path.extend_from_slice(prefix);
            path.push(b'/');
        }
        path.extend_from_slice(&entry.name);
        let rel = String::from_utf8_lossy(&path).into_owned();
        match entry.kind {
            EntryKind::Module => {
                features.submodules.push(rel);
            }
            EntryKind::Link => {
                features.symlinks += 1;
            }
            EntryKind::Dir => {
                walk_tree(store, &entry.oid, &path, out, features)?;
            }
            EntryKind::File | EntryKind::Exec => {
                if entry.name.as_ref() == b".gitattributes" {
                    let bytes = store.blob(&entry.oid)?;
                    if has_lfs_attribute(&bytes) {
                        features.has_lfs = true;
                    }
                    out.extend(check_attributes_bytes(&rel, &bytes));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_lfs_and_merge_driver_rejects_crlf_ident_and_custom_filters() {
        let ok = check_attributes_bytes(
            ".gitattributes",
            b"*.json merge=regen\n*.c text\n*.parquet filter=lfs diff=lfs merge=lfs -text\n",
        );
        assert!(ok.is_empty(), "unexpected violations: {ok:?}");
        assert!(has_lfs_attribute(b"*.parquet filter=lfs diff=lfs\n"));
        assert!(!has_lfs_attribute(b"*.c text\n"));

        let bad = check_attributes_bytes(
            ".gitattributes",
            b"*.bin filter=crypt\n*.bat eol=crlf\n*.txt ident\n*.win working-tree-encoding=UTF-16\n",
        );
        assert_eq!(bad.len(), 4);
    }
}
