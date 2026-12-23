//! Read-only `git` shim subcommands (shared by both agent and human workspaces).

use super::{
    block_write, call, detect_git_author, qualify_path, read_repo_config, resolve_git_common_dir, write,
    WorkspaceMarker,
};
use crate::daemon::hex_decode;
use crate::pathspec::{qualify, Paths};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;

fn unsupported(arg: &str) -> i32 {
    eprintln!("giv-git-shim: unsupported option or syntax: {arg}");
    2
}

// Git only interprets a tree path relative to the caller if it starts with ./ or ../.
pub(super) fn object_spec(prefix: &str, spec: &str) -> String {
    if let Some(tail) = spec.strip_prefix(':') {
        let (stage, path) = match tail.split_once(':') {
            Some((s @ ("0" | "1" | "2" | "3"), p)) => (format!("{s}:"), p),
            _ => (String::new(), tail),
        };
        return if path.starts_with("./") || path.starts_with("../") {
            format!(":{stage}{}", qualify(prefix, path))
        } else {
            spec.to_owned()
        };
    }
    match spec.split_once(':') {
        Some((rev, path)) if path.starts_with("./") || path.starts_with("../") => {
            format!("{rev}:{}", qualify(prefix, path))
        }
        _ => spec.to_owned(),
    }
}

fn worktree_path_exists(marker: &WorkspaceMarker, prefix: &str, path: &str) -> bool {
    let dir = Path::new(&marker.mount).join(&marker.workspace).join(prefix);
    fs::symlink_metadata(dir.join(path)).is_ok()
}

pub(super) fn handle_rev_parse(
    ws_root: &Path,
    rel_prefix: &str,
    marker: &WorkspaceMarker,
    args: &[String],
) -> i32 {
    let mut short_len: Option<usize> = None;
    let mut verify = false;
    let mut quiet = false;
    let mut abbrev_ref = false;
    let mut revs = Vec::new();
    let mut outputs = Vec::new();

    let mut iter = args.iter();
    while let Some(a) = iter.next() {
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
            "--show-prefix" => outputs.push(if rel_prefix.is_empty() {
                String::new()
            } else {
                format!("{rel_prefix}/")
            }),
            "--is-inside-work-tree" => outputs.push("true".into()),
            "--is-bare-repository" => outputs.push("false".into()),
            "--git-dir" | "--absolute-git-dir" => {
                outputs.push(ws_root.join(".giv-ws").to_string_lossy().into_owned())
            }
            "--git-common-dir" => outputs.push(resolve_git_common_dir(marker)),
            "--path-format=absolute" | "--end-of-options" | "--" => {}
            "--git-path" => {
                let Some(name) = iter.next() else { return unsupported(a) };
                if name.is_empty()
                    || Path::new(name)
                        .components()
                        .any(|c| !matches!(c, std::path::Component::Normal(_)))
                {
                    return unsupported(name);
                }
                // Operation markers are workspace-local. Never point a worker at
                // a different checkout's MERGE_HEAD or shared index.
                outputs.push(ws_root.join(".giv").join(name).to_string_lossy().into_owned());
            }
            _ if a.starts_with('-') => return unsupported(a),
            rev => revs.push(rev.to_string()),
        }
    }

    if verify && revs.len() != 1 {
        if !quiet {
            eprintln!("fatal: Needed a single revision");
        }
        return if quiet { 1 } else { 128 };
    }
    for rev in revs {
        let rev = object_spec(rel_prefix, &rev);
        match call(
            marker,
            json!({ "op": if rev.contains(':') { "cat_file" } else { "resolve_rev" }, "workspace": marker.workspace, "rev": rev, "spec":rev }),
        ) {
            Ok(v) => {
                if abbrev_ref && (rev == "HEAD" || rev == "@") {
                    if let Some(tr) = v["target_ref"].as_str() {
                        outputs.push(tr.strip_prefix("refs/heads/").unwrap_or(tr).to_string());
                    } else {
                        outputs.push("HEAD".into());
                    }
                    continue;
                }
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
                return if quiet { 1 } else { 128 };
            }
        }
    }

    for line in outputs {
        println!("{line}");
    }
    0
}

