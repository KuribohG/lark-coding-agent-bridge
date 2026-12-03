//! Fast `.gitignore` matcher for workspace status, snapshotting, and `git check-ignore`/`ls-files`.

use crate::oid::Oid;
use crate::store::ObjectStore;
use crate::workspace::{Found, View};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

#[derive(Clone, Debug)]
struct Rule {
    /// Directory prefix where the `.gitignore` lived ("" for root, "a/b" for `a/b/.gitignore`).
    base: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
    has_slash: bool,
    pattern: String,
}

#[derive(Clone, Debug, Default)]
pub struct IgnoreRules {
    rules: Vec<Rule>,
}

impl IgnoreRules {
    #[cfg(test)]
    pub fn from_root_text(text: &str) -> IgnoreRules {
        let mut ig = IgnoreRules::default();
        ig.add_rules("", text);
        ig
    }

    /// Loads `.git/info/exclude` plus all committed and overlay `.gitignore` files (root + nested),
    /// honoring upper-dir overrides and whiteout deletions in O(dirty dirs) + cached tree scan.
    pub fn load_view(store: &ObjectStore, view: &View, upper_dir: Option<&Path>) -> io::Result<IgnoreRules> {
        let mut ig = IgnoreRules::default();
        // Lowest precedence: `$GIT_DIR/info/exclude` (when backed by a base Git repo).
        if let Some(excl) = store.git_exclude_path() {
            if excl.is_file() {
                if let Ok(text) = std::fs::read_to_string(excl) {
                    ig.add_rules("", &text);
                }
            }
        }

        // Collect all live `.gitignore` texts keyed by base_dir ("" for root, "a/b" for a/b/.gitignore).
        let mut by_dir: BTreeMap<String, String> = BTreeMap::new();
        for (base_dir, blob_oid) in store.gitignore_files(&view.root)?.iter() {
            let rel = if base_dir.is_empty() {
                ".gitignore".to_string()
            } else {
                format!("{base_dir}/.gitignore")
            };
            match view.find(store, rel.as_bytes())? {
                None => continue, // Deleted/whited out (or ancestor dir removed).
                Some(Found::Upper { dir: false, .. }) => {
                    if let Some(up) = upper_dir {
                        if let Ok(text) = std::fs::read_to_string(up.join(&rel)) {
                            by_dir.insert(base_dir.clone(), text);
                        }
                    }
                }
                Some(Found::Lower(_)) => {
                    if let Ok(blob) = store.blob(blob_oid) {
                        by_dir.insert(base_dir.clone(), String::from_utf8_lossy(&blob).into_owned());
                    }
                }
                _ => {}
            }
        }

        // Add any brand-new `.gitignore` files created in the upper overlay.
        if let Some(up) = upper_dir {
            for base_dir in view.upper_gitignore_dirs() {
                if by_dir.contains_key(&base_dir) {
                    continue;
                }
                let rel = if base_dir.is_empty() {
                    ".gitignore".to_string()
                } else {
                    format!("{base_dir}/.gitignore")
                };
                if let Ok(text) = std::fs::read_to_string(up.join(&rel)) {
                    by_dir.insert(base_dir, text);
                }
            }
        }

        // Sort parent directories before child directories so deeper `.gitignore` rules override shallower ones.
        let mut ordered: Vec<(String, String)> = by_dir.into_iter().collect();
        ordered.sort_by(|(a, _), (b, _)| {
            let da = if a.is_empty() { 0 } else { a.matches('/').count() + 1 };
            let db = if b.is_empty() { 0 } else { b.matches('/').count() + 1 };
            da.cmp(&db).then_with(|| a.cmp(b))
        });
        for (base_dir, text) in ordered {
            ig.add_rules(&base_dir, &text);
        }
        Ok(ig)
    }

    /// Loads `.git/info/exclude` plus all committed `.gitignore` files in `root_tree` (and optional `upper_dir`).
    #[allow(dead_code)]
    pub fn load(store: &ObjectStore, root_tree: &Oid, upper_dir: Option<&Path>) -> io::Result<IgnoreRules> {
        let mut ig = IgnoreRules::default();
        if let Some(excl) = store.git_exclude_path() {
            if excl.is_file() {
                if let Ok(text) = std::fs::read_to_string(excl) {
                    ig.add_rules("", &text);
                }
            }
        }
        let mut by_dir: BTreeMap<String, String> = BTreeMap::new();
        for (base_dir, blob_oid) in store.gitignore_files(root_tree)?.iter() {
            let rel = if base_dir.is_empty() {
                ".gitignore".to_string()
            } else {
                format!("{base_dir}/.gitignore")
            };
            if let Some(p) = upper_dir.map(|d| d.join(&rel)).filter(|p| p.is_file()) {
                if let Ok(text) = std::fs::read_to_string(p) {
                    by_dir.insert(base_dir.clone(), text);
                    continue;
                }
            }
            if let Ok(blob) = store.blob(blob_oid) {
                by_dir.insert(base_dir.clone(), String::from_utf8_lossy(&blob).into_owned());
            }
        }
        let mut ordered: Vec<(String, String)> = by_dir.into_iter().collect();
        ordered.sort_by(|(a, _), (b, _)| {
            let da = if a.is_empty() { 0 } else { a.matches('/').count() + 1 };
            let db = if b.is_empty() { 0 } else { b.matches('/').count() + 1 };
            da.cmp(&db).then_with(|| a.cmp(b))
        });
        for (base_dir, text) in ordered {
            ig.add_rules(&base_dir, &text);
        }
        Ok(ig)
    }

