//! Tier-2 lightweight `git` compatibility shim.
//!
//! Placed ahead of `/usr/bin/git` on `PATH` (via symlink `git -> giv`):
//! 1. If cwd (or `-C <dir>`) is NOT inside a giv workspace, OR has a closer real `.git` directory
//!    (e.g. a unit test ran `git init` in a temp or subdir): immediately `execvp`s real `/usr/bin/git`.
//! 2. Inside a giv workspace: answers read-only commands (`rev-parse`, `status`, `diff`, `ls-files`,
//!    `log`, `show`, `cat-file`, `ls-tree`, `merge-base`, `rev-list`, `check-ignore`, `symbolic-ref`,
//!    `branch`, `show-ref`, `for-each-ref`, `tag`, `describe`, `blame`, `config`, `archive`,
//!    `count-objects`, `grep`) in milliseconds over the `givd` Unix socket.
//! 3. In agent workspaces (`marker.human == false` and `GIV_GIT_SHIM_MODE != "human"`):
//!    blocks mutating `git` commands with exit code 2 and actionable `giv` guidance.
//! 4. In human workspaces (`marker.human == true` or `GIV_GIT_SHIM_MODE=human`):
//!    translates daily mutating commands (`add`, `commit`, `switch`, `checkout`, `restore`, `reset`,
//!    `branch`, `tag`, `stash`, `cherry-pick`, `merge`, `push`, `pull`, `fetch`, `mv`, `rm`) into
//!    `givd` RPC calls automatically.

mod objects;
mod read;
mod write;

pub use write::edit_commit_message;

use crate::daemon::rpc_call;
use serde::Deserialize;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct WorkspaceMarker {
    pub socket: String,
    pub workspace: String,
    pub repo: String,
    pub mount: String,
    pub readonly: bool,
    #[serde(default)]
    pub human: bool,
    #[serde(default)]
    pub token: Option<String>,
}

/// Locates the real `/usr/bin/git` binary (skipping ourselves and any `PATH` wrapper preceding us
/// to prevent infinite exec loops when tests prepend a fake `git` wrapper that delegates to us).
pub fn find_real_git() -> PathBuf {
    let self_exe = env::current_exe().ok().and_then(|p| fs::canonicalize(p).ok());
    let is_self = |p: &Path| -> bool {
        match (&self_exe, fs::canonicalize(p)) {
            (Some(me), Ok(c_real)) => me == &c_real,
            _ => false,
        }
    };
    if let Ok(explicit) = env::var("GIV_REAL_GIT") {
        if !explicit.is_empty() {
            let p = PathBuf::from(explicit);
            if p.is_file() && !is_self(&p) {
                return p;
            }
        }
    }
    let git_bin = if cfg!(windows) { "git.exe" } else { "git" };
    if let Ok(path_var) = env::var("PATH") {
        let mut first_non_self: Option<PathBuf> = None;
        let mut saw_self = false;
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(git_bin);
            if !cand.is_file() {
                continue;
            }
            if is_self(&cand) {
                saw_self = true;
                continue;
            }
            if saw_self {
                return cand;
            }
            if first_non_self.is_none() {
                first_non_self = Some(cand);
            }
        }
        if !saw_self {
            if let Some(cand) = first_non_self {
                return cand;
            }
        }
    }
    PathBuf::from(if cfg!(windows) { "git.exe" } else { "/usr/bin/git" })
}

