//! Fast `.gitignore` matcher for workspace status, snapshotting, and `git check-ignore`/`ls-files`.

#![cfg_attr(not(unix), allow(dead_code))]

use crate::oid::Oid;
use crate::store::ObjectStore;
use crate::workspace::{Found, View};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_IGNORE_FILE_BYTES: usize = 4 << 20;

fn too_large(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("ignore file {} exceeds {MAX_IGNORE_FILE_BYTES} bytes", path.display()),
    )
}

// A partial rule set can turn a protected file into a clean candidate. Only
// optional external files may be absent. A live overlay entry must be readable.
fn read_ignore_file(path: &Path, overlay: bool) -> io::Result<Option<String>> {
    let md = match std::fs::symlink_metadata(path) {
        Err(e) if !overlay && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if overlay && md.is_symlink() {
        return Ok(None); // Git does not follow a worktree .gitignore symlink.
    }
    if !md.is_file() {
        if !overlay && path == Path::new("/dev/null") {
            return Ok(None);
        }
        return Err(io::Error::other(format!(
            "not a regular ignore file: {}",
            path.display()
        )));
    }
    let f = crate::sys::open_read_nofollow(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "not a regular ignore file: {}",
            path.display()
        )));
    }
    let mut buf = Vec::new();
    f.take(MAX_IGNORE_FILE_BYTES as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > MAX_IGNORE_FILE_BYTES {
        return Err(too_large(path));
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn read_ignore_blob(store: &ObjectStore, oid: &Oid, rel: &str) -> io::Result<String> {
    if store.object_size(oid)? > MAX_IGNORE_FILE_BYTES as u64 {
        return Err(too_large(Path::new(rel)));
    }
    let blob = store.blob(oid)?;
    if blob.len() > MAX_IGNORE_FILE_BYTES {
        return Err(too_large(Path::new(rel)));
    }
    Ok(String::from_utf8_lossy(&blob).into_owned())
}

// Read again at command time. A daemon may outlive changes to the backing
// repository's configuration. File::from_git_dir assumes a single directory
// for both config files and requires config.worktree even when it is absent.
fn ignore_config(repo: Option<&gix::Repository>) -> io::Result<gix::config::File> {
    use gix::config::file::{includes, init, Metadata};
    use gix::config::source::Kind;
    use gix::config::{File, Source};

    // Resolve includes once, after assembling the scopes in precedence order.
    let mut globals = [Kind::GitInstallation, Kind::System, Kind::Global]
        .into_iter()
        .flat_map(Kind::sources)
        .filter_map(|&source| {
            let path = source.storage_location(&mut gix::path::env::var)?;
            Some(Metadata::from(source).at(path))
        });
    let mut buf = Vec::new();
    let mut cfg = File::from_paths_metadata_buf(&mut globals, &mut buf, false, Default::default())
        .map_err(io::Error::other)?
        .unwrap_or_default();
    if let Some(repo) = repo {
        let local =
            File::from_path_no_includes(repo.common_dir().join("config"), Source::Local).map_err(io::Error::other)?;
        let worktree = local.boolean("extensions.worktreeConfig").map_err(io::Error::other)?;
        cfg.append(local).map_err(io::Error::other)?;
        if worktree == Some(true) {
            let meta = Metadata::from(Source::Worktree).at(repo.git_dir().join("config.worktree"));
            // Skip only ENOENT. An unreadable or invalid file must stop clean.
            if let Some(config) =
                File::from_paths_metadata_buf(&mut std::iter::once(meta), &mut buf, false, Default::default())
                    .map_err(io::Error::other)?
            {
                cfg.append(config).map_err(io::Error::other)?;
            }
        }
    }
    // Use the backing worktree's current HEAD, including branch changes
    // while the daemon is running. Detached HEAD has no matching branch.
    let head = repo
        .map(gix::Repository::head_name)
        .transpose()
        .map_err(io::Error::other)?
        .flatten();
    let home = std::env::home_dir();
    let options = init::Options {
        includes: includes::Options::follow(
            gix::config::path::interpolate::Context {
                home_dir: home.as_deref(),
                home_for_user: Some(gix::config::path::interpolate::home_for_user),
                ..Default::default()
            },
            includes::conditional::Context {
                git_dir: repo.map(gix::Repository::git_dir),
                branch_name: head.as_ref().map(AsRef::as_ref),
            },
        ),
        ..Default::default()
    };
    cfg.resolve_includes(options).map_err(io::Error::other)?;
    if let Some(overrides) = File::from_env(options).map_err(io::Error::other)? {
        cfg.append(overrides).map_err(io::Error::other)?;
    }
    Ok(cfg)
}

fn global_excludes(cfg: &gix::config::File) -> io::Result<Option<PathBuf>> {
    let home = std::env::home_dir();
    if let Some(path) = cfg.path("core.excludesFile") {
        if path.is_empty() {
            return Ok(None);
        }
        let path = path
            .interpolate(gix::config::path::interpolate::Context {
                home_dir: home.as_deref(),
                ..Default::default()
            })
            .map_err(io::Error::other)?;
        return Ok(Some(path));
    }
    Ok(std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|p| p.join(".config")))
        .map(|p| p.join("git/ignore")))
}