    pub fn add_rules(&mut self, base_dir: &str, text: &str) {
        let base = base_dir.trim_matches('/').to_string();
        for raw_line in text.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(r) => (true, r),
                None => (false, line),
            };
            let (dir_only, rest) = match rest.strip_suffix('/') {
                Some(r) => (true, r),
                None => (false, rest),
            };
            let (anchored, rest) = match rest.strip_prefix('/') {
                Some(r) => (true, r),
                None => (false, rest),
            };
            if rest.is_empty() {
                continue;
            }
            let has_slash = rest.contains('/');
            self.rules.push(Rule {
                base: base.clone(),
                negated,
                dir_only,
                anchored: anchored || has_slash,
                has_slash,
                pattern: rest.to_string(),
            });
        }
    }

    /// Returns whether `rel_path` (slash-separated, no leading slash) is ignored.
    /// Also checks ancestor directories: if an ancestor dir is ignored, everything beneath it is ignored.
    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let path = rel_path.trim_matches('/');
        if path.is_empty() {
            return false;
        }
        // Check ancestor directories first.
        let mut idx = 0;
        while let Some(slash) = path[idx..].find('/') {
            let dir = &path[..idx + slash];
            if self.match_single(dir, true).is_some() {
                return true;
            }
            idx += slash + 1;
        }
        self.match_single(path, is_dir).is_some()
    }

    /// Returns the matching rule pattern if ignored (for `git check-ignore -v`).
    pub fn matched_pattern(&self, rel_path: &str, is_dir: bool) -> Option<String> {
        let path = rel_path.trim_matches('/');
        let mut idx = 0;
        while let Some(slash) = path[idx..].find('/') {
            let dir = &path[..idx + slash];
            if let Some(pat) = self.match_single(dir, true) {
                return Some(pat);
            }
            idx += slash + 1;
        }
        self.match_single(path, is_dir)
    }

    fn match_single(&self, path: &str, is_dir: bool) -> Option<String> {
        let mut matched: Option<String> = None;
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let rel = if rule.base.is_empty() {
                path
            } else if let Some(rest) = path.strip_prefix(&rule.base).and_then(|s| s.strip_prefix('/')) {
                rest
            } else {
                continue;
            };
            let hit = if rule.anchored || rule.has_slash {
                glob_match(&rule.pattern, rel)
            } else {
                let basename = rel.rsplit('/').next().unwrap_or(rel);
                glob_match(&rule.pattern, basename)
            };
            if hit {
                if rule.negated {
                    matched = None;
                } else {
                    matched = Some(rule.pattern.clone());
                }
            }
        }
        matched
    }
}

/// Glob matcher supporting `*`, `?`, `[abc]`/`[!abc]`, and `**`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    glob_bytes(pattern.as_bytes(), text.as_bytes())
}

