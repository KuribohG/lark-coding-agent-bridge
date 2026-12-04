//! Tier-2 lightweight `git` compatibility shim.
//!
//! Placed ahead of `/usr/bin/git` on worker `PATH` (via symlink `git -> giv`):
//! 1. If cwd (or `-C <dir>`) is NOT inside a giv workspace, OR has a closer real `.git` directory
//!    (e.g. a unit test ran `git init` in a temp or subdir): immediately `execvp`s real `/usr/bin/git`.
//! 2. Inside a giv workspace: answers read-only commands (`rev-parse`, `status`, `diff`, `ls-files`,
//!    `log`, `show`, `cat-file`, `ls-tree`, `merge-base`, `rev-list`, `check-ignore`, `symbolic-ref`,
//!    `branch`, `show-ref`, read-only `config`) in milliseconds over the `givd` Unix socket.
//! 3. Blocks mutating `git` commands (`config <k> <v>`, `checkout`, `reset`, `rebase`, `commit`,
//!    `push`, `worktree`, etc.) with exit code 2 and actionable `giv` guidance.

use crate::daemon::{hex_decode, rpc_call};
use serde::Deserialize;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::process::CommandExt;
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
    if let Ok(path_var) = env::var("PATH") {
        let mut first_non_self: Option<PathBuf> = None;
        let mut saw_self = false;
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("git");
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
    PathBuf::from("/usr/bin/git")
}