#[derive(Clone, Debug)]
pub(crate) struct Rule {
    pub source: Arc<str>,
    pub line: usize,
    /// Directory prefix where the `.gitignore` lived ("" for root, "a/b" for `a/b/.gitignore`).
    base: String,
    pub negated: bool,
    dir_only: bool,
    anchored: bool,
    has_slash: bool,
    pattern: String,
}

impl Rule {
    pub fn display_pattern(&self) -> String {
        format!(
            "{}{}{}{}",
            if self.negated { "!" } else { "" },
            if self.anchored { "/" } else { "" },
            self.pattern,
            if self.dir_only { "/" } else { "" }
        )
    }
}

#[derive(Clone, Debug, Default)]
pub struct IgnoreRules {
    rules: Vec<Rule>,
    ignore_case: bool,
}

impl IgnoreRules {
    #[cfg(test)]
    pub fn from_root_text(text: &str) -> IgnoreRules {
        let mut ig = IgnoreRules::default();
        ig.add_rules("", text);
        ig
    }

    pub(crate) fn path_case(&self) -> gix::glob::pattern::Case {
        if self.ignore_case {
            gix::glob::pattern::Case::Fold
        } else {
            gix::glob::pattern::Case::Sensitive
        }
    }

    pub(crate) fn configured_case(store: &ObjectStore) -> io::Result<gix::glob::pattern::Case> {
        let repo = store.backing_repository();
        Ok(Self::from_config(&ignore_config(repo.as_ref())?)?.path_case())
    }

    fn from_config(config: &gix::config::File) -> io::Result<Self> {
        Ok(Self {
            ignore_case: config
                .boolean("core.ignoreCase")
                .map_err(io::Error::other)?
                .unwrap_or(false),
            ..Self::default()
        })
    }

    fn standard(store: &ObjectStore) -> io::Result<Self> {
        let repo = store.backing_repository();
        let config = ignore_config(repo.as_ref())?;
        let mut ig = Self::from_config(&config)?;
        if let Some(path) = global_excludes(&config)? {
            // Resolve relative config paths for I/O only. Verbose output
            // uses the spelling from Git's configuration.
            let source = path.to_string_lossy();
            let resolved = if path.is_absolute() {
                path.clone()
            } else {
                let repo = repo
                    .as_ref()
                    .ok_or_else(|| io::Error::other("relative core.excludesFile requires a backing Git repository"))?;
                repo.workdir().unwrap_or_else(|| repo.git_dir()).join(&path)
            };
            if let Some(text) = read_ignore_file(&resolved, false)? {
                ig.add_source("", &source, &text);
            }
        }
        if let Some(repo) = repo {
            let excl = repo.common_dir().join("info/exclude");
            if let Some(text) = read_ignore_file(&excl, false)? {
                ig.add_source("", ".git/info/exclude", &text);
            }
        }
        Ok(ig)
    }