fn glob_bytes(pat: &[u8], txt: &[u8]) -> bool {
    let mut pi = 0;
    let mut ti = 0;
    while pi < pat.len() {
        if pat[pi] == b'*' {
            if pi + 1 < pat.len() && pat[pi + 1] == b'*' {
                // `**` matches across `/` as well.
                let mut next_pi = pi + 2;
                if next_pi < pat.len() && pat[next_pi] == b'/' {
                    next_pi += 1;
                }
                for skip in ti..=txt.len() {
                    if glob_bytes(&pat[next_pi..], &txt[skip..]) {
                        return true;
                    }
                }
                return false;
            }
            let next_pi = pi + 1;
            for skip in ti..=txt.len() {
                if skip > ti && txt[skip - 1] == b'/' {
                    break;
                }
                if glob_bytes(&pat[next_pi..], &txt[skip..]) {
                    return true;
                }
            }
            return false;
        }
        if ti >= txt.len() {
            return false;
        }
        if pat[pi] == b'?' {
            if txt[ti] == b'/' {
                return false;
            }
            pi += 1;
            ti += 1;
        } else if pat[pi] == b'[' {
            if let Some(end) = pat[pi + 1..].iter().position(|&b| b == b']') {
                let class = &pat[pi + 1..pi + 1 + end];
                let (neg, chars) = if class.first() == Some(&b'!') || class.first() == Some(&b'^') {
                    (true, &class[1..])
                } else {
                    (false, class)
                };
                let c = txt[ti];
                if c == b'/' {
                    return false;
                }
                let mut in_set = false;
                let mut i = 0;
                while i < chars.len() {
                    if i + 2 < chars.len() && chars[i + 1] == b'-' {
                        if c >= chars[i] && c <= chars[i + 2] {
                            in_set = true;
                        }
                        i += 3;
                    } else {
                        if c == chars[i] {
                            in_set = true;
                        }
                        i += 1;
                    }
                }
                if in_set == neg {
                    return false;
                }
                pi += end + 2;
                ti += 1;
            } else if pat[pi] == txt[ti] {
                pi += 1;
                ti += 1;
            } else {
                return false;
            }
        } else if pat[pi] == txt[ti] {
            pi += 1;
            ti += 1;
        } else {
            return false;
        }
    }
    ti == txt.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_gitignore_rules() {
        let ig = IgnoreRules::from_root_text("build/\n*.o\n!keep.o\n**/tmp/*.log\n/root_only\n");
        assert!(ig.is_ignored("build", true));
        assert!(ig.is_ignored("build/a/b.cc", false));
        assert!(ig.is_ignored("src/foo.o", false));
        assert!(!ig.is_ignored("src/keep.o", false));
        assert!(ig.is_ignored("a/b/tmp/x.log", false));
        assert!(ig.is_ignored("root_only", false));
        assert!(!ig.is_ignored("sub/root_only", false));
    }

    #[test]
    fn nested_gitignore_precedence_overlay_and_whiteout() {
        use crate::store::{EntryKind, TreePatch};
        use std::fs;

        let tmp = std::env::temp_dir().join(format!("giv-ignore-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let store = ObjectStore::open(&tmp.join("objects"), None).unwrap();
        let empty = store.empty_tree_oid().unwrap();

        let root_ig = store.write_blob(b"*.log\nbuild/\n").unwrap();
        let sub_ig = store.write_blob(b"!keep.log\n*.tmp\n").unwrap();
        let deep_ig = store.write_blob(b"!special.tmp\n").unwrap();
        let root_tree = store
            .patch_tree(
                empty,
                &[
                    TreePatch::Set {
                        path: b".gitignore".to_vec(),
                        kind: EntryKind::File,
                        oid: root_ig,
                        size: 13,
                    },
                    TreePatch::Set {
                        path: b"sub/.gitignore".to_vec(),
                        kind: EntryKind::File,
                        oid: sub_ig,
                        size: 16,
                    },
                    TreePatch::Set {
                        path: b"sub/deep/.gitignore".to_vec(),
                        kind: EntryKind::File,
                        oid: deep_ig,
                        size: 13,
                    },
                ],
            )
            .unwrap();

        let upper = tmp.join("upper");
        fs::create_dir_all(upper.join("other")).unwrap();
        let mut view = View::new(root_tree, root_tree, 1);

        // 1. Committed nested .gitignore rules & precedence:
        let ig = IgnoreRules::load_view(&store, &view, Some(&upper)).unwrap();
        assert!(ig.is_ignored("a.log", false));
        assert!(ig.is_ignored("sub/a.log", false));
        assert!(!ig.is_ignored("sub/keep.log", false)); // negated by sub/.gitignore
        assert!(ig.is_ignored("sub/x.tmp", false)); // ignored by sub/.gitignore
        assert!(!ig.is_ignored("other/x.tmp", false)); // sub/.gitignore does not affect other/
        assert!(!ig.is_ignored("sub/deep/special.tmp", false)); // negated by sub/deep/.gitignore

        // 2. New `.gitignore` added in upper overlay + whiteout deletion of committed `sub/.gitignore`:
        fs::write(upper.join("other/.gitignore"), b"*.gen\n").unwrap();
        view.add_upper(b"other", true);
        view.add_upper(b"other/.gitignore", false);
        view.add_white(b"sub/.gitignore");
        let ig2 = IgnoreRules::load_view(&store, &view, Some(&upper)).unwrap();
        assert!(ig2.is_ignored("other/foo.gen", false));
        assert!(!ig2.is_ignored("sub/x.tmp", false)); // sub/.gitignore was whited out!
        assert!(ig2.is_ignored("sub/keep.log", false)); // root *.log applies again!

        let _ = fs::remove_dir_all(&tmp);
    }
}