fn status_xy(e: &Value) -> (char, char) {
    if e["conflicted"].as_bool() == Some(true) {
        let x = e["index_status"].as_str().and_then(|s| s.chars().next()).unwrap_or('U');
        let y = e["worktree_status"].as_str().and_then(|s| s.chars().next()).unwrap_or('U');
        return (x, y);
    }
    if e["ignored"].as_bool() == Some(true) {
        return ('!', '!');
    }
    let x = e["index_status"].as_str().and_then(|s| s.chars().next());
    let y = e["worktree_status"].as_str().and_then(|s| s.chars().next());
    if x.is_some() || y.is_some() {
        return (x.unwrap_or(' '), y.unwrap_or(' '));
    }
    let staged = e["staged"].as_bool() == Some(true);
    match e["kind"].as_str().unwrap_or("") {
        "modified" => if staged { ('M', ' ') } else { (' ', 'M') },
        "added" => ('A', ' '),
        "deleted" => if staged { ('D', ' ') } else { (' ', 'D') },
        "untracked" => if staged { ('A', ' ') } else { ('?', '?') },
        "submodule_modified" => (' ', 'M'),
        _ => (' ', ' '),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UntrackedMode {
    No,
    Normal,
    All,
}

fn collapse_untracked_dirs(
    untracked: &[String],
    non_empty_dirs: &std::collections::HashSet<String>,
) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    for p in untracked {
        let mut collapsed = None;
        for (idx, b) in p.bytes().enumerate() {
            if b == b'/' {
                let dir = &p[..idx];
                if !non_empty_dirs.contains(dir) {
                    collapsed = Some(format!("{dir}/"));
                    break;
                }
            }
        }
        out.insert(collapsed.unwrap_or_else(|| p.clone()));
    }
    out.into_iter().collect()
}

fn staged_renames(
    marker: &WorkspaceMarker,
    rows: &[(char, char, String)],
) -> std::collections::BTreeMap<String, String> {
    use std::collections::{BTreeMap, BTreeSet};

    let deleted: BTreeSet<&str> = rows
        .iter()
        .filter(|(x, _, _)| *x == 'D')
        .map(|(_, _, path)| path.as_str())
        .collect();
    let added: BTreeSet<&str> = rows
        .iter()
        .filter(|(x, _, _)| *x == 'A')
        .map(|(_, _, path)| path.as_str())
        .collect();
    let mut renames = BTreeMap::new();
    if deleted.is_empty() || added.is_empty() {
        return renames;
    }
    let Ok(response) = call(
        marker,
        json!({
            "op": "diff",
            "workspace": marker.workspace,
            "mode": "name_status",
            "staged": true,
            "renames": true,
        }),
    ) else {
        return renames;
    };
    for entry in response["entries"].as_array().into_iter().flatten() {
        let status = entry["status"].as_str().unwrap_or("");
        if !status.starts_with('R') {
            continue;
        }
        let Some(old) = entry["old_path"].as_str() else {
            continue;
        };
        let Some(new) = entry["path"].as_str() else {
            continue;
        };
        if deleted.contains(old) && added.contains(new) {
            renames.insert(new.to_string(), old.to_string());
        }
    }
    renames
}

pub(super) fn handle_status(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut porcelain = false;
    let mut show_branch = false;
    let mut nul = false;
    let mut untracked_mode = UntrackedMode::Normal;
    let mut include_ignored = false;
    let mut pathspecs = Vec::new();
    let mut after_dd = false;

    for a in args {
        if after_dd {
            pathspecs.push(qualify(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "--porcelain" | "--porcelain=v1" | "-s" | "--short" => porcelain = true,
            "-b" | "--branch" => show_branch = true,
            "-sb" | "-bs" => {
                porcelain = true;
                show_branch = true;
            }
            "-z" => {
                porcelain = true;
                nul = true;
            }
            "-uno" | "--untracked-files=no" => untracked_mode = UntrackedMode::No,
            "-unormal" | "--untracked-files=normal" => untracked_mode = UntrackedMode::Normal,
            "-u" | "-uall" | "--untracked-files" | "--untracked-files=all" => {
                untracked_mode = UntrackedMode::All;
            }
            "--ignored" | "--ignored=matching" => include_ignored = true,
            _ if a.starts_with('-') => return unsupported(a),
            p => pathspecs.push(qualify(rel_prefix, p)),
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

    let target_ref = resp["target_ref"].as_str();
    let branch_short = target_ref.map(|r| r.strip_prefix("refs/heads/").unwrap_or(r));
    let entries = resp["entries"].as_array().cloned().unwrap_or_default();
    if let Some(paths) = resp["ignored_build_config"]
        .as_array()
        .filter(|paths| !paths.is_empty())
    {
        let paths = paths.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ");
        eprintln!("warning: ignored build configuration is active in this workspace: {paths}");
    }

    let mut tracked_rows: Vec<(char, char, String)> = Vec::new();
    let mut untracked_paths: Vec<String> = Vec::new();
    let mut ignored_paths: Vec<String> = Vec::new();

    let Ok(paths) = Paths::new(&pathspecs) else {
        return unsupported("status pathspec");
    };
    for e in &entries {
        let (x, y) = status_xy(e);
        let p = e["path"].as_str().unwrap_or("");
        if !paths.matches(p) {
            continue;
        }
        if x == '!' && y == '!' {
            // An ignored replacement can coexist with a staged deletion.
            if e["index_status"].as_str() == Some("D") {
                tracked_rows.push(('D', ' ', p.to_string()));
            }
            ignored_paths.push(p.to_string());
        } else if x == '?' && y == '?' {
            if untracked_mode != UntrackedMode::No {
                untracked_paths.push(p.to_string());
            }
        } else if x == 'D' && y == '?' {
            // `git rm --cached`: staged deletion + file still present on disk as untracked.
            tracked_rows.push(('D', ' ', p.to_string()));
            if untracked_mode != UntrackedMode::No {
                untracked_paths.push(p.to_string());
            }
        } else {
            tracked_rows.push((x, y, p.to_string()));
        }
    }

    let final_untracked = if untracked_mode == UntrackedMode::Normal
        && untracked_paths.iter().any(|p| p.contains('/'))
    {
        let mut non_empty_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut add_ancestors = |p: &str| {
            for (idx, b) in p.bytes().enumerate() {
                if b == b'/' {
                    non_empty_dirs.insert(p[..idx].to_string());
                }
            }
        };
        for (_, _, p) in &tracked_rows {
            add_ancestors(p);
        }
        if let Ok(ls_resp) = call(
            marker,
            json!({
                "op": "ls_files",
                "workspace": marker.workspace,
                "cached": true,
                "paths": [],
            }),
        ) {
            if let Some(arr) = ls_resp["files"].as_array() {
                for f in arr {
                    if let Some(s) = f.as_str() {
                        add_ancestors(s);
                    }
                }
            }
        }
        // A directory in place of an index file is reported as a deletion.
        // Only -uall also lists the untracked children under that name.
        let missing_files: std::collections::HashSet<_> = tracked_rows
            .iter()
            .filter(|(_, y, _)| *y == 'D')
            .map(|(_, _, p)| p.as_str())
            .collect();
        let mut collapsed = collapse_untracked_dirs(&untracked_paths, &non_empty_dirs);
        collapsed.retain(|p| !p.match_indices('/').any(|(end, _)| missing_files.contains(&p[..end])));
        collapsed
    } else {
        untracked_paths
    };
    let renames = staged_renames(marker, &tracked_rows);
    let renamed_old: std::collections::HashSet<&str> = renames.values().map(String::as_str).collect();

    if porcelain {
        let mut out = io::stdout().lock();
        if show_branch {
            let hdr = match branch_short {
                Some(b) => format!("## {b}"),
                None => "## HEAD (no branch)".to_string(),
            };
            if nul {
                let _ = write!(out, "{hdr}\0");
            } else {
                let _ = writeln!(out, "{hdr}");
            }
        }
        for (x, y, p) in &tracked_rows {
            if *x == 'D' && renamed_old.contains(p.as_str()) {
                continue;
            }
            if *x == 'A' {
                if let Some(old) = renames.get(p) {
                    if nul {
                        let _ = write!(out, "R{y} {p}\0{old}\0");
                    } else {
                        let _ = writeln!(out, "R{y} {old} -> {p}");
                    }
                    continue;
                }
            }
            if nul {
                let _ = write!(out, "{x}{y} {p}\0");
            } else {
                let _ = writeln!(out, "{x}{y} {p}");
            }
        }
        for p in &final_untracked {
            if nul {
                let _ = write!(out, "?? {p}\0");
            } else {
                let _ = writeln!(out, "?? {p}");
            }
        }
        for p in &ignored_paths {
            if nul {
                let _ = write!(out, "!! {p}\0");
            } else {
                let _ = writeln!(out, "!! {p}");
            }
        }
        return 0;
    }

    let base = resp["base"].as_str().unwrap_or("");
    if let Some(onto) = resp["rebasing"].as_str() {
        println!(
            "rebase in progress; onto {} (HEAD at {})",
            &onto[..onto.len().min(10)],
            &base[..base.len().min(10)]
        );
    } else if let Some(b) = branch_short {
        println!("On branch {b} ({})", &base[..base.len().min(12)]);
    } else {
        println!("HEAD detached at {}", &base[..base.len().min(12)]);
    }
    if tracked_rows.is_empty() && final_untracked.is_empty() && ignored_paths.is_empty() {
        println!("nothing to commit, working tree clean");
    } else {
        let mut conflicted = Vec::new();
        let mut staged: Vec<(&str, String)> = Vec::new();
        let mut unstaged: Vec<(&str, String)> = Vec::new();
        for (x, y, p) in &tracked_rows {
            if matches!((x, y), ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D')) {
                let lbl = match (x, y) {
                    ('D', 'D') => "both deleted:",
                    ('A', 'U') => "added by us:",
                    ('U', 'D') => "deleted by them:",
                    ('U', 'A') => "added by them:",
                    ('D', 'U') => "deleted by us:",
                    ('A', 'A') => "both added:",
                    _ => "both modified:",
                };
                conflicted.push((lbl, p.as_str()));
            } else {
                if *x == 'A' {
                    if let Some(old) = renames.get(p) {
                        staged.push(("renamed:", format!("{old} -> {p}")));
                    } else {
                        staged.push(("new file:", p.clone()));
                    }
                } else if matches!(x, 'M' | 'D' | 'T') && !(*x == 'D' && renamed_old.contains(p.as_str())) {
                    let lbl = match x {
                        'A' => "new file:",
                        'D' => "deleted:",
                        'T' => "typechange:",
                        _ => "modified:",
                    };
                    staged.push((lbl, p.clone()));
                }
                if matches!(y, 'M' | 'D' | 'T') {
                    let lbl = match y {
                        'D' => "deleted:",
                        'T' => "typechange:",
                        _ => "modified:",
                    };
                    unstaged.push((lbl, p.clone()));
                }
            }
        }
        if !conflicted.is_empty() {
            println!("Unmerged paths (fix conflicts and run `git add <file>` / `giv resolve`):");
            for (lbl, p) in &conflicted {
                println!("\t{lbl:16} {p}");
            }
        }
        if !staged.is_empty() {
            println!("Changes to be committed:");
            for (lbl, p) in &staged {
                println!("\t{lbl:12} {p}");
            }
        }
        if !unstaged.is_empty() {
            println!("Changes not staged for commit:");
            for (lbl, p) in &unstaged {
                println!("\t{lbl:12} {p}");
            }
        }
        if !final_untracked.is_empty() {
            println!("Untracked files:");
            for p in &final_untracked {
                println!("\t{p}");
            }
        }
        if !ignored_paths.is_empty() {
            println!("Ignored files:");
            for p in &ignored_paths {
                println!("\t{p}");
            }
        }
    }
    0
}

fn write_diff(out: &mut dyn Write, resp: &Value, mode: &str, nul: bool) -> io::Result<()> {
    if nul && matches!(mode, "name_only" | "name_status") {
        for e in resp["entries"]
            .as_array()
            .ok_or_else(|| io::Error::other("missing diff entries"))?
        {
            if mode == "name_status" {
                write!(out, "{}\0", e["status"].as_str().unwrap_or("M"))?;
                if let Some(old) = e["old_path"].as_str() {
                    write!(out, "{old}\0")?;
                }
            }
            write!(
                out,
                "{}\0",
                e["path"].as_str().ok_or_else(|| io::Error::other("missing path"))?
            )?;
        }
        Ok(())
    } else {
        let text = resp["text"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing diff output"))?;
        out.write_all(text.as_bytes())
    }
}

pub(super) fn handle_diff(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut mode = "patch";
    let mut nul = false;
    let mut quiet = false;
    let mut exit_code = false;
    let mut cached = false;
    let mut filter = None;
    let mut renames = true;
    let mut context = 3usize;
    let mut revs = Vec::new();
    let mut paths = Vec::new();
    let mut after_dd = false;
    let mut triple_dot: Option<(String, String)> = None;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            let qp = qualify(rel_prefix, a);
            if qp != "." {
                paths.push(qp);
            }
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "--name-only" => mode = "name_only",
            "--name-status" => mode = "name_status",
            "--shortstat" => mode = "shortstat",
            "--stat" => mode = "stat",
            "--numstat" => mode = "numstat",
            "-z" => nul = true,
            "--quiet" => {
                quiet = true;
                exit_code = true;
            }
            "--exit-code" => exit_code = true,
            "--cached" | "--staged" => cached = true,
            "-S" | "-G" => {
                eprintln!("giv-git-shim: `git diff {a}` pickaxe filter is not supported yet");
                return 2;
            }
            _ if a.starts_with("-S") || a.starts_with("-G") => {
                eprintln!("giv-git-shim: `git diff {a}` pickaxe filter is not supported yet");
                return 2;
            }
            "--summary" => mode = "summary",
            "--check" => mode = "check",
            "-M" | "--find-renames" => renames = true,
            "--no-renames" => renames = false,
            "--diff-filter" | "-U" | "--unified" => {
                i += 1;
                let Some(v) = args.get(i) else { return unsupported(a) };
                if a == "--diff-filter" {
                    filter = Some(v.as_str());
                } else if let Ok(n) = v.parse() {
                    context = n;
                } else {
                    return unsupported(a);
                }
            }
            _ if a.starts_with("--diff-filter=") => filter = a.strip_prefix("--diff-filter="),
            _ if a.starts_with("-U") || a.starts_with("--unified=") => {
                let Ok(n) = a
                    .strip_prefix("-U")
                    .or_else(|| a.strip_prefix("--unified="))
                    .unwrap()
                    .parse()
                else {
                    return unsupported(a);
                };
                context = n;
            }
            "--full-index" if mode == "patch" => mode = "patch_full",
            "--no-ext-diff" | "--color=never" | "--no-color" | "--patch" | "-p" => {}
            _ if a.starts_with('-') => return unsupported(a),
            tok => {
                if let Some((a_rev, b_rev)) = tok.split_once("...") {
                    let left = if a_rev.is_empty() { "HEAD".into() } else { a_rev.to_string() };
                    let right = if b_rev.is_empty() { "HEAD".into() } else { b_rev.to_string() };
                    triple_dot = Some((left, right));
                } else if let Some((a_rev, b_rev)) = tok.split_once("..") {
                    revs.push(if a_rev.is_empty() { "HEAD".into() } else { a_rev.to_string() });
                    revs.push(if b_rev.is_empty() { "HEAD".into() } else { b_rev.to_string() });
                } else if paths.is_empty() && revs.len() < 2 {
                    if call(
                        marker,
                        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": tok }),
                    )
                    .is_ok()
                    {
                        revs.push(tok.to_string());
                    } else if args[i + 1..].iter().any(|a| a == "--") || !worktree_path_exists(marker, rel_prefix, tok)
                    {
                        eprintln!("fatal: unknown revision {tok}");
                        return 128;
                    } else {
                        let qp = qualify(rel_prefix, tok);
                        if qp != "." {
                            paths.push(qp);
                        }
                    }
                } else {
                    let qp = qualify(rel_prefix, tok);
                    if qp != "." {
                        paths.push(qp);
                    }
                }
            }
        }
        i += 1;
    }

    if let Some((left, right)) = triple_dot {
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
            eprintln!("fatal: {left}...{right}: no merge base");
            return 128;
        }
    }

    if args.iter().take_while(|s| *s != "--").any(|s| s == "--check") {
        mode = "check";
    }
    if mode == "check" && exit_code {
        return unsupported("--check with --exit-code or --quiet");
    }
    if revs.len() > 2 || context > 1_000_000 {
        return unsupported("diff arguments");
    }
    let mut req = json!({
        "diff_filter": filter, "renames": renames, "context": context, "git_paths": true,
        "op": "diff",
        "workspace": marker.workspace,
        "mode": mode,
        "staged": cached,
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
    if !quiet && write_diff(&mut io::stdout().lock(), &resp, mode, nul).is_err() {
        return 1;
    }
    if mode == "check" && resp["text"].as_str().is_some_and(|s| !s.is_empty()) {
        return 2;
    }
    if exit_code && changed {
        1
    } else {
        0
    }
}

fn relative_name(prefix: &str, path: &str) -> String {
    let mut dirs = prefix.split('/').filter(|p| !p.is_empty()).peekable();
    let mut parts = path.split('/').peekable();
    while dirs.peek().is_some() && dirs.peek() == parts.peek() {
        dirs.next();
        parts.next();
    }
    format!("{}{}", "../".repeat(dirs.count()), parts.collect::<Vec<_>>().join("/"))
}

pub(super) fn handle_ls_files(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut nul = false;
    let mut cached = false;
    let mut check = false;
    let mut stage = false;
    let mut unmerged = false;
    let mut others = false;
    let mut exclude_std = false;
    let mut ignored = false;
    let mut modified = false;
    let mut deleted = false;
    let mut full_name = false;
    let mut paths = Vec::new();
    let mut after_dd = false;

    for a in args {
        if after_dd {
            paths.push(qualify(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "-z" => nul = true,
            "-c" | "--cached" => cached = true,
            "-o" | "--others" => others = true,
            "-i" | "--ignored" => ignored = true,
            "--exclude-standard" => exclude_std = true,
            "-m" | "--modified" => modified = true,
            "-d" | "--deleted" => deleted = true,
            "--full-name" => full_name = true,
            "--error-unmatch" => check = true,
            "-s" | "--stage" => stage = true,
            "-u" | "--unmerged" => unmerged = true,
            _ if a.starts_with('-') && !a.starts_with("--") && a.len() > 2 => {
                for ch in a[1..].chars() {
                    match ch {
                        'z' => nul = true,
                        'c' => cached = true,
                        'o' => others = true,
                        'i' => ignored = true,
                        'm' => modified = true,
                        'd' => deleted = true,
                        's' => stage = true,
                        'u' => unmerged = true,
                        _ => return unsupported(a),
                    }
                }
            }
            _ if a.starts_with('-') => return unsupported(a),
            p => paths.push(qualify(rel_prefix, p)),
        }
    }
    if paths.is_empty() && !rel_prefix.is_empty() {
        paths.push(rel_prefix.to_string());
    }

    let resp = match call(
        marker,
        json!({
            "op": "ls_files", "stage": stage, "unmerged": unmerged, "git_paths":true,
            "workspace": marker.workspace,
            "cached": cached,
            "others": others,
            "ignored": ignored,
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
        for (i, f) in arr.iter().enumerate() {
            let p = f.as_str().unwrap_or("");
            if stage || unmerged {
                let Some(info) = resp["stages"][p]
                    .as_str()
                    .or_else(|| resp["conflict_stages"][i].as_str())
                else {
                    return unsupported("missing index stages");
                };
                let _ = write!(out, "{info}\t");
            }
            let disp = if !full_name && !rel_prefix.is_empty() {
                relative_name(rel_prefix, p)
            } else {
                p.to_string()
            };
            if nul {
                let _ = write!(out, "{disp}\0");
            } else {
                let _ = writeln!(out, "{disp}");
            }
        }
        if check {
            let Ok(ps) = Paths::new(&paths) else {
                return unsupported("ls-files pathspec");
            };
            if let Some(p) = ps.unmatched(arr) {
                eprintln!("error: pathspec '{p}' did not match any file(s) known to git");
                return 1;
            }
        }
    }
    0
}

fn parse_git_date(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if let Ok(ts) = s.parse::<i64>() {
        return Some(ts);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let lower = s.to_ascii_lowercase();
    if let Some(body) = lower.strip_suffix(" ago") {
        let mut it = body.split_whitespace();
        if let (Some(num_s), Some(unit)) = (it.next(), it.next()) {
            if let Ok(n) = num_s.parse::<i64>() {
                let mult = match unit.trim_end_matches('s') {
                    "second" | "sec" => 1,
                    "minute" | "min" => 60,
                    "hour" | "hr" => 3600,
                    "day" => 86_400,
                    "week" => 7 * 86_400,
                    "month" => 30 * 86_400,
                    "year" => 365 * 86_400,
                    _ => return None,
                };
                return Some(now.saturating_sub(n.saturating_mul(mult)));
            }
        }
    }
    // Parse ISO date `YYYY-MM-DD` or `YYYY-MM-DD[T ]HH:MM:SS` (UTC).
    let (date_part, time_part) = s
        .split_once('T')
        .or_else(|| s.split_once(' '))
        .unwrap_or((s, "00:00:00"));
    let mut dp = date_part.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: i64 = dp.next()?.parse().ok()?;
    let d: i64 = dp.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let tp_clean = time_part
        .split(['Z', '+', '-'])
        .next()
        .unwrap_or("00:00:00");
    let mut tp = tp_clean.split(':');
    let hh: i64 = tp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let mm: i64 = tp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let ss: i64 = tp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    // Howard Hinnant's civil-from-days inverse (UTC epoch seconds).
    let yr = if m <= 2 { y - 1 } else { y };
    let era = if yr >= 0 { yr } else { yr - 399 } / 400;
    let yoe = yr - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

pub(super) fn handle_log(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut limit = u64::MAX;
    let mut skip = 0u64;
    let mut oneline = false;
    let mut format: Option<String> = None;
    let mut renames = true;
    let mut diff_filter: Option<String> = None;
    let mut name_only = false;
    let mut name_status = false;
    let mut follow = false;
    let mut grep_pats: Vec<String> = Vec::new();
    let mut author_pat: Option<String> = None;
    let mut since_ts: Option<i64> = None;
    let mut until_ts: Option<i64> = None;
    let mut ignore_case = false;
    let mut all_match = false;
    let mut reverse = false;
    let mut no_merges = false;
    let mut merges_only = false;
    let mut first_parent = false;
    let mut tips = Vec::new();
    let mut stop: Option<String> = None;
    let mut symmetric_other: Option<String> = None;
    let mut paths = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            let qp = qualify(rel_prefix, a);
            if qp != "." {
                paths.push(qp);
            }
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "--oneline" => oneline = true,
            "--no-decorate" | "--no-color" | "--no-patch" | "-s" | "--date=raw" => (),
            "--no-renames" => renames = false,
            "-M" | "--find-renames" => renames = true,
            "--name-only" => name_only = true,
            "--name-status" => name_status = true,
            "--follow" => follow = true,
            "--reverse" => reverse = true,
            "--no-merges" => no_merges = true,
            "--merges" => merges_only = true,
            "--first-parent" => first_parent = true,
            "-i" | "--regexp-ignore-case" => ignore_case = true,
            "--all-match" => all_match = true,
            "-n" | "--max-count" => {
                if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                    limit = v;
                    i += 1;
                }
            }
            "--skip" => {
                if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                    skip = v;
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
            "--grep" => {
                if let Some(v) = args.get(i + 1) {
                    grep_pats.push(v.clone());
                    i += 1;
                }
            }
            "--author" => {
                if let Some(v) = args.get(i + 1) {
                    author_pat = Some(v.clone());
                    i += 1;
                }
            }
            "--since" | "--after" => {
                if let Some(v) = args.get(i + 1) {
                    let Some(ts) = parse_git_date(v) else {
                        eprintln!("giv-git-shim: unsupported date format `{v}` for `{a}`");
                        return 2;
                    };
                    since_ts = Some(ts);
                    i += 1;
                }
            }
            "--until" | "--before" => {
                if let Some(v) = args.get(i + 1) {
                    let Some(ts) = parse_git_date(v) else {
                        eprintln!("giv-git-shim: unsupported date format `{v}` for `{a}`");
                        return 2;
                    };
                    until_ts = Some(ts);
                    i += 1;
                }
            }
            "--date" => {
                i += 1;
            }
            "-S" | "-G" | "--pickaxe-all" | "--pickaxe-regex" => {
                eprintln!("giv-git-shim: `git log {a}` pickaxe filter is not supported yet");
                return 2;
            }
            _ if a.starts_with("-S") || a.starts_with("-G") => {
                eprintln!("giv-git-shim: `git log {a}` pickaxe filter is not supported yet");
                return 2;
            }
            _ if a.starts_with("--grep=") => {
                grep_pats.push(a["--grep=".len()..].to_string());
            }
            _ if a.starts_with("--author=") => {
                author_pat = Some(a["--author=".len()..].to_string());
            }
            _ if a.starts_with("--since=") || a.starts_with("--after=") => {
                let v = a.split_once('=').map(|(_, v)| v).unwrap_or("");
                let Some(ts) = parse_git_date(v) else {
                    eprintln!("giv-git-shim: unsupported date format `{v}` for `{a}`");
                    return 2;
                };
                since_ts = Some(ts);
            }
            _ if a.starts_with("--until=") || a.starts_with("--before=") => {
                let v = a.split_once('=').map(|(_, v)| v).unwrap_or("");
                let Some(ts) = parse_git_date(v) else {
                    eprintln!("giv-git-shim: unsupported date format `{v}` for `{a}`");
                    return 2;
                };
                until_ts = Some(ts);
            }
            _ if a.starts_with("--skip=") => {
                if let Ok(v) = a["--skip=".len()..].parse() {
                    skip = v;
                }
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
            _ if a.starts_with("--pretty=format:") => {
                format = Some(a["--pretty=format:".len()..].to_string())
            }
            _ if a.starts_with("--pretty=") => {
                let p = &a["--pretty=".len()..];
                if p == "oneline" {
                    oneline = true;
                } else {
                    format = Some(p.to_string());
                }
            }
            _ if a.starts_with("--diff-filter=") => diff_filter = Some(a["--diff-filter=".len()..].to_string()),
            _ if a.starts_with('-') => return unsupported(a),
            tok => {
                if (stop.is_some() || symmetric_other.is_some()) && (tok.contains("..") || tok.starts_with('^')) {
                    return unsupported("multiple negative revisions");
                }
                if let Some((a_rev, b_rev)) = tok.split_once("...") {
                    let left = if a_rev.is_empty() { "HEAD" } else { a_rev };
                    let right = if b_rev.is_empty() { "HEAD" } else { b_rev };
                    tips.push(right.to_string());
                    symmetric_other = Some(left.to_string());
                } else if let Some((s, e)) = tok.split_once("..") {
                    if !s.is_empty() {
                        stop = Some(s.to_string());
                    }
                    tips.push(if e.is_empty() { "HEAD".into() } else { e.to_string() });
                } else if let Some(excluded) = tok.strip_prefix('^') {
                    stop = Some(excluded.to_string());
                } else if paths.is_empty()
                    && call(
                        marker,
                        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": tok }),
                    )
                    .is_ok()
                {
                    tips.push(tok.to_string());
                } else if args[i + 1..].iter().any(|a| a == "--") || !worktree_path_exists(marker, rel_prefix, tok) {
                    eprintln!("fatal: unknown revision {tok}");
                    return 128;
                } else {
                    let qp = qualify(rel_prefix, tok);
                    if qp != "." {
                        paths.push(qp);
                    }
                }
            }
        }
        i += 1;
    }

    if tips.len() > 1 && (symmetric_other.is_some() || follow) {
        return unsupported("multiple tips with --follow or symmetric difference");
    }
    if diff_filter
        .as_deref()
        .is_some_and(|f| f.chars().any(|c| !"ACDMRTUXBacdmrtuxb".contains(c)))
    {
        eprintln!("error: invalid --diff-filter");
        return 129;
    }
    let resp = match call(
        marker,
        json!({
            "op": "log", "git_paths": true, "renames": renames,
            "workspace": marker.workspace,
            "rev": tips.first().map(String::as_str).unwrap_or("HEAD"),
            "extra_tips": tips.get(1..).unwrap_or_default(),
            "stop": stop,
            "symmetric_other": symmetric_other,
            "reverse": reverse,
            "no_merges": no_merges,
            "merges": merges_only,
            "first_parent": first_parent,
            "limit": limit,
            "skip": skip,
            "diff_filter": diff_filter,
            "grep": grep_pats,
            "author": author_pat,
            "since_ts": since_ts,
            "until_ts": until_ts,
            "ignore_case": ignore_case,
            "all_match": all_match,
            "include_files": name_only || name_status,
            "follow": follow,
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
                if !fmt.is_empty() {
                    let Some(line) = format_commit_line(fmt, c) else {
                        return unsupported(fmt);
                    };
                    if io::stdout().lock().write_all(&line).is_err() {
                        return 1;
                    }
                    if name_only || name_status {
                        println!();
                    }
                }
            } else if oneline {
                println!("{} {subject}", &oid[..oid.len().min(7)]);
            } else {
                println!("commit {oid}\nAuthor: {author}\n\n    {subject}\n");
            }
            if name_only || name_status {
                if let Some(files) = c["files"].as_array() {
                    for f in files {
                        if name_status {
                            if let Some(old) = f["old_path"].as_str() {
                                println!(
                                    "{}\t{old}\t{}",
                                    f["status"].as_str().unwrap_or("R"),
                                    f["path"].as_str().unwrap_or("")
                                );
                                continue;
                            }
                            println!(
                                "{}\t{}",
                                f["status"].as_str().unwrap_or("M"),
                                f["path"].as_str().unwrap_or("")
                            );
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
fn format_commit_line(fmt: &str, c: &Value) -> Option<Vec<u8>> {
    let oid = c["oid"].as_str().unwrap_or("");
    let tree = c["tree"].as_str().unwrap_or("");
    let subject = c["subject"].as_str().unwrap_or("");
    let message = c["message"].as_str().unwrap_or("");
    let body = message.split_once("\n\n").map(|(_, b)| b).unwrap_or("");
    let parents: Vec<&str> = c["parents"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (an, ae, at) = parse_identity(c["author"].as_str().unwrap_or(""));
    let (cn, ce, ct) = parse_identity(c["committer"].as_str().unwrap_or(""));

    let mut out = Vec::with_capacity(fmt.len() + 64);
    let bytes = fmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'%' => {
                    out.push(b'%');
                    i += 2;
                }
                b'H' => {
                    out.extend_from_slice(oid.as_bytes());
                    i += 2;
                }
                b'h' => {
                    out.extend_from_slice(oid[..oid.len().min(7)].as_bytes());
                    i += 2;
                }
                b'T' => {
                    out.extend_from_slice(tree.as_bytes());
                    i += 2;
                }
                b'x' if i + 3 < bytes.len() && bytes[i + 2..=i + 3].iter().all(u8::is_ascii_hexdigit) => {
                    out.push(u8::from_str_radix(&fmt[i + 2..i + 4], 16).unwrap());
                    i += 4;
                }
                b'a' | b'c' if matches!(bytes.get(i + 2), Some(b'i' | b'I')) => {
                    let key = if bytes[i + 1] == b'a' { "author" } else { "committer" };
                    let date = c[key]
                        .as_str()
                        .unwrap_or("")
                        .rsplit_once('>')
                        .map(|(_, d)| d.trim())
                        .unwrap_or("");
                    if let Some(t) = gix::date::parse_header(date) {
                        let pattern = if bytes[i + 2] == b'I' {
                            gix::date::time::format::ISO8601_STRICT
                        } else {
                            gix::date::time::format::ISO8601
                        };
                        out.extend_from_slice(t.format_or_unix(pattern).as_bytes());
                    }
                    i += 3;
                }
                b'P' => {
                    out.extend_from_slice(parents.join(" ").as_bytes());
                    i += 2;
                }
                b's' => {
                    out.extend_from_slice(subject.as_bytes());
                    i += 2;
                }
                b'B' => {
                    out.extend_from_slice(message.as_bytes());
                    i += 2;
                }
                b'b' => {
                    out.extend_from_slice(body.as_bytes());
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'a' if i + 2 < bytes.len() => match bytes[i + 2] {
                    b'n' => {
                        out.extend_from_slice(an.as_bytes());
                        i += 3;
                    }
                    b'e' => {
                        out.extend_from_slice(ae.as_bytes());
                        i += 3;
                    }
                    b't' => {
                        out.extend_from_slice(at.as_bytes());
                        i += 3;
                    }
                    _ => return None,
                },
                b'c' if i + 2 < bytes.len() => match bytes[i + 2] {
                    b'n' => {
                        out.extend_from_slice(cn.as_bytes());
                        i += 3;
                    }
                    b'e' => {
                        out.extend_from_slice(ce.as_bytes());
                        i += 3;
                    }
                    b't' => {
                        out.extend_from_slice(ct.as_bytes());
                        i += 3;
                    }
                    _ => return None,
                },
                _ => return None,
            }
        } else {
            let ch = fmt[i..].chars().next().unwrap();
            out.extend_from_slice(&bytes[i..i + ch.len_utf8()]);
            i += ch.len_utf8();
        }
    }
    out.push(b'\n');
    Some(out)
}

pub(super) fn handle_show(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut format: Option<String> = None;
    let mut filter = None;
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
        } else if let Some(f) = a.strip_prefix("--diff-filter=") {
            filter = Some(f);
        } else if a == "--date=raw" || a == "--no-color" {
        } else if !a.starts_with('-') {
            spec = object_spec(rel_prefix, a);
        } else {
            return unsupported(a);
        }
        i += 1;
    }

    if let Some((rev, path)) = spec.split_once(':') {
        let request = if rev.is_empty() {
            json!({ "op": "cat_file", "workspace": marker.workspace, "spec": spec, "data": true })
        } else {
            json!({ "op": "show_path", "workspace": marker.workspace, "rev": rev, "path": path })
        };
        let resp = match call(marker, request) {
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
    // Limit the walk to the selected commit. Filtering a one-entry log can
    // otherwise return the first *older* commit that happens to match.
    if let Some(f) = filter {
        log_args.push(format!("--diff-filter={f}"));
        if call(
            marker,
            json!({"op":"resolve_rev","workspace":marker.workspace,"rev":format!("{spec}^")}),
        )
        .is_ok()
        {
            log_args.push(format!("{spec}^..{spec}"));
        } else {
            log_args.push(spec.clone());
        }
    } else {
        log_args.push(spec.clone());
    }
    let rc = handle_log(marker, "", &log_args);
    if rc != 0 || no_patch || name_only || name_status {
        return rc;
    }
    let mut diff = vec!["--root".into(), "-r".into(), "-M".into(), "--no-commit-id".into(), spec];
    diff.push(if stat { "--stat".into() } else { "--patch".into() });
    if let Some(f) = filter {
        diff.push(format!("--diff-filter={f}"));
    }
    handle_diff_tree(marker, "", &diff)
}

pub(super) fn handle_cat_file(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    if args.iter().any(|a| a.starts_with("--batch")) {
        return match super::objects::cat_batch(marker, rel_prefix, args) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("fatal: cat-file: {e}");
                128
            }
        };
    }
    let [mode, spec] = args else {
        return unsupported("cat-file requires a mode and one object");
    };
    let spec = object_spec(rel_prefix, spec);
    let mode = mode.as_str();
    if !matches!(mode, "-e" | "-p" | "-t" | "-s" | "blob" | "tree" | "commit" | "tag") {
        return unsupported(mode);
    }

    let resp = match call(
        marker,
        json!({
            "op": "cat_file",
            "workspace": marker.workspace,
            "spec": spec,
            "data": !matches!(mode,"-e"|"-t"|"-s"),
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            if mode != "-e" || spec.contains(':') {
                eprintln!("fatal: {e}");
                return 128;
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
        "-p" | "blob" | "commit" | "tree" | "tag" => {
            if mode != "-p" && resp["kind"].as_str() != Some(mode) {
                eprintln!("fatal: expected {mode}, got {}", resp["kind"]);
                return 128;
            }
            if mode == "-p" && resp["kind"].as_str() == Some("tree") {
                return handle_ls_tree(marker, "", &[resp["oid"].as_str().unwrap_or("").into()]);
            }
            let Some(data) = resp["data_hex"].as_str().and_then(|h| hex_decode(h).ok()) else {
                eprintln!("fatal: missing or invalid cat-file payload");
                return 128;
            };
            if resp["size"].as_u64() != Some(data.len() as u64) || io::stdout().write_all(&data).is_err() {
                eprintln!("fatal: incomplete cat-file output");
                return 128;
            }
            0
        }
        _ => 1,
    }
}

pub(super) fn handle_ls_tree(marker: &WorkspaceMarker, prefix: &str, args: &[String]) -> i32 {
    match super::objects::ls_tree(marker, prefix, args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("fatal: ls-tree: {e}");
            128
        }
    }
}

pub(super) fn handle_merge_base(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut is_anc = false;
    let mut all = false;
    let mut revs = Vec::new();
    for a in args {
        if a == "--is-ancestor" {
            is_anc = true;
        } else if a == "--all" || a == "-a" {
            all = true;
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
            "all": all,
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
    if all {
        let arr = resp["merge_bases"].as_array().cloned().unwrap_or_default();
        if arr.is_empty() {
            return 1;
        }
        for v in arr {
            if let Some(oid) = v.as_str() {
                println!("{oid}");
            }
        }
        return 0;
    }
    match resp["merge_base"].as_str() {
        Some(oid) => {
            println!("{oid}");
            0
        }
        None => 1,
    }
}

pub(super) fn handle_rev_list(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut count_only = false;
    let mut reverse = false;
    let mut limit = u64::MAX;
    let mut tips = Vec::new();
    let mut stop: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--count" => count_only = true,
            "--merges" | "--no-merges" => (),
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
            _ if a.starts_with('-') || a.contains("...") => return unsupported(a),
            tok => {
                if stop.is_some() && (tok.contains("..") || tok.starts_with('^')) {
                    return unsupported("multiple negative revisions");
                }
                if let Some((s, e)) = tok.split_once("..") {
                    if !s.is_empty() {
                        stop = Some(s.to_string());
                    }
                    tips.push(if e.is_empty() { "HEAD" } else { e });
                } else if let Some(excluded) = tok.strip_prefix('^') {
                    stop = Some(excluded.to_string());
                } else {
                    tips.push(tok);
                }
            }
        }
        i += 1;
    }

    let resp = match call(
        marker,
        json!({
            "op": "rev_list", "git_paths":true,
            "workspace": marker.workspace,
            "rev": tips.first().copied().unwrap_or("HEAD"),
            "extra_tips": tips.get(1..).unwrap_or_default(),
            "stop": stop,
            "limit": limit,
            "count_only": count_only,
            "merges":args.iter().any(|s|s=="--merges"),"no_merges":args.iter().any(|s|s=="--no-merges"),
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

fn check_ignore_path(ws_root: &Path, prefix: &str, input: &str) -> Result<String, String> {
    if input.is_empty() || input.contains('\0') {
        return Err("invalid empty or NUL-containing pathname".into());
    }
    let (base, path) = if Path::new(input).is_absolute() {
        let relative = Path::new(input)
            .strip_prefix(ws_root)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| format!("'{input}' is outside the workspace"))?;
        ("", relative)
    } else if let Some(top) = input.strip_prefix(":/").or_else(|| input.strip_prefix(":(top)")) {
        ("", top)
    } else if input.starts_with(":(") || input.starts_with(":!") || input.starts_with(":^") {
        return Err(format!("unsupported check-ignore pathspec: {input}"));
    } else {
        (prefix, input)
    };
    let path = qualify(base, path);
    if path == ":(outside-workspace)" {
        return Err(format!("'{input}' is outside the workspace"));
    }
    Ok(path)
}

pub(super) fn handle_check_ignore(ws_root: &Path, marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let (mut verbose, mut quiet, mut stdin, mut no_index, mut non_matching, mut nul) =
        (false, false, false, false, false, false);
    let mut paths = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => {
                paths.extend(iter.map(String::as_str));
                break;
            }
            "--verbose" | "--no-verbose" => verbose = arg == "--verbose",
            "--quiet" | "--no-quiet" => quiet = arg == "--quiet",
            "--stdin" | "--no-stdin" => stdin = arg == "--stdin",
            "--no-index" | "--index" => no_index = arg == "--no-index",
            "--non-matching" | "--no-non-matching" => non_matching = arg == "--non-matching",
            s if s.starts_with('-') && s != "-" => {
                for c in s[1..].chars() {
                    match c {
                        'v' => verbose = true,
                        'q' => quiet = true,
                        'n' => non_matching = true,
                        'z' => nul = true,
                        _ => {
                            eprintln!("error: unknown check-ignore option: {s}");
                            return 129;
                        }
                    }
                }
            }
            path => paths.push(path),
        }
    }
    if stdin != paths.is_empty() {
        eprintln!("fatal: specify either pathnames or --stdin");
        return 128;
    }
    if (quiet && (verbose || paths.len() > 1)) || (non_matching && !verbose) || (nul && !stdin) {
        eprintln!("fatal: use -q for one path without -v, -n only with -v, and -z only with --stdin");
        return 128;
    }

    let mut out = io::stdout().lock();
    let mut query = |inputs: &[&str]| -> io::Result<bool> {
        let paths = inputs
            .iter()
            .map(|input| check_ignore_path(ws_root, rel_prefix, input).map_err(io::Error::other))
            .collect::<io::Result<Vec<_>>>()?;
        let resp = super::call_io(
            marker,
            json!({ "op": "check_ignore", "workspace": marker.workspace, "paths": paths,
                "git_paths": true, "no_index": no_index, "verbose": verbose }),
        )?;
        let matches = resp["matched"]
            .as_array()
            .ok_or_else(|| io::Error::other("missing check-ignore results"))?;
        let mut rows = matches.iter().peekable();
        for (index, path) in inputs.iter().enumerate() {
            let row = rows.next_if(|row| row["index"].as_u64() == Some(index as u64));
            if quiet || (row.is_none() && !non_matching) {
                continue;
            }
            if verbose {
                let (source, line, pattern) = if let Some(m) = row {
                    (
                        m["source"]
                            .as_str()
                            .ok_or_else(|| io::Error::other("missing rule source"))?,
                        m["line"]
                            .as_u64()
                            .ok_or_else(|| io::Error::other("missing rule line"))?
                            .to_string(),
                        m["pattern"]
                            .as_str()
                            .ok_or_else(|| io::Error::other("missing rule pattern"))?,
                    )
                } else {
                    ("", String::new(), "")
                };
                if nul {
                    write!(out, "{source}\0{line}\0{pattern}\0")?;
                } else {
                    write!(
                        out,
                        "{}:{line}:{pattern}\t",
                        gix::quote::ansi_c::quote(source.as_bytes().into())
                    )?;
                }
            }
            if nul {
                write!(out, "{path}\0")?;
            } else {
                writeln!(out, "{}", gix::quote::ansi_c::quote(path.as_bytes().into()))?;
            }
        }
        if rows.next().is_some() {
            return Err(io::Error::other("invalid check-ignore result order"));
        }
        out.flush()?;
        Ok(!matches.is_empty())
    };

    // Git's --stdin supports a long-lived request/response stream. Return
    // each result before waiting for another input record.
    let result = (|| -> io::Result<bool> {
        if !stdin {
            return query(&paths);
        }
        let mut any = false;
        for record in io::stdin().lock().split(if nul { 0 } else { b'\n' }) {
            let mut bytes = record?;
            if !nul && bytes.starts_with(b"\"") {
                let (decoded, _) = gix::quote::ansi_c::undo(bytes.as_slice().into()).map_err(io::Error::other)?;
                bytes = decoded.to_vec();
            }
            let path = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
            any |= query(&[path])?;
        }
        Ok(any)
    })();
    match result {
        Ok(any) => i32::from(!any),
        Err(e) => {
            eprintln!("fatal: {e}");
            128
        }
    }
}

pub(super) fn handle_symbolic_ref(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let quiet = args.iter().any(|a| a == "-q" || a == "--quiet");
    let short = args.iter().any(|a| a == "--short");
    if let Ok(v) = call(
        marker,
        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": "HEAD" }),
    ) {
        if let Some(tr) = v["target_ref"].as_str() {
            if short {
                println!("{}", tr.strip_prefix("refs/heads/").unwrap_or(tr));
            } else {
                println!("{tr}");
            }
            return 0;
        }
    }
    if !quiet {
        eprintln!("fatal: ref HEAD is not a symbolic ref");
    }
    1
}

pub(super) fn handle_branch(marker: &WorkspaceMarker, args: &[String], allow_writes: bool) -> i32 {
    let mut show_current = false;
    let mut list_mode = false;
    let mut is_write = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--show-current" => show_current = true,
            "--list" | "-l" => list_mode = true,
            "--no-color" | "--color=never" => {}
            "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose" | "--color" | "--abbrev"
            | "--no-abbrev" | "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at"
            | "--sort" | "--format" => return unsupported(a),
            _ if a.starts_with("--contains=")
                || a.starts_with("--no-contains=")
                || a.starts_with("--merged=")
                || a.starts_with("--no-merged=")
                || a.starts_with("--points-at=")
                || a.starts_with("--sort=")
                || a.starts_with("--format=")
                || a.starts_with("--color=")
                || a.starts_with("--abbrev=") =>
            {
                return unsupported(a)
            }
            "-d" | "-D" | "--delete" | "-m" | "-M" | "--move" | "-c" | "-C" | "--copy" | "-f"
            | "--force" | "-u" | "--set-upstream-to" | "--unset-upstream" | "--edit-description" => {
                is_write = true;
            }
            _ if a.starts_with("--set-upstream-to=") => is_write = true,
            _ if !a.starts_with('-') => {
                if !list_mode {
                    is_write = true;
                } else {
                    return unsupported(a);
                }
            }
            _ => return unsupported(a),
        }
        i += 1;
    }

    if is_write {
        if allow_writes {
            return write::handle_branch_write(marker, args);
        }
        block_write("branch", "giv workspaces do not mutate shared refs; use `giv` commands");
    }

    let current_ref = call(
        marker,
        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": "HEAD" }),
    )
    .ok()
    .and_then(|v| v["target_ref"].as_str().map(str::to_string));

    if show_current {
        if let Some(tr) = current_ref {
            println!("{}", tr.strip_prefix("refs/heads/").unwrap_or(&tr));
        }
        return 0;
    }

    if let Ok(v) = call(marker, json!({ "op": "refs" })) {
        if let Some(obj) = v["refs"].as_object() {
            for k in obj.keys() {
                if let Some(b) = k.strip_prefix("refs/heads/") {
                    let prefix = if current_ref.as_deref() == Some(k.as_str()) {
                        "* "
                    } else {
                        "  "
                    };
                    println!("{prefix}{b}");
                }
            }
        }
    }
    0
}

pub(super) fn handle_show_ref(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut verify = false;
    let mut quiet = false;
    let mut hash = false;
    let mut heads = false;
    let mut tags = false;
    let mut patterns = Vec::new();
    for a in args {
        match a.as_str() {
            "--verify" => verify = true,
            "--quiet" | "-q" => quiet = true,
            "--hash" | "-s" => hash = true,
            "--heads" | "--branches" => heads = true,
            "--tags" => tags = true,
            "--" => (),
            x if x.starts_with('-') => return unsupported(x),
            x => patterns.push(x),
        }
    }
    if verify && patterns.is_empty() {
        return unsupported("show-ref --verify requires a ref");
    }
    let response = match call(marker, json!({"op":"refs"})) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let Some(refs) = response["refs"].as_object() else {
        return 128;
    };
    if verify && patterns.iter().any(|p| !refs.contains_key(*p)) {
        return 1;
    }
    let mut matched = false;
    for (k, v) in refs {
        if (heads || tags) && !((heads && k.starts_with("refs/heads/")) || (tags && k.starts_with("refs/tags/"))) {
            continue;
        }
        if !patterns.is_empty()
            && !patterns
                .iter()
                .any(|p| k == p || (!verify && k.ends_with(&format!("/{p}"))))
        {
            continue;
        }
        matched = true;
        if !quiet {
            let Some(oid) = v.as_str() else {
                return 128;
            };
            if hash {
                println!("{oid}");
            } else {
                println!("{oid} {k}");
            }
        }
    }
    if matched {
        0
    } else {
        1
    }
}

pub(super) fn handle_for_each_ref(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut format: Option<String> = None;
    let mut prefixes: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(f) = a.strip_prefix("--format=") {
            format = Some(f.to_string());
        } else if a == "--format" {
            if let Some(f) = args.get(i + 1) {
                format = Some(f.clone());
                i += 1;
            } else {
                return unsupported(a);
            }
        } else if a == "--sort=refname" {
        } else if !a.starts_with('-') {
            prefixes.push(a.to_string());
        } else {
            return unsupported(a);
        }
        i += 1;
    }

    if let Some(fmt) = &format {
        let mut check = fmt.clone();
        for atom in [
            "%(refname:short)",
            "%(refname)",
            "%(objectname:short)",
            "%(objectname)",
            "%(objecttype)",
        ] {
            check = check.replace(atom, "");
        }
        if check.contains('%') {
            return unsupported(fmt);
        }
    }
    let Ok(v) = call(marker, json!({ "op": "refs" })) else {
        return 128;
    };
    let Some(obj) = v["refs"].as_object() else {
        return 0;
    };
    for (k, val) in obj {
        if !prefixes.is_empty()
            && !prefixes.iter().any(|p| {
                k == p
                    || k.starts_with(&format!("{}/", p.trim_end_matches('/')))
                    || crate::pathspec::wild(p, k, gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL)
            })
        {
            continue;
        }
        let oid = val.as_str().unwrap_or("");
        let short_name = k
            .strip_prefix("refs/heads/")
            .or_else(|| k.strip_prefix("refs/tags/"))
            .or_else(|| k.strip_prefix("refs/remotes/"))
            .unwrap_or(k);
        if let Some(ref fmt) = format {
            let line = fmt
                .replace("%(refname:short)", short_name)
                .replace("%(refname)", k)
                .replace("%(objectname:short)", &oid[..oid.len().min(7)])
                .replace("%(objectname)", oid)
                .replace("%(objecttype)", "commit");
            println!("{line}");
        } else {
            println!("{oid} commit\t{k}");
        }
    }
    0
}

pub(super) fn handle_tag(marker: &WorkspaceMarker, args: &[String], allow_writes: bool) -> i32 {
    let mut force = false;
    let mut list_mode = args.is_empty();
    let mut delete_mode = false;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-l" | "--list" => list_mode = true,
            "-d" | "--delete" => delete_mode = true,
            "-f" | "--force" => force = true,
            "-a" | "--annotate" | "-s" | "--sign" | "-m" | "--message" => return unsupported(a),
            _ if a.starts_with('-') => return unsupported(a),
            v => pos.push(v.to_string()),
        }
        i += 1;
    }

    if delete_mode || (!list_mode && !pos.is_empty()) {
        if !allow_writes {
            block_write("tag", "creating or deleting tags is disabled in agent workspaces");
        }
        if delete_mode {
            for tag in pos {
                let ref_name = format!("refs/tags/{tag}");
                if let Err(e) = call(marker, json!({ "op": "ref_del", "name": ref_name })) {
                    eprintln!("error: {e}");
                    return 1;
                }
                println!("Deleted tag '{tag}'");
            }
            return 0;
        }
        let tag = &pos[0];
        let rev = pos.get(1).map(String::as_str).unwrap_or("HEAD");
        let oid = match call(
            marker,
            json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": rev }),
        ) {
            Ok(v) => v["oid"].as_str().unwrap_or("").to_string(),
            Err(e) => {
                eprintln!("fatal: {e}");
                return 128;
            }
        };
        if let Err(e) = call(
            marker,
            json!({ "op": if force { "ref_set" } else { "ref_create" }, "name": format!("refs/tags/{tag}"), "oid": oid }),
        ) {
            eprintln!("fatal: {e}");
            return 128;
        }
        return 0;
    }

    let Ok(v) = call(marker, json!({ "op": "refs" })) else {
        return 128;
    };
    if let Some(obj) = v["refs"].as_object() {
        for k in obj.keys() {
            if let Some(t) = k.strip_prefix("refs/tags/") {
                if pos.is_empty() || pos.iter().any(|p| t.contains(p.trim_matches('*'))) {
                    println!("{t}");
                }
            }
        }
    }
    0
}

pub(super) fn handle_describe(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut abbrev: u64 = 7;
    let mut long = false;
    let mut always = false;
    let mut dirty_suffix: Option<String> = None;
    let mut rev = "HEAD".to_string();
    let mut named_rev = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--tags" => {}
            "--all" | "--first-parent" | "--exact-match" => return unsupported(a),
            "--long" => long = true,
            "--always" => always = true,
            "--dirty" => dirty_suffix = Some("-dirty".into()),
            _ if a.starts_with("--dirty=") => {
                dirty_suffix = Some(a["--dirty=".len()..].to_string());
            }
            _ if a.starts_with("--abbrev=") => {
                let Ok(n) = a["--abbrev=".len()..].parse() else {
                    return unsupported(a);
                };
                abbrev = n;
            }
            "--abbrev" => {
                let Some(n) = args.get(i + 1).and_then(|s| s.parse().ok()) else {
                    return unsupported("--abbrev requires a numeric value");
                };
                abbrev = n;
                i += 1;
            }
            "--match" | "--exclude" | "--candidates" => return unsupported(a),
            _ if a.starts_with("--match=") || a.starts_with("--exclude=") => return unsupported(a),
            _ if a.starts_with('-') => return unsupported(a),
            _ if named_rev => return unsupported("multiple revisions"),
            v => {
                rev = v.to_string();
                named_rev = true;
            }
        }
        i += 1;
    }

    let resp = match call(
        marker,
        json!({
            "op": "describe",
            "workspace": marker.workspace,
            "rev": rev,
            "abbrev": abbrev,
            "long": long,
            "always": always,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let mut desc = resp["describe"].as_str().unwrap_or("").to_string();
    if let Some(suffix) = dirty_suffix {
        if let Ok(st) = call(marker, json!({ "op": "ws_status", "name": marker.workspace })) {
            let dirty = st["entries"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|e| matches!(e["kind"].as_str(), Some("modified" | "deleted" | "added")))
            });
            if dirty {
                desc.push_str(&suffix);
            }
        }
    }
    println!("{desc}");
    0
}

pub(super) fn handle_blame(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut start_line: Option<u64> = None;
    let mut end_line: Option<u64> = None;
    let mut porcelain = false;
    let mut pos = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            pos.push(a.to_string());
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "--porcelain" | "--line-porcelain" => porcelain = true,
            "-L" => {
                let Some(spec) = args.get(i + 1) else {
                    return unsupported("-L requires a line range");
                };
                let Some((s, e)) = spec.split_once(',') else {
                    return unsupported("-L range");
                };
                let Some(start) = s.parse::<u64>().ok() else {
                    return unsupported("-L range");
                };
                let Some(end) = (if let Some(rel) = e.strip_prefix('+') {
                    rel.parse::<u64>()
                        .ok()
                        .map(|d| start.saturating_add(d.saturating_sub(1)))
                } else {
                    e.parse::<u64>().ok()
                }) else {
                    return unsupported("-L range");
                };
                start_line = Some(start);
                end_line = Some(end);
                i += 1;
            }
            _ if a.starts_with("-L") => {
                let spec = &a[2..];
                let Some((s, e)) = spec.split_once(',') else {
                    return unsupported(a);
                };
                let Some(start) = s.parse::<u64>().ok() else {
                    return unsupported(a);
                };
                let Some(end) = e.parse::<u64>().ok() else {
                    return unsupported(a);
                };
                start_line = Some(start);
                end_line = Some(end);
            }
            _ if a.starts_with('-') => return unsupported(a),
            v => pos.push(v.to_string()),
        }
        i += 1;
    }

    let (rev, raw_path) = match pos.len() {
        0 => {
            eprintln!("fatal: git blame requires a path");
            return 128;
        }
        1 => ("HEAD", pos[0].as_str()),
        _ => (pos[0].as_str(), pos[1].as_str()),
    };
    let path = qualify_path(rel_prefix, raw_path);

    let resp = match call(
        marker,
        json!({
            "op": "blame",
            "workspace": marker.workspace,
            "rev": rev,
            "path": path,
            "start_line": start_line,
            "end_line": end_line,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };

    if let Some(lines) = resp["lines"].as_array() {
        let mut out = io::stdout().lock();
        for l in lines {
            let oid = l["commit"].as_str().unwrap_or("");
            let author = l["author"].as_str().unwrap_or("");
            let ts = l["timestamp"].as_i64().unwrap_or(0);
            let line_no = l["line_no"].as_u64().unwrap_or(0);
            let orig_no = l["orig_line_no"].as_u64().unwrap_or(line_no);
            let text = l["text"].as_str().unwrap_or("");
            if porcelain {
                let _ = writeln!(out, "{oid} {orig_no} {line_no} 1");
                let _ = writeln!(out, "author {author}");
                let _ = writeln!(out, "author-time {ts}");
                let _ = writeln!(out, "\t{text}");
            } else {
                let short = &oid[..oid.len().min(8)];
                let _ = writeln!(out, "{short} ({author:16} {ts} {line_no:4}) {text}");
            }
        }
    }
    0
}

pub(super) fn handle_config(args: &[String], allow_writes: bool) -> i32 {
    let mut is_list = false;
    let mut is_get = false;
    let mut write_flag = false;
    let mut pos: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--list" | "-l" => is_list = true,
            "--get" | "--get-all" => is_get = true,
            "--unset" | "--unset-all" | "--add" | "--replace-all" | "--remove-section" | "--rename-section" | "-e"
            | "--edit" => {
                write_flag = true;
            }
            "--local" | "--global" | "--system" | "--worktree" | "--show-origin" | "--show-scope" | "--null" | "-z"
            | "--bool" | "--int" | "--path" | "--default" | "--get-regexp" | "-f" | "--file" | "--blob" => {
                return unsupported(a)
            }
            _ if a.starts_with('-') => return unsupported(a),
            _ => pos.push(a),
        }
        i += 1;
    }
    if write_flag || pos.len() > 1 {
        block_write(
            "config",
            "writing shared .git/config is blocked in giv (prevents core.bare/user.name corruption)",
        );
    }
    let (user_name, user_email) = if allow_writes {
        let full = detect_git_author();
        let (n, rest) = full.split_once('<').unwrap_or((full.as_str(), "user@giv.local>"));
        (n.trim().to_string(), rest.trim_end_matches('>').trim().to_string())
    } else {
        ("giv-agent".to_string(), "agent@giv.local".to_string())
    };
    if is_list {
        println!("core.bare=false");
        println!("core.repositoryformatversion=0");
        println!("user.name={user_name}");
        println!("user.email={user_email}");
        return 0;
    }
    if is_get || pos.len() == 1 {
        let key = pos.first().copied().unwrap_or("");
        match key {
            "core.bare" => {
                println!("false");
                return 0;
            }
            "user.name" => {
                println!("{user_name}");
                return 0;
            }
            "user.email" => {
                println!("{user_email}");
                return 0;
            }
            _ => return 1,
        }
    }
    block_write(
        "config",
        "writing shared .git/config is blocked in giv (prevents core.bare/user.name corruption)",
    );
}

pub(super) fn open_marker_store(marker: &WorkspaceMarker) -> Result<crate::store::ObjectStore, String> {
    let repo_dir = Path::new(&marker.repo);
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

pub(super) fn handle_archive(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut prefix = String::new();
    let mut output_file: Option<String> = None;
    let mut positional = Vec::new();
    let mut i = 0;
    let mut after_dd = false;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            positional.push(a.to_string());
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "--format=tar" => {}
            _ if a.starts_with("--format=") => return unsupported(a),
            "--format" => {
                if args.get(i + 1).map(String::as_str) != Some("tar") {
                    return unsupported("archive formats other than tar");
                }
                i += 1;
            }
            "--prefix" => {
                let Some(p) = args.get(i + 1) else {
                    return unsupported("--prefix requires a value");
                };
                prefix = p.clone();
                i += 1;
            }
            _ if a.starts_with("--prefix=") => prefix = a["--prefix=".len()..].to_string(),
            "-o" | "--output" => {
                let Some(p) = args.get(i + 1) else {
                    return unsupported("--output requires a path");
                };
                output_file = Some(p.clone());
                i += 1;
            }
            _ if a.starts_with("--output=") => output_file = Some(a["--output=".len()..].to_string()),
            _ if a.starts_with('-') => return unsupported(a),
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

pub(super) fn handle_count_objects(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let verbose =
        args.iter().any(|a| a.contains('v') && a.starts_with('-')) || args.iter().any(|a| a == "--verbose");
    let human = args.iter().any(|a| a.contains('H') && a.starts_with('-'))
        || args.iter().any(|a| a == "--human-readable");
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

pub(super) fn handle_grep(
    ws_root: &Path,
    rel_prefix: &str,
    marker: &WorkspaceMarker,
    args: &[String],
) -> i32 {
    let mut line_numbers = false;
    let mut ignore_case = false;
    let mut files_only = false;
    let mut count_only = false;
    let mut quiet = false;
    let mut only_matching = false;
    let mut fixed = false;
    let mut no_filename = false;
    let mut invert_match = false;
    let mut word_regexp = false;
    let mut skip_binary = false;
    let mut patterns: Vec<String> = Vec::new();
    let mut pos: Vec<String> = Vec::new();
    let mut pathspecs: Vec<String> = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            pathspecs.push(qualify(rel_prefix, a));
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
            "-o" | "--only-matching" => only_matching = true,
            "-F" | "--fixed-strings" => fixed = true,
            "-v" | "--invert-match" => invert_match = true,
            "-w" | "--word-regexp" => word_regexp = true,
            "-E" | "--extended-regexp" | "-G" | "--basic-regexp" => {}
            "-I" => skip_binary = true,
            "-h" => no_filename = true,
            "--no-color" | "--color=never" => (),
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
                        'o' => only_matching = true,
                        'E' | 'G' => (),
                        'I' => skip_binary = true,
                        _ => return unsupported(a),
                    }
                }
            }
            _ if a.starts_with('-') => return unsupported(a),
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

    let mut rev: Option<String> = None;
    for tok in pos_iter {
        if rev.is_none() && (after_dd || pathspecs.is_empty()) {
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
        if after_dd {
            eprintln!("fatal: unable to resolve revision: {tok}");
            return 128;
        }
        pathspecs.push(qualify(rel_prefix, &tok));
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
    let re = match regex::RegexBuilder::new(&combined)
        .case_insensitive(ignore_case)
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("fatal: invalid grep pattern: {e}");
            return 128;
        }
    };

    let Ok(ps) = Paths::new(&pathspecs) else {
        return unsupported("grep pathspec");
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
        match store.list_files_for_literal_prefixes(&tree_oid, &pathspecs, &mut files) {
            Ok(true) => {}
            Ok(false) => {
                if store.list_files_shallow(&tree_oid, b"", &mut files).is_err() {
                    return 128;
                }
            }
            Err(_) => return 128,
        }
        for (p_bytes, entry) in files {
            let p = String::from_utf8_lossy(&p_bytes);
            if !ps.matches(&p) {
                continue;
            }
            if !matches!(
                entry.kind,
                crate::store::EntryKind::File | crate::store::EntryKind::Exec
            ) {
                continue;
            }
            let data = match store.blob(&entry.oid) {
                Ok(data) => data,
                Err(e) => {
                    eprintln!("fatal: {p}: {e}");
                    return 128;
                }
            };
            if skip_binary && data.iter().take(8000).any(|&b| b == 0) {
                continue;
            }
            let display = if no_filename {
                String::new()
            } else {
                format!("{rev_spec}:{}", relative_name(rel_prefix, &p))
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
                only_matching,
                &mut out,
            ) {
                any_match = true;
                if quiet {
                    return 0;
                }
            }
        }
    } else {
        let resp = match call(
            marker,
            json!({ "op": "ls_files","git_paths":true, "workspace": marker.workspace, "paths": pathspecs }),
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
                let path = ws_root.join(p);
                let data = match fs::symlink_metadata(&path) {
                    Ok(st) if !st.file_type().is_file() => continue,
                    Ok(_) => fs::read(&path),
                    Err(e) => Err(e),
                };
                let data = match data {
                    Ok(bytes) => bytes,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        eprintln!("fatal: {p}: {e}");
                        return 128;
                    }
                };
                if skip_binary && data.iter().take(8000).any(|&b| b == 0) {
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
                    only_matching,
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
    only_matching: bool,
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
                if data.iter().take(8000).any(|&b| b == 0) {
                    let _ = writeln!(out, "Binary file {label} matches");
                    return true;
                }
                let mut emit = |part: &str| {
                    if !label.is_empty() {
                        let _ = write!(out, "{label}:");
                    }
                    if line_numbers {
                        let _ = write!(out, "{}:", idx + 1);
                    }
                    let _ = writeln!(out, "{part}");
                };
                if only_matching {
                    for m in re.find_iter(line).filter(|m| !m.is_empty()) {
                        emit(m.as_str());
                    }
                } else {
                    emit(line);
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

pub(super) fn handle_remote(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let cfg = read_repo_config(marker);
    let url = cfg
        .as_ref()
        .and_then(|v| {
            v.get("git_remote")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    v.get("base_git_dir")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                })
        })
        .map(str::to_string);

    let verbose = args.iter().any(|a| a == "-v" || a == "--verbose");
    let first_pos = args.iter().find(|a| !a.starts_with('-')).map(String::as_str);

    match first_pos {
        None => {
            if let Some(u) = url {
                if verbose {
                    println!("origin\t{u} (fetch)");
                    println!("origin\t{u} (push)");
                } else {
                    println!("origin");
                }
            }
            0
        }
        Some("get-url") => {
            let name = args
                .iter()
                .filter(|a| !a.starts_with('-'))
                .nth(1)
                .map(String::as_str)
                .unwrap_or("origin");
            if name == "origin" {
                if let Some(u) = url {
                    println!("{u}");
                    return 0;
                }
            }
            eprintln!("error: No such remote '{name}'");
            2
        }
        Some("show") => {
            if let Some(u) = url {
                println!("* remote origin");
                println!("  Fetch URL: {u}");
                println!("  Push  URL: {u}");
                0
            } else {
                eprintln!("fatal: no remote configured for this giv repo");
                128
            }
        }
        Some(other) => {
            block_write(
                &format!("remote {other}"),
                "remotes are configured on the backing git repository or giv repo config.json",
            );
        }
    }
}

pub(super) fn handle_reflog(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut limit = 50u64;
    let mut action_seen = false;
    let mut after_dd = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            if a != "HEAD" && a != "@" {
                return unsupported("reflog revisions other than HEAD");
            }
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "show" if !action_seen => action_seen = true,
            "-n" | "--max-count" => {
                let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) else {
                    return unsupported("reflog --max-count requires a number");
                };
                limit = v;
                i += 1;
            }
            _ if a.starts_with("-n") => {
                let Ok(v) = a[2..].parse() else { return unsupported(a) };
                limit = v;
            }
            _ if a.starts_with("--max-count=") => {
                let Ok(v) = a["--max-count=".len()..].parse() else {
                    return unsupported(a);
                };
                limit = v;
            }
            _ if a.starts_with('-') && a[1..].bytes().all(|b| b.is_ascii_digit()) && a.len() > 1 => {
                let Ok(v) = a[1..].parse() else { return unsupported(a) };
                limit = v;
            }
            "HEAD" | "@" => {}
            _ => return unsupported(a),
        }
        i += 1;
    }
    // Prefer daemon op-log (exact ref movement history); fall back to commit log on restricted worker sockets.
    if let Ok(resp) = call(marker, json!({ "op": "op_log", "limit": limit })) {
        if let Some(ops) = resp["ops"].as_array() {
            let mut out = io::stdout().lock();
            for (idx, op) in ops.iter().enumerate() {
                let to_oid = op["after_oid"]
                    .as_str()
                    .or_else(|| op["before_oid"].as_str())
                    .unwrap_or("0000000");
                let short = &to_oid[..to_oid.len().min(7)];
                let kind = op["kind"].as_str().unwrap_or("op");
                let rname = op["ref_name"].as_str().unwrap_or("HEAD");
                let actor = op["actor"].as_str().unwrap_or("");
                let _ = writeln!(out, "{short} HEAD@{{{idx}}}: {kind} ({rname} by {actor})");
            }
            return 0;
        }
    }
    let resp = match call(
        marker,
        json!({ "op": "log", "workspace": marker.workspace, "rev": "HEAD", "limit": limit }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let mut out = io::stdout().lock();
    if let Some(commits) = resp["commits"].as_array() {
        for (idx, c) in commits.iter().enumerate() {
            let oid = c["oid"].as_str().unwrap_or("0000000");
            let short = &oid[..oid.len().min(7)];
            let subj = c["subject"].as_str().unwrap_or("");
            let _ = writeln!(out, "{short} HEAD@{{{idx}}}: commit: {subj}");
        }
    }
    0
}

pub(super) fn handle_shortlog(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut summary = false;
    let mut numbered = false;
    let mut email = false;
    let mut use_committer = false;
    let mut limit = 5000u64;
    let mut rev = "HEAD".to_string();
    let mut stop: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-s" | "--summary" => summary = true,
            "-n" | "--numbered" => numbered = true,
            "-e" | "--email" => email = true,
            "-c" | "--committer" => use_committer = true,
            "--max-count" => {
                if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                    limit = v;
                    i += 1;
                }
            }
            _ if a.starts_with('-') && !a.starts_with("--") && a.len() > 2 => {
                for ch in a[1..].chars() {
                    match ch {
                        's' => summary = true,
                        'n' => numbered = true,
                        'e' => email = true,
                        'c' => use_committer = true,
                        _ => return unsupported(a),
                    }
                }
            }
            _ if a.starts_with('-') => return unsupported(a),
            tok => {
                if let Some((s, e)) = tok.split_once("..") {
                    if !s.is_empty() {
                        stop = Some(s.to_string());
                    }
                    rev = if e.is_empty() { "HEAD".into() } else { e.to_string() };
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
            "op": "log",
            "workspace": marker.workspace,
            "rev": rev,
            "stop": stop,
            "limit": limit,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };

    let mut by_author: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    if let Some(commits) = resp["commits"].as_array() {
        for c in commits {
            let ident = c[if use_committer { "committer" } else { "author" }]
                .as_str()
                .unwrap_or("unknown");
            let key = if email {
                ident
                    .find('>')
                    .map(|pos| ident[..=pos].trim().to_string())
                    .unwrap_or_else(|| ident.to_string())
            } else {
                ident
                    .find('<')
                    .map(|pos| ident[..pos].trim().to_string())
                    .unwrap_or_else(|| ident.to_string())
            };
            let subj = c["subject"].as_str().unwrap_or("").to_string();
            by_author.entry(key).or_default().push(subj);
        }
    }
    let mut rows: Vec<(String, Vec<String>)> = by_author.into_iter().collect();
    if numbered {
        rows.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    }
    let mut out = io::stdout().lock();
    for (author, subjects) in rows {
        if summary {
            let _ = writeln!(out, "{:6}\t{author}", subjects.len());
        } else {
            let _ = writeln!(out, "{author} ({}):", subjects.len());
            for s in subjects {
                let _ = writeln!(out, "      {s}");
            }
            let _ = writeln!(out);
        }
    }
    0
}

pub(super) fn handle_diff_tree(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut mode = "raw";
    let mut no_id = false;
    let mut nul = false;
    let mut stdin = false;
    let mut root = false;
    let mut recursive = false;
    let mut quiet = false;
    let mut exit_code = false;
    let mut renames = false;
    let mut filter = "";
    let mut revs = Vec::new();
    let mut paths = Vec::new();
    let mut after_dd = false;
    for a in args {
        if after_dd {
            paths.push(qualify(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "--no-commit-id" => no_id = true,
            "--stdin" => stdin = true,
            "--root" => root = true,
            "-r" => recursive = true,
            "-z" => nul = true,
            "--name-only" => mode = "name_only",
            "--name-status" => mode = "name_status",
            "--raw" => mode = "raw",
            "--stat" => mode = "stat",
            "--shortstat" => mode = "shortstat",
            "--numstat" => mode = "numstat",
            "-p" | "--patch" => mode = "patch",
            "--quiet" => quiet = true,
            "--exit-code" => exit_code = true,
            "--no-renames" => renames = false,
            "-M" | "--find-renames" => renames = true,
            "--full-index" | "--no-abbrev" | "--no-color" => (),
            _ if a.starts_with("--diff-filter=") => filter = &a["--diff-filter=".len()..],
            _ if a.starts_with('-') => return unsupported(a),
            rev => revs.push(rev.to_owned()),
        }
    }
    if filter.chars().any(|c| !"ACDMRTUXBacdmrtuxb".contains(c)) {
        return unsupported("invalid --diff-filter");
    }
    if !recursive && mode != "patch" {
        return unsupported("non-recursive diff-tree (use -r)");
    }
    if (stdin && !revs.is_empty()) || (!stdin && !(1..=2).contains(&revs.len())) {
        return unsupported("diff-tree requires --stdin or one or two revisions");
    }
    if mode == "patch" && args.iter().take_while(|s| *s != "--").any(|s| s == "--full-index") {
        mode = "patch_full";
    }
    if nul && mode == "raw" {
        mode = "raw_z";
    }
    let mut changed = false;
    let mut emit = |first: &str, second: Option<&str>| -> Result<(), String> {
        let (base, tip, empty) = if let Some(other) = second {
            (first.to_owned(), other.to_owned(), false)
        } else {
            let log = call(
                marker,
                json!({"op":"log","workspace":marker.workspace,"rev":first,"limit":1}),
            )?;
            let commit = &log["commits"][0];
            let oid = commit["oid"].as_str().ok_or("missing commit")?;
            let parents = commit["parents"].as_array().ok_or("missing parents")?;
            if parents.len() > 1 || (parents.is_empty() && !root) {
                return Ok(());
            }
            let parent = parents.first().and_then(Value::as_str).unwrap_or(oid);
            (parent.to_owned(), oid.to_owned(), parents.is_empty())
        };
        let resp = call(
            marker,
            json!({
                "op":"diff", "workspace":marker.workspace, "rev_a":base, "rev_b":tip,
                "mode":mode, "paths":paths, "git_paths":true, "empty_base":empty,
                "diff_filter":filter, "renames":renames
            }),
        )?;
        if !resp["changed"].as_bool().ok_or("invalid diff response")? {
            return Ok(());
        }
        changed = true;
        if quiet {
            return Ok(());
        }
        let mut out = io::stdout().lock();
        if second.is_none() && !no_id {
            writeln!(out, "{tip}").map_err(|e| e.to_string())?;
        }
        write_diff(&mut out, &resp, mode, nul).map_err(|e| e.to_string())
    };
    let result = if stdin {
        io::stdin().lock().lines().try_for_each(|line| {
            let line = line.map_err(|e| e.to_string())?;
            if crate::oid::Oid::from_hex(&line).is_err() {
                return Err("diff-tree --stdin expects one full commit ID per line".into());
            }
            emit(&line, None)
        })
    } else {
        emit(&revs[0], revs.get(1).map(String::as_str))
    };
    if let Err(e) = result {
        eprintln!("fatal: {e}");
        return 128;
    }
    i32::from((quiet || exit_code) && changed)
}

pub(super) fn handle_ls_remote(marker: &WorkspaceMarker, args: &[String], full_args: &[String]) -> i32 {
    let mut heads_only = false;
    let mut tags_only = false;
    let mut pos: Vec<&str> = Vec::new();
    let mut unsupported_option: Option<&str> = None;
    for a in args {
        match a.as_str() {
            "--heads" | "-h" => heads_only = true,
            "--tags" | "-t" => tags_only = true,
            _ if a.starts_with('-') => {
                unsupported_option.get_or_insert(a);
            }
            tok => pos.push(tok),
        }
    }
    let remote = pos.first().copied().unwrap_or(".");
    if remote != "." && !remote.is_empty() {
        // External URL, local path outside workspace, or remote name -> pass through to real git.
        if remote.contains("://") || remote.contains('@') || std::path::Path::new(remote).exists() {
            super::passthrough_real_git(full_args);
        }
        if remote == "origin" {
            if let Some(option) = unsupported_option {
                return unsupported(option);
            }
            if let Some(cfg) = read_repo_config(marker) {
                if let Some(url) = cfg.get("git_remote").and_then(Value::as_str).filter(|u| !u.is_empty()) {
                    let mut rewritten = vec!["ls-remote".to_string()];
                    if heads_only {
                        rewritten.push("--heads".into());
                    }
                    if tags_only {
                        rewritten.push("--tags".into());
                    }
                    rewritten.push(url.to_string());
                    for p in pos.iter().skip(1) {
                        rewritten.push((*p).to_string());
                    }
                    super::passthrough_real_git(&rewritten);
                }
            }
        }
        eprintln!("fatal: '{remote}' does not appear to be a git repository");
        return 128;
    }
    if let Some(option) = unsupported_option {
        return unsupported(option);
    }
    let patterns = &pos[1.min(pos.len())..];
    let resp = match call(marker, json!({ "op": "refs" })) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let mut out = io::stdout().lock();
    if !heads_only && !tags_only {
        if let Ok(hr) = call(
            marker,
            json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": "HEAD" }),
        ) {
            if let Some(oid) = hr["oid"].as_str() {
                if patterns.is_empty() || patterns.iter().any(|p| *p == "HEAD") {
                    let _ = writeln!(out, "{oid}\tHEAD");
                }
            }
        }
    }
    if let Some(refs) = resp["refs"].as_object() {
        for (rname, oid_v) in refs {
            if heads_only && !rname.starts_with("refs/heads/") {
                continue;
            }
            if tags_only && !rname.starts_with("refs/tags/") {
                continue;
            }
            if !patterns.is_empty() && !patterns.iter().any(|p| rname == *p || rname.ends_with(&format!("/{p}"))) {
                continue;
            }
            if let Some(oid) = oid_v.as_str() {
                let _ = writeln!(out, "{oid}\t{rname}");
            }
        }
    }
    0
}