    /// Load standard excludes and all visible .gitignore files, honoring
    /// upper overrides and whiteouts in O(dirty dirs) + cached tree scan.
    pub fn load_view(store: &ObjectStore, view: &View, upper_dir: Option<&Path>) -> io::Result<IgnoreRules> {
        let mut ig = Self::standard(store)?;

        // Collect all live `.gitignore` texts keyed by base_dir ("" for root, "a/b" for a/b/.gitignore).
        let mut by_dir: BTreeMap<String, String> = BTreeMap::new();
        let empty_sub = crate::submodule::SubmoduleRegistry::empty();
        let empty_lfs = crate::lfs::LfsStore::empty();
        let ctx = crate::workspace::ReadCtx {
            store,
            submodules: &empty_sub,
            lfs: &empty_lfs,
        };
        for (base_dir, blob_oid) in store.gitignore_files(&view.root)?.iter() {
            let rel = if base_dir.is_empty() {
                ".gitignore".to_string()
            } else {
                format!("{base_dir}/.gitignore")
            };
            match view.find_shallow(&ctx, rel.as_bytes())? {
                None => continue, // Deleted/whited out (or ancestor dir removed).
                Some(Found::Upper { dir: false, .. }) => {
                    if let Some(up) = upper_dir {
                        if let Some(text) = read_ignore_file(&up.join(&rel), true)? {
                            by_dir.insert(base_dir.clone(), text);
                        }
                    }
                }
                Some(Found::Lower(_)) => {
                    by_dir.insert(base_dir.clone(), read_ignore_blob(store, blob_oid, &rel)?);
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
                if let Some(text) = read_ignore_file(&up.join(&rel), true)? {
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
        let mut ig = Self::standard(store)?;
        let mut by_dir: BTreeMap<String, String> = BTreeMap::new();
        for (base_dir, blob_oid) in store.gitignore_files(root_tree)?.iter() {
            let rel = if base_dir.is_empty() {
                ".gitignore".to_string()
            } else {
                format!("{base_dir}/.gitignore")
            };
            if let Some(up) = upper_dir {
                let path = up.join(&rel);
                if path.try_exists()? {
                    if let Some(text) = read_ignore_file(&path, true)? {
                        by_dir.insert(base_dir.clone(), text);
                    }
                    continue;
                }
            }
            by_dir.insert(base_dir.clone(), read_ignore_blob(store, blob_oid, &rel)?);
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
        let source = if base_dir.is_empty() {
            ".gitignore".to_owned()
        } else {
            format!("{base_dir}/.gitignore")
        };
        self.add_source(base_dir, &source, text);
    }

    fn add_source(&mut self, base_dir: &str, source: &str, text: &str) {
        let source: Arc<str> = source.into();
        let base = base_dir.trim_matches('/');
        // Git skips a UTF-8 BOM only at the start of an exclude file.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for (index, raw_line) in text.lines().enumerate() {
            let line = trim_unescaped_trailing_spaces(raw_line.trim_end_matches('\r'));
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            self.add_pattern(base, source.clone(), index + 1, line);
        }
    }

    pub(crate) fn clear_patterns(&mut self) {
        self.rules.clear();
    }

    // A command-line -e value is one pattern. File syntax for comments,
    // trailing spaces and line endings does not apply to argv.
    pub(crate) fn add_exclude(&mut self, pattern: &str) {
        self.add_pattern("", "command line".into(), 1, pattern);
    }

    fn add_pattern(&mut self, base: &str, source: Arc<str>, number: usize, line: &str) {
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
            return;
        }
        let has_slash = rest.contains('/');
        self.rules.push(Rule {
            source,
            line: number,
            base: base.to_owned(),
            negated,
            dir_only,
            anchored,
            has_slash,
            pattern: rest.to_string(),
        });
    }

    /// Returns whether `rel_path` (slash-separated, no leading slash) is ignored.
    /// Also checks ancestor directories: if an ancestor dir is ignored, everything beneath it is ignored.
    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        self.matched_rule(rel_path, is_dir).is_some_and(|rule| !rule.negated)
    }

    /// A negated leaf is reported by check-ignore -v. A negated parent
    /// allows descent but is not itself a match for the child.
    pub(crate) fn matched_rule(&self, rel_path: &str, is_dir: bool) -> Option<&Rule> {
        let path = rel_path.trim_matches('/');
        if self.rules.is_empty() || path.is_empty() {
            return None;
        }
        for (slash, _) in path.match_indices('/') {
            if let Some(rule) = self.match_single(&path[..slash], true).filter(|rule| !rule.negated) {
                return Some(rule);
            }
        }
        self.match_single(path, is_dir)
    }

    fn match_single(&self, path: &str, is_dir: bool) -> Option<&Rule> {
        for rule in self.rules.iter().rev() {
            if rule.dir_only && !is_dir {
                continue;
            }
            let rel = if rule.base.is_empty() {
                path
            } else if path
                .get(..rule.base.len())
                .is_some_and(|base| base == rule.base || (self.ignore_case && base.eq_ignore_ascii_case(&rule.base)))
                && path.as_bytes().get(rule.base.len()) == Some(&b'/')
            {
                &path[rule.base.len() + 1..]
            } else {
                continue;
            };
            let hit = if rule.anchored || rule.has_slash {
                glob_match(&rule.pattern, rel, self.ignore_case)
            } else {
                let basename = rel.rsplit('/').next().unwrap_or(rel);
                glob_match(&rule.pattern, basename, self.ignore_case)
            };
            if hit {
                return Some(rule);
            }
        }
        None
    }
}

fn trim_unescaped_trailing_spaces(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        // Count preceding backslashes; an odd count means this space is escaped (`\ `).
        let mut bs = 0usize;
        let mut i = end - 1;
        while i > 0 && bytes[i - 1] == b'\\' {
            bs += 1;
            i -= 1;
        }
        if bs % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &s[..end]
}

#[derive(Debug)]
enum GlobTok<'a> {
    /// `**/` at the start of a path segment: matches zero or more whole directory components.
    StarStarSlash,
    /// `/**` at the end of the pattern: matches `/` followed by anything.
    SlashStarStarEnd,
    /// Standalone `**` at the start of a path segment and end of pattern: matches anything.
    StarStarEnd,
    /// `*`: matches zero or more non-`/` bytes.
    Star,
    /// `?`: matches one non-`/` byte.
    Question,
    /// `[...]`: character class matching one non-`/` byte.
    Class(&'a [u8]),
    /// Literal byte (including backslash-escaped characters).
    Lit(u8),
}

fn tokenize_glob(pat: &[u8]) -> Vec<GlobTok<'_>> {
    let mut toks = Vec::with_capacity(pat.len());
    let mut i = 0usize;
    let mut at_seg_start = true;
    while i < pat.len() {
        let rem = &pat[i..];
        if at_seg_start && rem.starts_with(b"**/") {
            if !matches!(toks.last(), Some(GlobTok::StarStarSlash)) {
                toks.push(GlobTok::StarStarSlash);
            }
            i += 3;
            at_seg_start = true;
            continue;
        }
        if at_seg_start && rem == b"**" {
            toks.push(GlobTok::StarStarEnd);
            break;
        }
        if rem == b"/**" {
            toks.push(GlobTok::SlashStarStarEnd);
            break;
        }
        match pat[i] {
            b'\\' if i + 1 < pat.len() => {
                let b = pat[i + 1];
                toks.push(GlobTok::Lit(b));
                at_seg_start = b == b'/';
                i += 2;
            }
            b'*' => {
                // Collapse consecutive `*` (including non-slash-bounded `**` like `foo**bar`) into one `*`.
                while i < pat.len() && pat[i] == b'*' {
                    i += 1;
                }
                if !matches!(toks.last(), Some(GlobTok::Star)) {
                    toks.push(GlobTok::Star);
                }
                at_seg_start = false;
            }
            b'?' => {
                toks.push(GlobTok::Question);
                i += 1;
                at_seg_start = false;
            }
            b'[' => {
                // Find closing `]`, honoring leading `[!`/`[^` and escaped bytes.
                let mut j = i + 1;
                if matches!(pat.get(j), Some(b'!' | b'^')) {
                    j += 1;
                }
                if j < pat.len() && pat[j] == b']' {
                    j += 1;
                }
                let mut closed = None;
                while j < pat.len() {
                    if pat[j] == b'\\' && j + 1 < pat.len() {
                        j += 2;
                        continue;
                    }
                    // A POSIX class has its own closing bracket inside the set.
                    if pat[j..].starts_with(b"[:") {
                        if let Some(end) = pat[j + 2..].iter().position(|b| *b == b']') {
                            if end > 0 && pat[j + 1 + end] == b':' {
                                j += end + 3;
                                continue;
                            }
                        }
                    }
                    if pat[j] == b']' {
                        closed = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(end) = closed {
                    toks.push(GlobTok::Class(&pat[i..=end]));
                    i = end + 1;
                } else {
                    toks.push(GlobTok::Lit(b'['));
                    i += 1;
                }
                at_seg_start = false;
            }
            b => {
                toks.push(GlobTok::Lit(b));
                at_seg_start = b == b'/';
                i += 1;
            }
        }
    }
    toks
}

/// Glob matcher supporting `*`, `?`, `[abc]`/`[!abc]`, `\x` escapes, and directory-bounded `**`.
/// Runs in strict O(|pattern| * |text|) worst-case time (no exponential backtracking).
fn glob_match(pattern: &str, text: &str, ignore_case: bool) -> bool {
    use gix::glob::wildmatch::Mode;
    let (pat, txt) = (pattern.as_bytes(), text.as_bytes());
    let mut mode = Mode::NO_MATCH_SLASH_LITERAL;
    if ignore_case {
        mode |= Mode::IGNORE_CASE;
    }
    let toks = tokenize_glob(pat);
    let n = txt.len();
    let mut dp = vec![false; n + 1];
    let mut next = vec![false; n + 1];
    dp[0] = true;

    for tok in &toks {
        next.fill(false);
        let mut any = false;
        match tok {
            GlobTok::StarStarSlash => {
                // Zero or more full directory components: from any reachable `t`,
                // stay at `t` (0 dirs) or jump to any `k > t` right after a `/`.
                let mut active = false;
                for t in 0..=n {
                    if dp[t] {
                        active = true;
                        next[t] = true;
                        any = true;
                    } else if active && t > 0 && txt[t - 1] == b'/' {
                        next[t] = true;
                        any = true;
                    }
                }
            }
            GlobTok::SlashStarStarEnd => {
                for t in 0..n {
                    if dp[t] && txt[t] == b'/' {
                        next[n] = true;
                        any = true;
                        break;
                    }
                }
            }
            GlobTok::StarStarEnd => {
                if dp.iter().any(|&v| v) {
                    next[n] = true;
                    any = true;
                }
            }
            GlobTok::Star => {
                let mut active = false;
                for t in 0..=n {
                    if dp[t] {
                        active = true;
                    }
                    if active {
                        next[t] = true;
                        any = true;
                    }
                    if t < n && txt[t] == b'/' {
                        active = false;
                    }
                }
            }
            GlobTok::Question => {
                for t in 0..n {
                    if dp[t] && txt[t] != b'/' {
                        next[t + 1] = true;
                        any = true;
                    }
                }
            }
            GlobTok::Class(spec) => {
                // Use Git wildmatch for one bracket expression only. Keep the
                // bounded DP above for stars rather than backtracking.
                for t in 0..n {
                    if dp[t] && gix::glob::wildmatch((*spec).into(), (&txt[t..=t]).into(), mode) {
                        next[t + 1] = true;
                        any = true;
                    }
                }
            }
            GlobTok::Lit(b) => {
                for t in 0..n {
                    if dp[t] && (txt[t] == *b || (ignore_case && txt[t].eq_ignore_ascii_case(b))) {
                        next[t + 1] = true;
                        any = true;
                    }
                }
            }
        }
        if !any {
            return false;
        }
        std::mem::swap(&mut dp, &mut next);
    }
    dp[n]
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
        assert!(ig.is_ignored("tmp/x.log", false));
        assert!(!ig.is_ignored("a/mytmp/x.log", false));
        assert!(ig.is_ignored("root_only", false));
        assert!(!ig.is_ignored("sub/root_only", false));

        // Unescaped trailing spaces are stripped; escaped trailing space and leading \# are literal.
        let ig2 = IgnoreRules::from_root_text("trimmed   \nkeep_space\\ \n\\#hashfile\n");
        assert!(ig2.is_ignored("trimmed", false));
        assert!(!ig2.is_ignored("trimmed   ", false));
        assert!(ig2.is_ignored("keep_space ", false));
        assert!(ig2.is_ignored("#hashfile", false));

        // Pathological multi-wildcard pattern must finish in linear/polynomial time (no backtracking blowup).
        let started = std::time::Instant::now();
        let pathological_pat = "a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b";
        let pathological_txt = "a".repeat(80);
        assert!(!glob_match(pathological_pat, &pathological_txt, false));
        assert!(started.elapsed().as_millis() < 200);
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