/// Discovers whether `start_dir` belongs to a giv workspace (returns `Some((ws_root, marker))`),
/// or hits a closer independent real `.git` directory first (returns `None` -> passthrough!).
pub fn discover_giv_workspace(start_dir: &Path) -> Option<(PathBuf, WorkspaceMarker)> {
    let mut cur = fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    loop {
        if cur.join(".git").exists() {
            // Closer real git repo (e.g. test-created `git init` repo) -> passthrough to real git!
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
    let err = Command::new(&real).args(args).exec();
    eprintln!("giv-git-shim: failed to exec {}: {err}", real.display());
    exit(127);
}

/// Parses leading Git global flags (`-C`, `-c`, `--git-dir`, `--work-tree`, `--no-pager`, etc.)
/// and returns `(effective_cwd, subcmd_index, has_explicit_git_dir)`.
fn parse_global_flags(args: &[String]) -> (PathBuf, usize, bool) {
    let mut cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let mut explicit_git_dir = env::var_os("GIT_DIR").is_some();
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
                i += 2;
                continue;
            }
            "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" => {
                if a == "--git-dir" {
                    explicit_git_dir = true;
                }
                i += 2;
                continue;
            }
            "--no-pager" | "-p" | "--paginate" | "-P" | "--literal-pathspecs" | "--glob-pathspecs"
            | "--noglob-pathspecs" | "--icase-pathspecs" | "--no-optional-locks" | "--no-replace-objects" => {
                i += 1;
                continue;
            }
            _ if a.starts_with("--git-dir=") => {
                explicit_git_dir = true;
                i += 1;
                continue;
            }
            _ if a.starts_with("--work-tree=") || a.starts_with("-C") => {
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
    (cwd, i, explicit_git_dir)
}

pub fn run_git_shim(args: &[String]) -> ! {
    if args.len() == 1 && (args[0] == "--version" || args[0] == "-v") {
        println!("git version 2.43.0 (giv-shim)");
        exit(0);
    }

    let (eff_cwd, idx, explicit_git_dir) = parse_global_flags(args);
    if explicit_git_dir {
        passthrough_real_git(args);
    }

    let Some((ws_root, marker)) = discover_giv_workspace(&eff_cwd) else {
        passthrough_real_git(args);
    };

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
                    j += 1; // skip flag value so `git init -b main` doesn't treat `main` as directory!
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
        block_write("init", "a giv workspace is already managed by givd; do not create a .git repo at workspace root");
    }

    let rel_prefix = fs::canonicalize(&eff_cwd)
        .ok()
        .and_then(|c| c.strip_prefix(&ws_root).ok().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_default();

    let code = match sub {
        "rev-parse" => handle_rev_parse(&ws_root, &rel_prefix, &marker, rest),
        "status" => handle_status(&marker, &rel_prefix, rest),
        "diff" => handle_diff(&marker, &rel_prefix, rest),
        "ls-files" => handle_ls_files(&marker, &rel_prefix, rest),
        "log" => handle_log(&marker, &rel_prefix, rest),
        "show" => handle_show(&marker, rest),
        "cat-file" => handle_cat_file(&marker, rest),
        "ls-tree" => handle_ls_tree(&marker, rest),
        "merge-base" => handle_merge_base(&marker, rest),
        "rev-list" => handle_rev_list(&marker, rest),
        "check-ignore" => handle_check_ignore(&marker, &rel_prefix, rest),
        "symbolic-ref" => handle_symbolic_ref(rest),
        "branch" => handle_branch(&marker, rest),
        "show-ref" => handle_show_ref(&marker),
        "config" => handle_config(rest),
        "archive" => handle_archive(&marker, rest),
        "count-objects" => handle_count_objects(&marker, rest),
        "grep" => handle_grep(&ws_root, &rel_prefix, &marker, rest),
        // Mutating commands cleanly blocked with actionable giv guidance!
        "add" => block_write("add", "giv tracks edits automatically via FUSE; use `giv status`, `giv snap`, or `giv commit -m \"...\"`"),
        "commit" => block_write("commit", "use `giv commit -m \"...\"` (or harness submit_work) so changes get a stable ChangeId and 0 loose objects"),
        "checkout" | "switch" => block_write(sub, "use `giv sync <target>` or create a separate workspace/snapshot via `giv`"),
        "reset" => block_write("reset", "use `giv sync --mode reset <target>`"),
        "rebase" | "cherry-pick" | "merge" => block_write(sub, "use `giv sync` / `giv land` (in-process 3-way merge in givd)"),
        "push" | "pull" | "fetch" => block_write(sub, "GitLab sync is managed by givd (`giv import-git` / `giv export-git`); workers do not push directly"),
        "worktree" | "gc" | "prune" | "repack" | "stash" | "clean" | "update-ref" | "mv" | "rm" => {
            block_write(sub, "shared .git is isolated by givd; use normal file ops (`mv`/`rm`) and `giv` commands instead")
        }
        "" => {
            eprintln!("giv-git-shim: inside giv workspace `{}` (use `giv --help` for VCS commands)", marker.workspace);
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

fn block_write(sub: &str, hint: &str) -> ! {
    eprintln!("giv: mutating command `git {sub}` is disabled in a giv workspace (shared .git is isolated).\n  hint: {hint}");
    exit(2);
}

fn call(marker: &WorkspaceMarker, mut req: Value) -> Result<Value, String> {
    if let Some(ref tok) = marker.token {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("token".into(), Value::String(tok.clone()));
        }
    }
    rpc_call(Path::new(&marker.socket), &req).map_err(|e| e.to_string())
}

fn strip_pathspec_magic(p: &str) -> &str {
    if let Some(rest) = p.strip_prefix(":(") {
        if let Some((_, tail)) = rest.split_once(')') {
            return tail;
        }
    }
    p.strip_prefix(":/").unwrap_or(p)
}

fn qualify_path(prefix: &str, p: &str) -> String {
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

fn resolve_git_common_dir(marker: &WorkspaceMarker) -> String {
    let cfg_path = Path::new(&marker.repo).join("config.json");
    if let Ok(text) = std::fs::read_to_string(&cfg_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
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
    }
    marker.repo.clone()
}

fn handle_rev_parse(ws_root: &Path, rel_prefix: &str, marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut short_len: Option<usize> = None;
    let mut verify = false;
    let mut quiet = false;
    let mut abbrev_ref = false;
    let mut revs = Vec::new();
    let mut outputs = Vec::new();

    for a in args {
        match a.as_str() {
            "--short" => short_len = Some(7),
            _ if a.starts_with("--short=") => {
                let n = a["--short=".len()..].parse::<usize>().unwrap_or(7).clamp(4, 40);
                short_len = Some(n);
            }
            "--verify" => verify = true,
            "-q" | "--quiet" => quiet = true,
            "--abbrev-ref" => abbrev_ref = true,
            "--show-toplevel" => outputs.push(ws_root.to_string_lossy().into_owned()),
            "--show-prefix" => outputs.push(if rel_prefix.is_empty() { String::new() } else { format!("{rel_prefix}/") }),
            "--is-inside-work-tree" => outputs.push("true".into()),
            "--is-bare-repository" => outputs.push("false".into()),
            "--git-dir" | "--absolute-git-dir" => outputs.push(ws_root.join(".giv-ws").to_string_lossy().into_owned()),
            "--git-common-dir" => outputs.push(resolve_git_common_dir(marker)),
            "--path-format=absolute" | "--end-of-options" | "--" => {}
            _ if a.starts_with('-') => {}
            rev => revs.push(rev.to_string()),
        }
    }

    for rev in revs {
        if abbrev_ref && rev == "HEAD" {
            outputs.push("HEAD".into());
            continue;
        }
        match call(
            marker,
            json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": rev }),
        ) {
            Ok(v) => {
                let oid = v["oid"].as_str().unwrap_or("");
                if let Some(n) = short_len {
                    outputs.push(oid[..oid.len().min(n)].to_string());
                } else {
                    outputs.push(oid.to_string());
                }
            }
            Err(e) => {
                if !quiet {
                    eprintln!("fatal: ambiguous argument '{rev}': {e}");
                }
                return if verify { 1 } else { 128 };
            }
        }
    }

    for line in outputs {
        println!("{line}");
    }
    0
}

fn handle_status(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut porcelain = false;
    let mut nul = false;
    let mut include_untracked = true;
    let mut include_ignored = false;
    let mut pathspecs = Vec::new();
    let mut after_dd = false;

    for a in args {
        if after_dd {
            pathspecs.push(qualify_path(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "--porcelain" | "--porcelain=v1" | "-s" | "--short" => porcelain = true,
            "-z" => {
                porcelain = true;
                nul = true;
            }
            "-uno" | "--untracked-files=no" => include_untracked = false,
            "-u" | "-uall" | "-unormal" | "--untracked-files" | "--untracked-files=all"
            | "--untracked-files=normal" => include_untracked = true,
            "--ignored" | "--ignored=matching" => include_ignored = true,
            _ if a.starts_with('-') => {}
            p => pathspecs.push(qualify_path(rel_prefix, p)),
        }
    }

    let resp = match call(
        marker,
        json!({ "op": "ws_status", "name": marker.workspace, "include_ignored": include_ignored }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };

    let entries = resp["entries"].as_array().cloned().unwrap_or_default();
    let filtered: Vec<&Value> = entries
        .iter()
        .filter(|e| {
            let kind = e["kind"].as_str().unwrap_or("");
            if !include_untracked && kind == "untracked" {
                return false;
            }
            let p = e["path"].as_str().unwrap_or("");
            pathspecs.is_empty()
                || pathspecs.iter().any(|ps| {
                    let c = ps.trim_end_matches('/');
                    c.is_empty() || p == c || p.starts_with(&format!("{c}/"))
                })
        })
        .collect();

    if porcelain {
        let mut out = io::stdout().lock();
        for e in filtered {
            let code = if e["ignored"].as_bool() == Some(true) {
                "!!"
            } else {
                match e["kind"].as_str().unwrap_or("") {
                    "modified" => " M",
                    "added" => "A ",
                    "deleted" => " D",
                    "untracked" => "??",
                    _ => "  ",
                }
            };
            let p = e["path"].as_str().unwrap_or("");
            if nul {
                let _ = write!(out, "{code} {p}\0");
            } else {
                let _ = writeln!(out, "{code} {p}");
            }
        }
        return 0;
    }

    let base = resp["base"].as_str().unwrap_or("");
    println!("HEAD detached at {}", &base[..base.len().min(12)]);
    if filtered.is_empty() {
        println!("nothing to commit, working tree clean");
    } else {
        for e in filtered {
            println!("\t{:10} {}", e["kind"].as_str().unwrap_or(""), e["path"].as_str().unwrap_or(""));
        }
    }
    0
}

fn handle_diff(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut mode = "patch";
    let mut nul = false;
    let mut quiet = false;
    let mut exit_code = false;
    let mut cached = false;
    let mut revs = Vec::new();
    let mut paths = Vec::new();
    let mut after_dd = false;
    let mut triple_dot: Option<(String, String)> = None;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            let qp = qualify_path(rel_prefix, a);
            if !qp.is_empty() && qp != "." {
                paths.push(qp);
            }
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "--name-only" => mode = "name_only",
            "--name-status" => mode = "name_status",
            "--stat" => mode = "stat",
            "--numstat" => mode = "numstat",
            "-z" => nul = true,
            "--quiet" => {
                quiet = true;
                exit_code = true;
            }
            "--exit-code" => exit_code = true,
            "--cached" | "--staged" => cached = true,
            "-U" | "--unified" | "--diff-filter" | "--src-prefix" | "--dst-prefix" | "-l" | "-O"
            | "-S" | "-G" | "--output" => {
                i += 1; // skip flag value
            }
            "--no-renames" | "--no-ext-diff" | "--color=never" | "--no-color" => {}
            _ if a.starts_with('-') => {}
            tok => {
                if let Some((a_rev, b_rev)) = tok.split_once("...") {
                    let left = if a_rev.is_empty() { "HEAD".into() } else { a_rev.to_string() };
                    let right = if b_rev.is_empty() { "HEAD".into() } else { b_rev.to_string() };
                    triple_dot = Some((left, right));
                } else if let Some((a_rev, b_rev)) = tok.split_once("..") {
                    revs.push(if a_rev.is_empty() { "HEAD".into() } else { a_rev.to_string() });
                    revs.push(if b_rev.is_empty() { "HEAD".into() } else { b_rev.to_string() });
                } else if paths.is_empty() && revs.len() < 2 {
                    // Disambiguate `<rev>` vs `<path>` when `--` is omitted (e.g. `git diff README.md`).
                    if call(
                        marker,
                        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": tok }),
                    )
                    .is_ok()
                    {
                        revs.push(tok.to_string());
                    } else {
                        let qp = qualify_path(rel_prefix, tok);
                        if !qp.is_empty() && qp != "." {
                            paths.push(qp);
                        }
                    }
                } else {
                    let qp = qualify_path(rel_prefix, tok);
                    if !qp.is_empty() && qp != "." {
                        paths.push(qp);
                    }
                }
            }
        }
        i += 1;
    }

    // giv has no separate staging area: `git diff --cached` with no explicit rev is always empty.
    if cached && revs.is_empty() && triple_dot.is_none() {
        return 0;
    }

    if let Some((left, right)) = triple_dot {
        // `A...B` diffs `merge-base(A, B)` against `B` (exact Git semantics).
        let mb_resp = match call(
            marker,
            json!({ "op": "merge_base", "workspace": marker.workspace, "a": left, "b": right }),
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("fatal: {e}");
                return 128;
            }
        };
        if let Some(mb) = mb_resp["merge_base"].as_str() {
            revs = vec![mb.to_string(), right];
        } else {
            revs = vec![left, right];
        }
    }

    let mut req = json!({
        "op": "diff",
        "workspace": marker.workspace,
        "mode": mode,
        "paths": paths,
    });
    if let Some(a) = revs.first() {
        req["rev_a"] = json!(a);
    }
    if let Some(b) = revs.get(1) {
        req["rev_b"] = json!(b);
    }

    let resp = match call(marker, req) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };

    let changed = resp["changed"].as_bool().unwrap_or(false);
    if !quiet {
        let mut out = io::stdout().lock();
        if nul && (mode == "name_only" || mode == "name_status") {
            if let Some(arr) = resp["entries"].as_array() {
                for e in arr {
                    let p = e["path"].as_str().unwrap_or("");
                    if mode == "name_status" {
                        let s = e["status"].as_str().unwrap_or("M");
                        let _ = write!(out, "{s}\0{p}\0");
                    } else {
                        let _ = write!(out, "{p}\0");
                    }
                }
            }
        } else if let Some(txt) = resp["text"].as_str() {
            let _ = write!(out, "{txt}");
        }
    }
    if exit_code && changed { 1 } else { 0 }
}

fn handle_ls_files(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut nul = false;
    let mut cached = false;
    let mut others = false;
    let mut exclude_std = false;
    let mut modified = false;
    let mut deleted = false;
    let mut full_name = false;
    let mut paths = Vec::new();
    let mut after_dd = false;

    for a in args {
        if after_dd {
            paths.push(qualify_path(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "-z" => nul = true,
            "-c" | "--cached" => cached = true,
            "-o" | "--others" => others = true,
            "--exclude-standard" => exclude_std = true,
            "-m" | "--modified" => modified = true,
            "-d" | "--deleted" => deleted = true,
            "--full-name" => full_name = true,
            _ if a.starts_with('-') && !a.starts_with("--") && a.len() > 2 => {
                for ch in a[1..].chars() {
                    match ch {
                        'z' => nul = true,
                        'c' => cached = true,
                        'o' => others = true,
                        'm' => modified = true,
                        'd' => deleted = true,
                        _ => {}
                    }
                }
            }
            _ if a.starts_with('-') => {}
            p => paths.push(qualify_path(rel_prefix, p)),
        }
    }
    if paths.is_empty() && !rel_prefix.is_empty() {
        paths.push(rel_prefix.to_string());
    }

    let resp = match call(
        marker,
        json!({
            "op": "ls_files",
            "workspace": marker.workspace,
            "cached": cached,
            "others": others,
            "exclude_standard": exclude_std,
            "modified": modified,
            "deleted": deleted,
            "paths": paths,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };

    let mut out = io::stdout().lock();
    if let Some(arr) = resp["files"].as_array() {
        for f in arr {
            let p = f.as_str().unwrap_or("");
            let disp = if !full_name && !rel_prefix.is_empty() {
                p.strip_prefix(&format!("{rel_prefix}/")).unwrap_or(p)
            } else {
                p
            };
            if nul {
                let _ = write!(out, "{disp}\0");
            } else {
                let _ = writeln!(out, "{disp}");
            }
        }
    }
    0
}

fn handle_log(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut limit = 50u64;
    let mut oneline = false;
    let mut format: Option<String> = None;
    let mut diff_filter: Option<String> = None;
    let mut name_only = false;
    let mut name_status = false;
    let mut rev = "HEAD".to_string();
    let mut stop: Option<String> = None;
    let mut paths = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            let qp = qualify_path(rel_prefix, a);
            if !qp.is_empty() && qp != "." {
                paths.push(qp);
            }
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "--oneline" => oneline = true,
            "--name-only" => name_only = true,
            "--name-status" => name_status = true,
            "-n" | "--max-count" => {
                if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                    limit = v;
                    i += 1;
                }
            }
            "--format" | "--pretty" => {
                if let Some(v) = args.get(i + 1) {
                    if v == "oneline" {
                        oneline = true;
                    } else {
                        format = Some(v.strip_prefix("format:").unwrap_or(v).to_string());
                    }
                    i += 1;
                }
            }
            "--diff-filter" => {
                if let Some(v) = args.get(i + 1) {
                    diff_filter = Some(v.clone());
                    i += 1;
                }
            }
            "--since" | "--until" | "--after" | "--before" | "--author" | "--grep" | "--skip" => {
                i += 1;
            }
            _ if a.starts_with("-n") => {
                if let Ok(v) = a[2..].parse() {
                    limit = v;
                }
            }
            _ if a.starts_with('-') && a[1..].bytes().all(|b| b.is_ascii_digit()) && a.len() > 1 => {
                if let Ok(v) = a[1..].parse() {
                    limit = v;
                }
            }
            _ if a.starts_with("--max-count=") => {
                if let Ok(v) = a["--max-count=".len()..].parse() {
                    limit = v;
                }
            }
            _ if a.starts_with("--format=") => format = Some(a["--format=".len()..].to_string()),
            _ if a.starts_with("--pretty=format:") => format = Some(a["--pretty=format:".len()..].to_string()),
            _ if a.starts_with("--pretty=") => {
                let p = &a["--pretty=".len()..];
                if p == "oneline" {
                    oneline = true;
                } else {
                    format = Some(p.to_string());
                }
            }
            _ if a.starts_with("--diff-filter=") => diff_filter = Some(a["--diff-filter=".len()..].to_string()),
            _ if a.starts_with('-') => {}
            tok => {
                if let Some((s, e)) = tok.split_once("..") {
                    if !s.is_empty() {
                        stop = Some(s.to_string());
                    }
                    rev = if e.is_empty() { "HEAD".into() } else { e.to_string() };
                } else if let Some(excluded) = tok.strip_prefix('^') {
                    stop = Some(excluded.to_string());
                } else if paths.is_empty()
                    && call(
                        marker,
                        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": tok }),
                    )
                    .is_ok()
                {
                    rev = tok.to_string();
                } else {
                    let qp = qualify_path(rel_prefix, tok);
                    if !qp.is_empty() && qp != "." {
                        paths.push(qp);
                    }
                }
            }
        }
        i += 1;
    }

    let resp = match call(
        marker,
        json!({
            "op": "log",
            "workspace": marker.workspace,
            "rev": rev,
            "stop": stop,
            "limit": limit,
            "diff_filter": diff_filter,
            "include_files": name_only || name_status,
            "paths": paths,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };

    if let Some(commits) = resp["commits"].as_array() {
        for c in commits {
            let oid = c["oid"].as_str().unwrap_or("");
            let subject = c["subject"].as_str().unwrap_or("");
            let author = c["author"].as_str().unwrap_or("");
            if let Some(fmt) = &format {
                let rendered = format_commit_line(fmt, c);
                println!("{rendered}");
            } else if oneline {
                println!("{} {subject}", &oid[..oid.len().min(7)]);
            } else {
                println!("commit {oid}\nAuthor: {author}\n\n    {subject}\n");
            }
            if name_only || name_status {
                if let Some(files) = c["files"].as_array() {
                    for f in files {
                        if name_status {
                            println!("{}\t{}", f["status"].as_str().unwrap_or("M"), f["path"].as_str().unwrap_or(""));
                        } else {
                            println!("{}", f["path"].as_str().unwrap_or(""));
                        }
                    }
                }
            }
        }
    }
    0
}

fn parse_identity(raw: &str) -> (&str, &str, &str) {
    let (name, rest) = match raw.split_once('<') {
        Some((n, r)) => (n.trim(), r),
        None => (raw.trim(), ""),
    };
    let (email, tail) = match rest.split_once('>') {
        Some((e, t)) => (e.trim(), t.trim()),
        None => ("", ""),
    };
    let ts = tail.split_whitespace().next().unwrap_or("0");
    (name, email, ts)
}

/// Single-pass `%` commit format renderer (immune to format-string injection when subject/message contains `%H`).
fn format_commit_line(fmt: &str, c: &Value) -> String {
    let oid = c["oid"].as_str().unwrap_or("");
    let tree = c["tree"].as_str().unwrap_or("");
    let subject = c["subject"].as_str().unwrap_or("");
    let message = c["message"].as_str().unwrap_or("");
    let body = message
        .split_once("\n\n")
        .map(|(_, b)| b)
        .unwrap_or("");
    let parents: Vec<&str> = c["parents"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (an, ae, at) = parse_identity(c["author"].as_str().unwrap_or(""));
    let (cn, ce, ct) = parse_identity(c["committer"].as_str().unwrap_or(""));

    let mut out = String::with_capacity(fmt.len() + 64);
    let bytes = fmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'%' => {
                    out.push('%');
                    i += 2;
                }
                b'H' => {
                    out.push_str(oid);
                    i += 2;
                }
                b'h' => {
                    out.push_str(&oid[..oid.len().min(7)]);
                    i += 2;
                }
                b'T' => {
                    out.push_str(tree);
                    i += 2;
                }
                b'P' => {
                    out.push_str(&parents.join(" "));
                    i += 2;
                }
                b's' => {
                    out.push_str(subject);
                    i += 2;
                }
                b'B' => {
                    out.push_str(message);
                    i += 2;
                }
                b'b' => {
                    out.push_str(body);
                    i += 2;
                }
                b'n' => {
                    out.push('\n');
                    i += 2;
                }
                b'a' if i + 2 < bytes.len() => match bytes[i + 2] {
                    b'n' => {
                        out.push_str(an);
                        i += 3;
                    }
                    b'e' => {
                        out.push_str(ae);
                        i += 3;
                    }
                    b't' => {
                        out.push_str(at);
                        i += 3;
                    }
                    _ => {
                        out.push('%');
                        i += 1;
                    }
                },
                b'c' if i + 2 < bytes.len() => match bytes[i + 2] {
                    b'n' => {
                        out.push_str(cn);
                        i += 3;
                    }
                    b'e' => {
                        out.push_str(ce);
                        i += 3;
                    }
                    b't' => {
                        out.push_str(ct);
                        i += 3;
                    }
                    _ => {
                        out.push('%');
                        i += 1;
                    }
                },
                _ => {
                    out.push('%');
                    i += 1;
                }
            }
        } else {
            let ch = fmt[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn handle_show(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut format: Option<String> = None;
    let mut name_only = false;
    let mut name_status = false;
    let mut stat = false;
    let mut no_patch = false;
    let mut spec = "HEAD".to_string();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(f) = a.strip_prefix("--format=").or_else(|| a.strip_prefix("--pretty=format:")) {
            format = Some(f.to_string());
        } else if a == "--format" || a == "--pretty" {
            if let Some(v) = args.get(i + 1) {
                format = Some(v.strip_prefix("format:").unwrap_or(v).to_string());
                i += 1;
            }
        } else if a == "--name-only" {
            name_only = true;
        } else if a == "--name-status" {
            name_status = true;
        } else if a == "--stat" {
            stat = true;
        } else if a == "-s" || a == "--no-patch" {
            no_patch = true;
        } else if !a.starts_with('-') {
            spec = a.to_string();
        }
        i += 1;
    }

    if let Some((rev, path)) = spec.split_once(':') {
        let resp = match call(
            marker,
            json!({
                "op": "show_path",
                "workspace": marker.workspace,
                "rev": if rev.is_empty() { "HEAD" } else { rev },
                "path": path,
            }),
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("fatal: {e}");
                return 128;
            }
        };
        let hex = resp["data_hex"].as_str().unwrap_or("");
        if let Ok(bytes) = hex_decode(hex) {
            let _ = io::stdout().write_all(&bytes);
        }
        return 0;
    }

    let mut log_args = vec!["-n".into(), "1".into()];
    if let Some(ref f) = format {
        log_args.push(format!("--format={f}"));
    }
    if name_only {
        log_args.push("--name-only".into());
    }
    if name_status {
        log_args.push("--name-status".into());
    }
    log_args.push(spec.clone());
    let rc = handle_log(marker, "", &log_args);
    if rc != 0 || no_patch || name_only || name_status || format.is_some() {
        return rc;
    }
    // Render the commit patch (or --stat) against its first parent.
    let diff_mode = if stat { "stat" } else { "patch" };
    if let Ok(v) = call(
        marker,
        json!({
            "op": "diff",
            "workspace": marker.workspace,
            "rev_a": format!("{spec}^"),
            "rev_b": spec,
            "mode": diff_mode,
        }),
    ) {
        if let Some(txt) = v["text"].as_str() {
            let _ = io::stdout().write_all(txt.as_bytes());
        }
    }
    0
}

fn handle_cat_file(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut mode = "";
    let mut spec = "";
    for a in args {
        match a.as_str() {
            "-e" | "-t" | "-s" | "-p" => mode = a.as_str(),
            _ if !a.starts_with('-') => spec = a.as_str(),
            _ => {}
        }
    }
    if spec.is_empty() {
        eprintln!("fatal: git cat-file requires an object spec");
        return 128;
    }
    let resp = match call(
        marker,
        json!({
            "op": "cat_file",
            "workspace": marker.workspace,
            "spec": spec,
            "data": mode == "-p",
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            if mode != "-e" {
                eprintln!("fatal: {e}");
            }
            return 1;
        }
    };
    match mode {
        "-e" => 0,
        "-t" => {
            println!("{}", resp["kind"].as_str().unwrap_or(""));
            0
        }
        "-s" => {
            println!("{}", resp["size"].as_u64().unwrap_or(0));
            0
        }
        "-p" => {
            if resp["kind"].as_str() == Some("tree") {
                return handle_ls_tree(marker, &[spec.to_string()]);
            }
            if let Some(h) = resp["data_hex"].as_str() {
                if let Ok(b) = hex_decode(h) {
                    let _ = io::stdout().write_all(&b);
                }
            }
            0
        }
        _ => 1,
    }
}

fn handle_ls_tree(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut recursive = false;
    let mut name_only = false;
    let mut nul = false;
    let mut pos = Vec::new();
    for a in args {
        match a.as_str() {
            "-r" => recursive = true,
            "--name-only" => name_only = true,
            "-z" => nul = true,
            _ if a.starts_with('-') => {}
            v => pos.push(v.to_string()),
        }
    }
    let rev = pos.first().map(String::as_str).unwrap_or("HEAD");
    let path = pos.get(1).map(String::as_str).unwrap_or("");
    let resp = match call(
        marker,
        json!({
            "op": "ls_tree",
            "workspace": marker.workspace,
            "rev": rev,
            "recursive": recursive,
            "path": path,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let mut out = io::stdout().lock();
    if let Some(arr) = resp["entries"].as_array() {
        for e in arr {
            let p = e["path"].as_str().unwrap_or("");
            if name_only {
                if nul {
                    let _ = write!(out, "{p}\0");
                } else {
                    let _ = writeln!(out, "{p}");
                }
            } else {
                let m = e["mode"].as_str().unwrap_or("100644");
                let k = e["kind"].as_str().unwrap_or("blob");
                let o = e["oid"].as_str().unwrap_or("");
                if nul {
                    let _ = write!(out, "{m} {k} {o}\t{p}\0");
                } else {
                    let _ = writeln!(out, "{m} {k} {o}\t{p}");
                }
            }
        }
    }
    0
}

fn handle_merge_base(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut is_anc = false;
    let mut revs = Vec::new();
    for a in args {
        if a == "--is-ancestor" {
            is_anc = true;
        } else if !a.starts_with('-') {
            revs.push(a.clone());
        }
    }
    if revs.len() < 2 {
        eprintln!("fatal: merge-base requires two commits");
        return 128;
    }
    let resp = match call(
        marker,
        json!({
            "op": "merge_base",
            "workspace": marker.workspace,
            "a": revs[0],
            "b": revs[1],
            "is_ancestor": is_anc,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    if is_anc {
        return if resp["is_ancestor"].as_bool() == Some(true) { 0 } else { 1 };
    }
    match resp["merge_base"].as_str() {
        Some(oid) => {
            println!("{oid}");
            0
        }
        None => 1,
    }
}

fn handle_rev_list(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut count_only = false;
    let mut reverse = false;
    let mut limit = 100_000u64;
    let mut rev = "HEAD".to_string();
    let mut stop: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--count" => count_only = true,
            "--reverse" => reverse = true,
            "-n" | "--max-count" => {
                if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                    limit = v;
                    i += 1;
                }
            }
            _ if a.starts_with("--max-count=") => {
                if let Ok(v) = a["--max-count=".len()..].parse() {
                    limit = v;
                }
            }
            _ if a.starts_with('-') => {}
            tok => {
                if let Some((s, e)) = tok.split_once("..") {
                    if !s.is_empty() {
                        stop = Some(s.to_string());
                    }
                    rev = if e.is_empty() { "HEAD".into() } else { e.to_string() };
                } else if let Some(excluded) = tok.strip_prefix('^') {
                    stop = Some(excluded.to_string());
                } else {
                    rev = tok.to_string();
                }
            }
        }
        i += 1;
    }

    let resp = match call(
        marker,
        json!({
            "op": "rev_list",
            "workspace": marker.workspace,
            "rev": rev,
            "stop": stop,
            "limit": limit,
            "count_only": count_only,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    if count_only {
        println!("{}", resp["count"].as_u64().unwrap_or(0));
    } else if let Some(arr) = resp["commits"].as_array() {
        let items: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
        if reverse {
            for c in items.into_iter().rev() {
                println!("{c}");
            }
        } else {
            for c in items {
                println!("{c}");
            }
        }
    }
    0
}

fn handle_check_ignore(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut verbose = false;
    let mut quiet = false;
    let mut stdin = false;
    let mut paths = Vec::new();
    for a in args {
        match a.as_str() {
            "-v" | "--verbose" => verbose = true,
            "-q" | "--quiet" => quiet = true,
            "--stdin" => stdin = true,
            _ if a.starts_with('-') => {}
            p => paths.push(qualify_path(rel_prefix, p)),
        }
    }
    if stdin {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if !line.trim().is_empty() {
                paths.push(qualify_path(rel_prefix, line.trim()));
            }
        }
    }
    let resp = match call(
        marker,
        json!({ "op": "check_ignore", "workspace": marker.workspace, "paths": paths }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let matched = resp["matched"].as_array().cloned().unwrap_or_default();
    if matched.is_empty() {
        return 1;
    }
    if !quiet {
        for m in &matched {
            let p = m["path"].as_str().unwrap_or("");
            let pat = m["pattern"].as_str().unwrap_or("");
            if verbose {
                println!(".gitignore:1:{pat}\t{p}");
            } else {
                println!("{p}");
            }
        }
    }
    0
}

fn handle_symbolic_ref(args: &[String]) -> i32 {
    let quiet = args.iter().any(|a| a == "-q" || a == "--quiet");
    // Workspaces in giv are always detached at base commit (no mutable branch lock!).
    if !quiet {
        eprintln!("fatal: ref HEAD is not a symbolic ref");
    }
    1
}

fn handle_branch(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut show_current = false;
    let mut list_mode = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--show-current" => show_current = true,
            "--list" | "-l" => list_mode = true,
            "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose" | "--no-color"
            | "--color" | "--abbrev" | "--no-abbrev" => {}
            "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at" | "--sort"
            | "--format" => {
                // Skip optional value argument if next token is not a flag.
                if args.get(i + 1).is_some_and(|n| !n.starts_with('-')) {
                    i += 1;
                }
            }
            _ if a.starts_with("--contains=")
                || a.starts_with("--no-contains=")
                || a.starts_with("--merged=")
                || a.starts_with("--no-merged=")
                || a.starts_with("--points-at=")
                || a.starts_with("--sort=")
                || a.starts_with("--format=")
                || a.starts_with("--color=")
                || a.starts_with("--abbrev=") => {}
            "-d" | "-D" | "--delete" | "-m" | "-M" | "--move" | "-c" | "-C" | "--copy" | "-f"
            | "--force" | "-u" | "--set-upstream-to" | "--unset-upstream" | "--edit-description" => {
                block_write("branch", "giv workspaces do not mutate shared refs; use `giv` commands");
            }
            _ if a.starts_with("--set-upstream-to=") => {
                block_write("branch", "giv workspaces do not mutate shared refs; use `giv` commands");
            }
            _ if !a.starts_with('-') => {
                if !list_mode {
                    block_write("branch", "giv workspaces do not mutate shared refs; use `giv` commands");
                }
            }
            _ => {}
        }
        i += 1;
    }
    if show_current {
        return 0;
    }
    if let Ok(v) = call(marker, json!({ "op": "refs" })) {
        if let Some(obj) = v["refs"].as_object() {
            for k in obj.keys() {
                if let Some(b) = k.strip_prefix("refs/heads/") {
                    println!("  {b}");
                }
            }
        }
    }
    0
}

fn handle_show_ref(marker: &WorkspaceMarker) -> i32 {
    if let Ok(v) = call(marker, json!({ "op": "refs" })) {
        if let Some(obj) = v["refs"].as_object() {
            for (k, val) in obj {
                println!("{} {k}", val.as_str().unwrap_or(""));
            }
            return 0;
        }
    }
    1
}

fn handle_config(args: &[String]) -> i32 {
    let mut is_list = false;
    let mut is_get = false;
    let mut write_flag = false;
    let mut pos: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--list" | "-l" => is_list = true,
            "--get" | "--get-all" | "--get-regexp" => is_get = true,
            "--local" | "--global" | "--system" | "--worktree" | "--show-origin" | "--show-scope"
            | "--null" | "-z" | "--bool" | "--int" | "--path" | "--default" => {
                if a == "--default" {
                    i += 1;
                }
            }
            "--unset" | "--unset-all" | "--add" | "--replace-all" | "--remove-section"
            | "--rename-section" | "-e" | "--edit" => {
                write_flag = true;
            }
            "-f" | "--file" | "--blob" => {
                i += 1;
            }
            _ if a.starts_with('-') => {}
            _ => pos.push(a),
        }
        i += 1;
    }
    if write_flag || pos.len() > 1 {
        block_write("config", "writing shared .git/config is blocked in giv (prevents core.bare/user.name corruption)");
    }
    if is_list {
        println!("core.bare=false");
        println!("core.repositoryformatversion=0");
        println!("user.name=giv-agent");
        println!("user.email=agent@giv.local");
        return 0;
    }
    // Single positional key (e.g. `git config user.name` or `git config --get user.name`) is a read-only query!
    if is_get || pos.len() == 1 {
        let key = pos.first().copied().unwrap_or("");
        match key {
            "core.bare" => {
                println!("false");
                return 0;
            }
            "user.name" => {
                println!("giv-agent");
                return 0;
            }
            "user.email" => {
                println!("agent@giv.local");
                return 0;
            }
            _ => return 1,
        }
    }
    block_write("config", "writing shared .git/config is blocked in giv (prevents core.bare/user.name corruption)");
}

fn open_marker_store(marker: &WorkspaceMarker) -> Result<crate::store::ObjectStore, String> {
    let repo_dir = Path::new(&marker.repo);
    // Read only `config.json` to discover `base_git_dir` (avoids loading full `events.jsonl`/`ops.jsonl`).
    let cfg_path = repo_dir.join("config.json");
    let base_git: Option<String> = fs::read(&cfg_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("base_git_dir").and_then(Value::as_str).map(str::to_string));
    crate::store::ObjectStore::open_readonly(
        &repo_dir.join("objects"),
        base_git.as_deref().map(Path::new),
    )
    .map_err(|e| e.to_string())
}

fn handle_archive(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut prefix = String::new();
    let mut output_file: Option<String> = None;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--format=tar" | "--" => {}
            "--format" => {
                i += 1;
            }
            "--prefix" => {
                if let Some(p) = args.get(i + 1) {
                    prefix = p.clone();
                    i += 1;
                }
            }
            _ if a.starts_with("--prefix=") => prefix = a["--prefix=".len()..].to_string(),
            "-o" | "--output" => {
                if let Some(p) = args.get(i + 1) {
                    output_file = Some(p.clone());
                    i += 1;
                }
            }
            _ if a.starts_with("--output=") => output_file = Some(a["--output=".len()..].to_string()),
            _ if a.starts_with('-') => {}
            v => positional.push(v.to_string()),
        }
        i += 1;
    }
    let rev = positional.first().map(String::as_str).unwrap_or("HEAD");
    let path_filters: Vec<String> = positional.iter().skip(1).cloned().collect();
    let resp = match call(
        marker,
        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": format!("{rev}^{{tree}}") }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let Ok(tree_oid) = crate::oid::Oid::from_hex(resp["oid"].as_str().unwrap_or("")) else {
        eprintln!("fatal: invalid tree oid");
        return 128;
    };
    let store = match open_marker_store(marker) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let res = if let Some(out_path) = output_file {
        match fs::File::create(&out_path) {
            Ok(mut f) => crate::git_bridge::write_posix_tar(&store, &tree_oid, &prefix, &path_filters, &mut f),
            Err(e) => Err(e),
        }
    } else {
        let mut stdout = io::stdout().lock();
        crate::git_bridge::write_posix_tar(&store, &tree_oid, &prefix, &path_filters, &mut stdout)
    };
    match res {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("fatal: git archive failed: {e}");
            128
        }
    }
}

fn human_bytes(bytes: u64) -> String {
    if bytes >= (1 << 30) {
        format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= (1 << 20) {
        format!("{:.2} MiB", bytes as f64 / (1u64 << 20) as f64)
    } else if bytes >= (1 << 10) {
        format!("{:.2} KiB", bytes as f64 / (1u64 << 10) as f64)
    } else {
        format!("{bytes} bytes")
    }
}

fn handle_count_objects(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let verbose = args.iter().any(|a| a.contains('v') && a.starts_with('-')) || args.iter().any(|a| a == "--verbose");
    let human = args.iter().any(|a| a.contains('H') && a.starts_with('-')) || args.iter().any(|a| a == "--human-readable");
    let resp = match call(marker, json!({ "op": "stat" })) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let st = &resp["store"];
    let in_pack = st["slab_objects"].as_u64().unwrap_or(0);
    let packs = st["segment_count"].as_u64().unwrap_or(0);
    let pack_bytes = st["slab_disk_bytes"].as_u64().unwrap_or(0);
    if !verbose {
        println!("0 objects, 0 kilobytes");
        return 0;
    }
    println!("count: 0");
    println!("size: {}", if human { "0 bytes" } else { "0" });
    println!("in-pack: {in_pack}");
    println!("packs: {packs}");
    println!(
        "size-pack: {}",
        if human {
            human_bytes(pack_bytes)
        } else {
            (pack_bytes / 1024).to_string()
        }
    );
    println!("prune-packable: 0");
    println!("garbage: 0");
    println!("size-garbage: {}", if human { "0 bytes" } else { "0" });
    0
}

fn handle_grep(ws_root: &Path, rel_prefix: &str, marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut line_numbers = false;
    let mut ignore_case = false;
    let mut files_only = false;
    let mut count_only = false;
    let mut quiet = false;
    let mut fixed = false;
    let mut no_filename = false;
    let mut invert_match = false;
    let mut word_regexp = false;
    let mut patterns: Vec<String> = Vec::new();
    let mut pos: Vec<String> = Vec::new();
    let mut pathspecs: Vec<String> = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            pathspecs.push(qualify_path(rel_prefix, a));
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "-n" | "--line-number" => line_numbers = true,
            "-i" | "--ignore-case" => ignore_case = true,
            "-l" | "--files-with-matches" | "--name-only" => files_only = true,
            "-c" | "--count" => count_only = true,
            "-q" | "--quiet" => quiet = true,
            "-F" | "--fixed-strings" => fixed = true,
            "-v" | "--invert-match" => invert_match = true,
            "-w" | "--word-regexp" => word_regexp = true,
            "-E" | "--extended-regexp" | "-G" | "--basic-regexp" | "-I" => {}
            "-h" => no_filename = true,
            "-A" | "-B" | "-C" | "-m" | "--max-count" | "--max-depth" | "--threads" | "--color" => {
                i += 1; // skip value argument so it isn't misparsed as pattern
            }
            "-e" => {
                if let Some(p) = args.get(i + 1) {
                    patterns.push(p.clone());
                    i += 1;
                }
            }
            _ if a.starts_with("-e") && a.len() > 2 => {
                patterns.push(a[2..].to_string());
            }
            _ if a.starts_with('-') && a.len() > 2 && !a.starts_with("--") => {
                // Combined short flags like -ni, -nE, -hE, -vw
                for ch in a[1..].chars() {
                    match ch {
                        'n' => line_numbers = true,
                        'i' => ignore_case = true,
                        'l' => files_only = true,
                        'c' => count_only = true,
                        'q' => quiet = true,
                        'F' => fixed = true,
                        'h' => no_filename = true,
                        'v' => invert_match = true,
                        'w' => word_regexp = true,
                        _ => {}
                    }
                }
            }
            _ if a.starts_with('-') => {}
            tok => pos.push(tok.to_string()),
        }
        i += 1;
    }

    let mut pos_iter = pos.into_iter();
    if patterns.is_empty() {
        let Some(p) = pos_iter.next() else {
            eprintln!("fatal: git grep requires a pattern");
            return 128;
        };
        patterns.push(p);
    }

    // Remaining positional args before `--`: optional `<rev>` (if resolvable), else pathspecs.
    let mut rev: Option<String> = None;
    for tok in pos_iter {
        if rev.is_none() && pathspecs.is_empty() {
            if call(
                marker,
                json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": tok }),
            )
            .is_ok()
            {
                rev = Some(tok);
                continue;
            }
        }
        pathspecs.push(qualify_path(rel_prefix, &tok));
    }
    if pathspecs.is_empty() && !rel_prefix.is_empty() {
        pathspecs.push(rel_prefix.to_string());
    }

    let combined = patterns
        .iter()
        .map(|p| {
            let inner = if fixed { regex::escape(p) } else { p.clone() };
            if word_regexp {
                format!(r"\b(?:{inner})\b")
            } else {
                inner
            }
        })
        .collect::<Vec<_>>()
        .join("|");
    let re = match regex::RegexBuilder::new(&combined).case_insensitive(ignore_case).build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("fatal: invalid grep pattern: {e}");
            return 128;
        }
    };

    let matches_path = |p: &str| {
        pathspecs.is_empty()
            || pathspecs.iter().any(|ps| {
                let c = ps.trim_end_matches('/');
                c.is_empty() || c == "." || p == c || p.starts_with(&format!("{c}/"))
            })
    };

    let mut any_match = false;
    let mut out = io::stdout().lock();

    if let Some(ref rev_spec) = rev {
        let resp = match call(
            marker,
            json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": format!("{rev_spec}^{{tree}}") }),
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("fatal: {e}");
                return 128;
            }
        };
        let Ok(tree_oid) = crate::oid::Oid::from_hex(resp["oid"].as_str().unwrap_or("")) else {
            return 128;
        };
        let Ok(store) = open_marker_store(marker) else {
            return 128;
        };
        let mut files = Vec::new();
        if store.list_files(&tree_oid, b"", &mut files).is_err() {
            return 128;
        }
        for (p_bytes, entry) in files {
            let p = String::from_utf8_lossy(&p_bytes);
            if !matches_path(&p) {
                continue;
            }
            let Ok(data) = store.blob(&entry.oid) else { continue };
            if data.iter().take(4096).any(|&b| b == 0) {
                continue;
            }
            let display = if no_filename {
                String::new()
            } else {
                format!("{rev_spec}:{p}")
            };
            if grep_blob(
                &re,
                &data,
                &display,
                line_numbers,
                files_only,
                count_only,
                quiet,
                invert_match,
                &mut out,
            ) {
                any_match = true;
                if quiet {
                    return 0;
                }
            }
        }
    } else {
        // Working tree grep: list tracked files from givd and read live bytes through FUSE mount!
        let resp = match call(
            marker,
            json!({ "op": "ls_files", "workspace": marker.workspace, "paths": pathspecs }),
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("fatal: {e}");
                return 128;
            }
        };
        if let Some(files) = resp["files"].as_array() {
            for f in files {
                let p = f.as_str().unwrap_or("");
                let Ok(data) = fs::read(ws_root.join(p)) else { continue };
                if data.iter().take(4096).any(|&b| b == 0) {
                    continue;
                }
                let disp = if no_filename {
                    String::new()
                } else if !rel_prefix.is_empty() {
                    p.strip_prefix(&format!("{rel_prefix}/")).unwrap_or(p).to_string()
                } else {
                    p.to_string()
                };
                if grep_blob(
                    &re,
                    &data,
                    &disp,
                    line_numbers,
                    files_only,
                    count_only,
                    quiet,
                    invert_match,
                    &mut out,
                ) {
                    any_match = true;
                    if quiet {
                        return 0;
                    }
                }
            }
        }
    }
    if any_match { 0 } else { 1 }
}

#[allow(clippy::too_many_arguments)]
fn grep_blob(
    re: &regex::Regex,
    data: &[u8],
    label: &str,
    line_numbers: bool,
    files_only: bool,
    count_only: bool,
    quiet: bool,
    invert_match: bool,
    out: &mut dyn Write,
) -> bool {
    let text = String::from_utf8_lossy(data);
    let mut hits = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let matched = re.is_match(line) != invert_match;
        if matched {
            hits += 1;
            if quiet {
                return true;
            }
            if files_only {
                let _ = writeln!(out, "{label}");
                return true;
            }
            if !count_only {
                match (label.is_empty(), line_numbers) {
                    (true, true) => {
                        let _ = writeln!(out, "{}:{line}", idx + 1);
                    }
                    (true, false) => {
                        let _ = writeln!(out, "{line}");
                    }
                    (false, true) => {
                        let _ = writeln!(out, "{label}:{}:{line}", idx + 1);
                    }
                    (false, false) => {
                        let _ = writeln!(out, "{label}:{line}");
                    }
                }
            }
        }
    }
    if count_only && hits > 0 && !quiet {
        if label.is_empty() {
            let _ = writeln!(out, "{hits}");
        } else {
            let _ = writeln!(out, "{label}:{hits}");
        }
    }
    hits > 0
}