/// Detects the user's configured Git identity (`Name <email>`) from env vars or global `~/.gitconfig`.
pub fn detect_git_author() -> String {
    let env_name = env::var("GIT_AUTHOR_NAME").ok().filter(|s| !s.trim().is_empty());
    let env_email = env::var("GIT_AUTHOR_EMAIL").ok().filter(|s| !s.trim().is_empty());
    let real_git = find_real_git();
    let name = env_name
        .or_else(|| {
            Command::new(&real_git)
                .args(["config", "--global", "--get", "user.name"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| env::var("USER").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "giv-user".into());
    let email = env_email
        .or_else(|| {
            Command::new(&real_git)
                .args(["config", "--global", "--get", "user.email"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| format!("{name}@giv.local"));
    format!("{name} <{email}>")
}

/// Discovers whether `start_dir` belongs to a giv workspace (returns `Some((ws_root, marker))`),
/// or hits a closer independent real `.git` directory first (returns `None` -> passthrough!).
pub fn discover_giv_workspace(start_dir: &Path) -> Option<(PathBuf, WorkspaceMarker)> {
    let mut cur = fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    loop {
        if cur.join(".git").exists() {
            return None;
        }
        let marker_path = cur.join(".giv-ws");
        if let Ok(bytes) = fs::read(&marker_path) {
            if let Ok(marker) = serde_json::from_slice::<WorkspaceMarker>(&bytes) {
                return Some((cur, marker));
            }
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn passthrough_real_git(args: &[String]) -> ! {
    let real = find_real_git();
    let mut cmd = Command::new(&real);
    cmd.args(args);
    match crate::sys::exec_or_run(&mut cmd) {
        Ok(code) => exit(code),
        Err(err) => {
            eprintln!("giv-git-shim: failed to exec {}: {err}", real.display());
            exit(127);
        }
    }
}

/// Parses leading Git global flags. Options that can change the answer and have no shim implementation are returned
/// as unsupported rather than silently removed; outside a Giv workspace the original command still passes through.
fn parse_global_flags(args: &[String]) -> (PathBuf, usize, bool, Option<String>) {
    let mut cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let mut explicit_git_dir = env::var_os("GIT_DIR").is_some();
    let mut unsupported = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-C" => {
                if let Some(dir) = args.get(i + 1) {
                    let p = Path::new(dir);
                    cwd = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
                    i += 2;
                    continue;
                }
                break;
            }
            "-c" | "--config-env" => {
                unsupported.get_or_insert_with(|| a.to_string());
                i += 2;
                continue;
            }
            "--git-dir" => {
                explicit_git_dir = true;
                i += 2;
                continue;
            }
            "--work-tree" | "--namespace" | "--super-prefix" => {
                unsupported.get_or_insert_with(|| a.to_string());
                i += 2;
                continue;
            }
            "--no-pager" | "-p" | "--paginate" | "-P" | "--no-optional-locks" | "--no-replace-objects" => {
                i += 1;
                continue;
            }
            "--literal-pathspecs" | "--glob-pathspecs" | "--noglob-pathspecs" | "--icase-pathspecs" => {
                unsupported.get_or_insert_with(|| a.to_string());
                i += 1;
                continue;
            }
            _ if a.starts_with("--git-dir=") => {
                explicit_git_dir = true;
                i += 1;
                continue;
            }
            _ if a.starts_with("--work-tree=") => {
                unsupported.get_or_insert_with(|| a.split_once('=').map_or(a, |(name, _)| name).to_string());
                i += 1;
                continue;
            }
            _ if a.starts_with("-C") => {
                if let Some(dir) = a.strip_prefix("-C") {
                    if !dir.is_empty() {
                        let p = Path::new(dir);
                        cwd = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
                    }
                }
                i += 1;
                continue;
            }
            _ => break,
        }
    }
    (cwd, i, explicit_git_dir, unsupported)
}

pub fn run_git_shim(args: &[String]) -> ! {
    if args.len() == 1 && (args[0] == "--version" || args[0] == "-v") {
        println!("git version 2.43.0 (giv-shim)");
        exit(0);
    }

    let (eff_cwd, idx, explicit_git_dir, unsupported_global) = parse_global_flags(args);
    if explicit_git_dir {
        passthrough_real_git(args);
    }

    let Some((ws_root, marker)) = discover_giv_workspace(&eff_cwd) else {
        passthrough_real_git(args);
    };
    if let Some(option) = unsupported_global {
        eprintln!("giv-git-shim: global option `{option}` is not supported in a giv workspace");
        exit(2);
    }

    let sub = args.get(idx).map(String::as_str).unwrap_or("");
    let rest = if idx < args.len() { &args[idx + 1..] } else { &[] };

    // Special case: `git init` inside any subdir (e.g. test fixtures in build/ or .scratch/)
    // passes through to real git; only `git init` directly on the giv workspace root is blocked.
    if sub == "init" {
        let mut target_arg: Option<&str> = None;
        let mut j = 0;
        let mut after_dd = false;
        while j < rest.len() {
            let a = rest[j].as_str();
            if after_dd {
                target_arg = Some(a);
                break;
            }
            match a {
                "--" => after_dd = true,
                "-b" | "--initial-branch" | "--template" | "--separate-git-dir" | "--shared"
                | "--object-format" | "--ref-format" => {
                    j += 1;
                }
                _ if a.starts_with('-') => {}
                _ => {
                    target_arg = Some(a);
                    break;
                }
            }
            j += 1;
        }
        let target_path = match target_arg {
            Some(t) if Path::new(t).is_absolute() => PathBuf::from(t),
            Some(t) => eff_cwd.join(t),
            None => eff_cwd.clone(),
        };
        let canon = fs::canonicalize(&target_path).unwrap_or(target_path);
        if canon != ws_root {
            passthrough_real_git(args);
        }
        block_write(
            "init",
            "a giv workspace is already managed by givd; do not create a .git repo at workspace root",
        );
    }

    // Special case: `git clone` targeting any path outside the giv workspace (or a nested subdir)
    // passes through to real git; only cloning directly onto `ws_root` itself is blocked.
    if sub == "clone" {
        let target_path = extract_clone_target(&eff_cwd, rest);
        let canon = fs::canonicalize(&target_path).unwrap_or(target_path);
        if canon != ws_root {
            passthrough_real_git(args);
        }
        block_write(
            "clone",
            "a giv workspace is already managed by givd; do not clone directly into workspace root",
        );
    }

    let rel_prefix = fs::canonicalize(&eff_cwd)
        .ok()
        .and_then(|c| c.strip_prefix(&ws_root).ok().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_default();

    let allow_writes =
        !marker.readonly && (marker.human || env::var("GIV_GIT_SHIM_MODE").as_deref() == Ok("human"));

    // Older daemons silently ignore new write options. Check before any local
    // filesystem change, not after the mutating RPC has already run.
    if allow_writes
        && matches!(
            sub,
            "add" | "commit" | "clean" | "stash" | "mv" | "rm" | "merge" | "cherry-pick" | "rebase" | "revert" | "pull"
        )
    {
        match call(&marker, serde_json::json!({ "op": "git_write_version" })) {
            Ok(reply) if reply["version"] == 1 => {}
            Ok(_) => block_write(sub, "upgrade givd together with the shim"),
            Err(e) => {
                eprintln!("fatal: cannot verify Git write support, upgrade givd together with the shim: {e}");
                exit(128);
            }
        }
    }

    let code = match sub {
        // Read-only commands (always enabled for both agents and humans)
        "rev-parse" => read::handle_rev_parse(&ws_root, &rel_prefix, &marker, rest),
        "status" => read::handle_status(&marker, &rel_prefix, rest),
        "diff-files" | "diff-index" => {
            let opts = rest.split(|s| s == "--").next().unwrap_or_default();
            let revs = opts.iter().filter(|s| !s.starts_with('-')).count();
            if !opts.iter().any(|a| a == "--quiet")
                || revs != usize::from(sub == "diff-index")
                || opts
                    .iter()
                    .any(|a| a.starts_with('-') && a != "--quiet" && !(sub == "diff-index" && a == "--cached"))
            {
                eprintln!("giv-git-shim: only quiet {sub} checks are supported");
                exit(2);
            }
            read::handle_diff(&marker, &rel_prefix, rest)
        }
        "diff" => read::handle_diff(&marker, &rel_prefix, rest),
        "ls-files" => read::handle_ls_files(&marker, &rel_prefix, rest),
        "log" => read::handle_log(&marker, &rel_prefix, rest),
        "show" => read::handle_show(&marker, &rel_prefix, rest),
        "cat-file" => read::handle_cat_file(&marker, &rel_prefix, rest),
        "ls-tree" => read::handle_ls_tree(&marker, &rel_prefix, rest),
        "merge-base" => read::handle_merge_base(&marker, rest),
        "rev-list" => read::handle_rev_list(&marker, rest),
        "check-ignore" => read::handle_check_ignore(&ws_root, &marker, &rel_prefix, rest),
        "symbolic-ref" => read::handle_symbolic_ref(&marker, rest),
        "branch" => read::handle_branch(&marker, rest, allow_writes),
        "show-ref" => read::handle_show_ref(&marker, rest),
        "for-each-ref" => read::handle_for_each_ref(&marker, rest),
        "tag" => read::handle_tag(&marker, rest, allow_writes),
        "describe" => read::handle_describe(&marker, rest),
        "blame" => read::handle_blame(&marker, &rel_prefix, rest),
        "config" => read::handle_config(rest, allow_writes),
        "archive" => read::handle_archive(&marker, rest),
        "count-objects" => read::handle_count_objects(&marker, rest),
        "grep" => read::handle_grep(&ws_root, &rel_prefix, &marker, rest),
        "remote" => read::handle_remote(&marker, rest),
        "reflog" => read::handle_reflog(&marker, rest),
        "shortlog" => read::handle_shortlog(&marker, rest),
        "diff-tree" => read::handle_diff_tree(&marker, &rel_prefix, rest),
        "ls-remote" => read::handle_ls_remote(&marker, rest, args),

        // Mutating commands: translated in human workspaces, strictly blocked (exit 2) in agent workspaces!
        "add" if allow_writes => write::handle_add(&marker, &rel_prefix, rest),
        "commit" if allow_writes => write::handle_commit(&marker, &rel_prefix, rest),
        "switch" if allow_writes => write::handle_switch(&marker, rest),
        "checkout" if allow_writes => write::handle_checkout(&marker, &rel_prefix, rest),
        "restore" if allow_writes => write::handle_restore(&marker, &rel_prefix, rest),
        "reset" if allow_writes => write::handle_reset(&marker, &rel_prefix, rest),
        "stash" if allow_writes => write::handle_stash(&marker, &rel_prefix, rest),
        "cherry-pick" if allow_writes => write::handle_cherry_pick(&marker, rest),
        "merge" if allow_writes => write::handle_merge(&marker, rest),
        "rebase" if allow_writes => write::handle_rebase(&marker, rest),
        "revert" if allow_writes => write::handle_revert(&marker, rest),
        "clean" if allow_writes => write::handle_clean(&marker, &rel_prefix, rest),
        "push" if allow_writes => write::handle_push(&marker, rest),
        "pull" if allow_writes => write::handle_pull(&marker, rest),
        "fetch" if allow_writes => write::handle_fetch(&marker, rest),
        "mv" if allow_writes => write::handle_mv(&ws_root, &rel_prefix, &marker, rest),
        "rm" if allow_writes => write::handle_rm(&ws_root, &rel_prefix, &marker, rest),

        "add" => block_write(
            "add",
            "giv tracks edits automatically via FUSE; use `giv status`, `giv snap`, or `giv commit -m \"...\"`",
        ),
        "commit" => block_write(
            "commit",
            "use `giv commit -m \"...\"` (or harness submit_work) so changes get a stable ChangeId and 0 loose objects",
        ),
        "checkout" | "switch" => block_write(sub, "workspace synchronization is managed by the workflow"),
        "restore" => block_write("restore", "use `giv restore` in a human workspace"),
        "reset" => block_write("reset", "ask the workflow to reset this workspace"),
        "rebase" | "cherry-pick" | "merge" | "revert" => {
            block_write(sub, "submit via the workflow for rebase and landing")
        }
        "push" | "pull" | "fetch" => block_write(
            sub,
            "Git sync is managed by givd (`giv import-git` / `giv export-git`); workers do not push directly",
        ),
        "worktree" | "gc" | "prune" | "repack" | "stash" | "clean" | "update-ref" | "mv" | "rm" => block_write(
            sub,
            "shared .git is isolated by givd; use normal file ops (`mv`/`rm`) and `giv` commands instead",
        ),
        "" => {
            eprintln!(
                "giv-git-shim: inside giv workspace `{}` (use `giv --help` for VCS commands)",
                marker.workspace
            );
            1
        }
        other => {
            eprintln!(
                "giv-git-shim: unsupported git subcommand `{other}` inside giv workspace `{}`. Use `giv` commands or run outside the workspace.",
                marker.workspace
            );
            2
        }
    };
    exit(code);
}

pub(super) fn block_write(sub: &str, hint: &str) -> ! {
    eprintln!("giv: mutating command `git {sub}` is disabled in a giv workspace (shared .git is isolated).\n  hint: {hint}");
    exit(2);
}

pub(super) fn call(marker: &WorkspaceMarker, req: Value) -> Result<Value, String> {
    call_io(marker, req).map_err(|e| e.to_string())
}

pub(super) fn call_io(marker: &WorkspaceMarker, mut req: Value) -> std::io::Result<Value> {
    if let Some(ref tok) = marker.token {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("token".into(), Value::String(tok.clone()));
        }
    }
    let answer = rpc_call(Path::new(&marker.socket), &req)?;
    if req["git_paths"] == true && answer["git_query_version"] != 2 {
        return Err(std::io::Error::other(
            "givd lacks Git query support. Upgrade the daemon together with the shim",
        ));
    }
    Ok(answer)
}

pub(super) fn strip_pathspec_magic(p: &str) -> &str {
    if let Some(rest) = p.strip_prefix(":(") {
        if let Some((_, tail)) = rest.split_once(')') {
            return tail;
        }
    }
    p.strip_prefix(":/").unwrap_or(p)
}

pub(super) fn qualify_path(prefix: &str, p: &str) -> String {
    let is_top = p.starts_with(":/") || p.starts_with(":(top");
    let p = strip_pathspec_magic(p).trim_start_matches("./");
    if is_top || prefix.is_empty() || p == "." || p.is_empty() {
        if p == "." {
            prefix.to_string()
        } else {
            p.to_string()
        }
    } else {
        format!("{prefix}/{p}")
    }
}

pub(super) fn read_repo_config(marker: &WorkspaceMarker) -> Option<Value> {
    let text = fs::read_to_string(Path::new(&marker.repo).join("config.json")).ok()?;
    serde_json::from_str::<Value>(&text).ok()
}

pub(super) fn resolve_git_common_dir(marker: &WorkspaceMarker) -> String {
    if let Some(v) = read_repo_config(marker) {
        if let Some(base) = v.get("base_git_dir").and_then(Value::as_str) {
            let p = Path::new(base);
            let dotgit = p.join(".git");
            if dotgit.is_dir() {
                return dotgit.to_string_lossy().into_owned();
            }
            if p.exists() {
                return base.to_string();
            }
        }
    }
    marker.repo.clone()
}

/// Resolves the target directory of `git clone [opts] <repo> [<dir>]` relative to `eff_cwd`.
fn extract_clone_target(eff_cwd: &Path, rest: &[String]) -> PathBuf {
    const VALUE_FLAGS: &[&str] = &[
        "-o",
        "--origin",
        "-b",
        "--branch",
        "-u",
        "--upload-pack",
        "--template",
        "--reference",
        "--reference-if-able",
        "--separate-git-dir",
        "--depth",
        "--shallow-since",
        "--shallow-exclude",
        "-c",
        "--config",
        "--server-option",
        "-j",
        "--jobs",
        "--filter",
        "--bundle-uri",
        "--revision",
    ];
    let mut positionals: Vec<&str> = Vec::new();
    let mut j = 0;
    let mut after_dd = false;
    while j < rest.len() {
        let a = rest[j].as_str();
        if after_dd {
            positionals.push(a);
            j += 1;
            continue;
        }
        if a == "--" {
            after_dd = true;
            j += 1;
            continue;
        }
        if VALUE_FLAGS.contains(&a) {
            j += 2;
            continue;
        }
        if a.starts_with('-') {
            j += 1;
            continue;
        }
        positionals.push(a);
        j += 1;
    }
    if let Some(dir) = positionals.get(1) {
        let p = Path::new(dir);
        return if p.is_absolute() {
            p.to_path_buf()
        } else {
            eff_cwd.join(p)
        };
    }
    if let Some(repo) = positionals.first() {
        let trimmed = repo.trim_end_matches('/');
        let base = trimmed
            .rsplit(|c| c == '/' || c == ':')
            .next()
            .unwrap_or(trimmed);
        let name = base.strip_suffix(".git").unwrap_or(base);
        if !name.is_empty() && name != "." && name != ".." {
            return eff_cwd.join(name);
        }
    }
    eff_cwd.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_clone_target_handles_explicit_implicit_and_root_paths() {
        let ws = Path::new("/mnt/repo/main");
        assert_eq!(
            extract_clone_target(
                ws,
                &["-b".into(), "dev".into(), "https://example.com/foo.git".into(), "/tmp/out".into()]
            ),
            PathBuf::from("/tmp/out")
        );
        assert_eq!(
            extract_clone_target(ws, &["--depth".into(), "1".into(), "git@host:org/bar.git".into()]),
            PathBuf::from("/mnt/repo/main/bar")
        );
        assert_eq!(
            extract_clone_target(ws, &["/tmp/bare.git".into(), ".".into()]),
            PathBuf::from("/mnt/repo/main/.")
        );
    }

    #[test]
    fn global_flags_keep_semantics_that_the_shim_cannot_implement() {
        let args: Vec<String> = ["-c", "core.ignorecase=true", "--literal-pathspecs", "status"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let (_, command, explicit, unsupported) = parse_global_flags(&args);
        assert_eq!(command, 3);
        assert!(!explicit);
        assert_eq!(unsupported.as_deref(), Some("-c"));

        let safe: Vec<String> = ["--no-pager", "-C/tmp", "status"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let (cwd, command, _, unsupported) = parse_global_flags(&safe);
        assert_eq!(command, 2);
        assert_eq!(cwd, PathBuf::from("/tmp"));
        assert_eq!(unsupported, None);
    }
}
