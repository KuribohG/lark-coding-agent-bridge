//! Human-mode mutating `git` shim handlers (ONLY active when `marker.human == true`
//! or `GIV_GIT_SHIM_MODE=human`; never reachable from agent workspaces).

use super::{call, call_io, detect_git_author, read_repo_config, WorkspaceMarker};
use crate::pathspec::{qualify, Paths};
use serde_json::json;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Launches the user's configured commit editor (`$GIT_EDITOR` -> `$VISUAL` -> `$EDITOR` -> `vi`)
/// on a private 0600 temp file, strips `#` comment lines, and returns the trimmed message.
pub fn edit_commit_message(
    initial: &str,
    branch: &str,
    status_lines: &[String],
) -> Result<String, String> {
    let editor = env::var("GIT_EDITOR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("VISUAL").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| env::var("EDITOR").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "vi".into());

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_path = env::temp_dir().join(format!("giv-commit-edit-{}-{nanos}.txt", std::process::id()));

    let mut content = String::new();
    if !initial.trim().is_empty() {
        content.push_str(initial.trim_end());
        content.push('\n');
    }
    content.push('\n');
    content.push_str("# Please enter the commit message for your changes. Lines starting\n");
    content.push_str("# with '#' will be ignored, and an empty message aborts the commit.\n");
    content.push_str("#\n");
    content.push_str(&format!("# On branch {branch}\n"));
    if !status_lines.is_empty() {
        content.push_str("# Changes:\n");
        for line in status_lines.iter().take(64) {
            content.push_str(&format!("#\t{line}\n"));
        }
        if status_lines.len() > 64 {
            content.push_str(&format!("#\t... and {} more\n", status_lines.len() - 64));
        }
    }

    {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp_path)
            .map_err(|e| format!("failed to create commit message file: {e}"))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("failed to write commit message file: {e}"))?;
    }

    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("--")
        .arg(&tmp_path)
        .status();

    let raw = fs::read_to_string(&tmp_path);
    let _ = fs::remove_file(&tmp_path);

    let exit_st = status.map_err(|e| format!("failed to launch editor `{editor}`: {e}"))?;
    if !exit_st.success() {
        return Err(format!(
            "There was a problem with the editor '{editor}' (exit {}). Aborting commit.",
            exit_st.code().unwrap_or(1)
        ));
    }

    let text = raw.map_err(|e| format!("failed to read edited commit message: {e}"))?;
    let cleaned_lines: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .collect();
    let msg = cleaned_lines.join("\n").trim().to_string();
    if msg.is_empty() {
        return Err("Aborting commit due to empty commit message.".into());
    }
    Ok(msg)
}

fn invalid_option(a: &str) -> i32 {
    eprintln!("error: unsupported or incomplete option: {a}");
    129
}

// Partial commits take paths from HEAD and the index. mv and rm only
// operate on current index entries. Validate all pathspecs before writing.
fn tracked_paths(marker: &WorkspaceMarker, paths: &[String], include_head: bool) -> Result<Vec<String>, String> {
    let result = call(
        marker,
        json!({
            "op": "ls_files", "workspace": marker.workspace, "cached": true, "paths": paths, "git_paths": true,
            "include_head": include_head,
        }),
    )?;
    if include_head && result["include_head"] != true {
        return Err("upgrade givd to support path-limited commits".into());
    }
    let files = result["files"].as_array().ok_or("missing index listing")?;
    let specs = Paths::new(paths).map_err(|e| e.to_string())?;
    if let Some(missing) = specs.unmatched(files) {
        return Err(format!("pathspec '{missing}' did not match any files"));
    }
    files
        .iter()
        .map(|f| {
            f.as_str()
                .map(str::to_owned)
                .ok_or_else(|| "invalid index path".to_string())
        })
        .collect()
}

pub(super) fn handle_add(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut all = false;
    let mut update_only = false;
    let mut intent = false;
    let mut dry_run = false;
    let mut force = false;
    let mut paths = Vec::new();
    let mut after_dd = false;
    for a in args {
        if a.is_empty() || a.starts_with('/') {
            return invalid_option("empty or absolute path");
        }
        if after_dd {
            paths.push(qualify(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "-A" | "--all" => all = true,
            "-n" | "--dry-run" => dry_run = true,
            "-v" | "--verbose" => {}
            "-u" | "--update" => update_only = true,
            "-N" | "--intent-to-add" => intent = true,
            "-f" | "--force" => force = true,
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            p => paths.push(qualify(rel_prefix, p)),
        }
    }
    if all && update_only {
        return invalid_option("cannot combine --all and --update");
    }
    if !all && !update_only && paths.is_empty() {
        eprintln!("Nothing specified, nothing added.");
        return 0;
    }

    // Validate the entire selection and stage conflict resolutions in one
    // daemon operation. Older daemons must not silently ignore pathspecs.
    match call(
        marker,
        json!({
            "op": "git_stage",
            "dry_run": dry_run,
            "name": marker.workspace,
            "all": all && paths.is_empty(),
            "update": update_only,
            "intent": intent,
            "force": force,
            "paths": paths,
        }),
    ) {
        Ok(result) if result["ignored"].as_array().is_some_and(|ignored| !ignored.is_empty()) => {
            eprintln!("The following paths are ignored by one of your .gitignore files:");
            for path in result["ignored"].as_array().unwrap().iter().filter_map(|p| p.as_str()) {
                eprintln!("{path}");
            }
            eprintln!("hint: Use -f to add ignored files.");
            1
        }
        Ok(_) if dry_run => {
            super::read::handle_status(marker, "", &[vec!["--short".into(), "--".into()], paths].concat())
        }
        Ok(_) => 0,
        Err(e) => {
            eprintln!("fatal: {e}");
            128
        }
    }
}

pub(super) fn handle_commit(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut messages: Vec<String> = Vec::new();
    let mut preview = false;
    let mut format = Vec::new();
    let mut all = false;
    let mut amend = false;
    let mut no_edit = false;
    let mut allow_empty = false;
    let mut author: Option<String> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.is_empty() || a.starts_with('/') {
            return invalid_option("empty or absolute path");
        }
        if after_dd {
            paths.push(qualify(rel_prefix, a));
            i += 1;
            continue;
        }
        match a {
            "-m" | "--message" | "-am" | "-F" | "--file" | "--author" if i + 1 == args.len() => {
                return invalid_option(a);
            }
            "--" => after_dd = true,
            "-m" | "--message" => {
                if let Some(m) = args.get(i + 1) {
                    messages.push(m.clone());
                    i += 1;
                }
            }
            "-F" | "--file" => {
                if let Some(f) = args.get(i + 1) {
                    match fs::read_to_string(f) {
                        Ok(txt) => messages.push(txt),
                        Err(e) => {
                            eprintln!("fatal: could not read commit message file '{f}': {e}");
                            return 128;
                        }
                    }
                    i += 1;
                }
            }
            _ if a.starts_with("--file=") => {
                let f = &a["--file=".len()..];
                match fs::read_to_string(f) {
                    Ok(txt) => messages.push(txt),
                    Err(e) => {
                        eprintln!("fatal: could not read commit message file '{f}': {e}");
                        return 128;
                    }
                }
            }
            _ if a.starts_with("-m") && a.len() > 2 => messages.push(a[2..].to_string()),
            _ if a.starts_with("--message=") => messages.push(a["--message=".len()..].to_string()),
            "-a" | "--all" => all = true,
            "--dry-run" => preview = true,
            "--porcelain" | "--porcelain=v1" | "--short" | "-z" | "--long" => {
                preview = true;
                if a != "--long" {
                    format.push(a.to_owned());
                }
            }
            "-am" => {
                all = true;
                if let Some(m) = args.get(i + 1) {
                    messages.push(m.clone());
                    i += 1;
                }
            }
            "--amend" => amend = true,
            "--no-edit" => no_edit = true,
            "--allow-empty" => allow_empty = true,
            "-s" | "--signoff" | "--no-verify" | "-n" => {}
            "--author" => {
                if let Some(au) = args.get(i + 1) {
                    author = Some(au.clone());
                    i += 1;
                }
            }
            _ if a.starts_with("--author=") => author = Some(a["--author=".len()..].to_string()),
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            p => paths.push(qualify(rel_prefix, p)),
        }
        i += 1;
    }

    if preview {
        format.push("--".into());
        format.extend(paths);
        return super::read::handle_status(marker, "", &format);
    }
    if !paths.is_empty() {
        paths = match tracked_paths(marker, &paths, true) {
            Ok(files) if !files.is_empty() => files,
            Ok(_) => return 1,
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        };
    }
    let mut msg = if messages.is_empty() {
        None
    } else {
        Some(messages.join("\n\n"))
    };

    if msg.is_none() && !(amend && no_edit) {
        let st = call(marker, json!({ "op": "ws_status", "name": marker.workspace })).ok();
        if let Some(ref s) = st {
            if s["conflicts"].as_array().is_some_and(|a| !a.is_empty()) {
                eprintln!("error: cannot commit with unresolved conflicts; fix conflicts and run `git add` first");
                return 1;
            }
            let has_staged = s["staged"].as_array().is_some_and(|a| !a.is_empty());
            if !has_staged && !all && !amend && !allow_empty && paths.is_empty() {
                // Let merge commits with clean index proceed if merge_head exists; otherwise fail before opening editor.
                let has_entries = s["entries"].as_array().is_some_and(|a| !a.is_empty());
                if has_entries {
                    eprintln!("error: nothing staged to commit (use `git add <file>`, or pass `-a` to commit tracked changes)");
                    return 1;
                }
            }
        }
        let branch = st
            .as_ref()
            .and_then(|s| s["target_ref"].as_str())
            .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r))
            .unwrap_or("HEAD (detached)");
        let mut status_lines = Vec::new();
        if let Some(arr) = st.as_ref().and_then(|s| s["entries"].as_array()) {
            for e in arr {
                let x = e["index_status"].as_str().unwrap_or(" ");
                let y = e["worktree_status"].as_str().unwrap_or(" ");
                let p = e["path"].as_str().unwrap_or("");
                status_lines.push(format!("{x}{y} {p}"));
            }
        }
        let initial = if amend {
            call(
                marker,
                json!({ "op": "log", "workspace": marker.workspace, "rev": "HEAD", "limit": 1 }),
            )
            .ok()
            .and_then(|v| {
                v["commits"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|c| c["message"].as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default()
        } else {
            String::new()
        };
        match edit_commit_message(&initial, branch, &status_lines) {
            Ok(edited) => msg = Some(edited),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
    }

    let author_str = author.unwrap_or_else(detect_git_author);
    let resp = match call(
        marker,
        json!({
            "op": "ws_commit",
            "name": marker.workspace,
            "message": msg,
            "author": author_str,
            "all": all,
            "amend": amend,
            "allow_empty": allow_empty,
            "exact_paths": true,
            "paths": paths,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let oid = resp["commit_oid"].as_str().unwrap_or("");
    let branch = resp["target_ref"]
        .as_str()
        .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r))
        .unwrap_or("detached HEAD");
    let count = resp["changed_files"].as_array().map_or(0, Vec::len);
    println!("[{branch} {}] ({count} file(s) changed)", &oid[..oid.len().min(10)]);
    0
}

fn is_local_branch(marker: &WorkspaceMarker, name: &str) -> Option<String> {
    let full = if name.starts_with("refs/heads/") {
        name.to_string()
    } else {
        format!("refs/heads/{name}")
    };
    let refs = call(marker, json!({ "op": "refs" })).ok()?;
    refs["refs"].as_object()?.contains_key(&full).then_some(full)
}

pub(super) fn handle_switch(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut create: Option<String> = None;
    let mut force_create = false;
    let mut detach = false;
    let mut mode = "keep";
    let mut pos = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-c" | "--create" => {
                if let Some(b) = args.get(i + 1) {
                    create = Some(b.clone());
                    i += 1;
                }
            }
            "-C" | "--force-create" => {
                force_create = true;
                if let Some(b) = args.get(i + 1) {
                    create = Some(b.clone());
                    i += 1;
                }
            }
            "-d" | "--detach" => detach = true,
            "-m" | "--merge" => mode = "merge",
            "-f" | "--force" | "--discard-changes" => mode = "reset",
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            v => pos.push(v.to_string()),
        }
        i += 1;
    }

    if let Some(new_branch) = create {
        let start = pos.first().map(String::as_str).unwrap_or("HEAD");
        let full_ref = if new_branch.starts_with("refs/") {
            new_branch.clone()
        } else {
            format!("refs/heads/{new_branch}")
        };
        if !force_create && is_local_branch(marker, &new_branch).is_some() {
            eprintln!("fatal: a branch named '{new_branch}' already exists");
            return 128;
        }
        let oid = match call(
            marker,
            json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": start }),
        ) {
            Ok(v) => v["oid"].as_str().unwrap_or("").to_string(),
            Err(e) => {
                eprintln!("fatal: {e}");
                return 128;
            }
        };
        if let Err(e) = call(
            marker,
            json!({ "op": if force_create { "ref_set" } else { "ref_create" }, "name": full_ref, "oid": oid }),
        ) {
            eprintln!("fatal: {e}");
            return 128;
        }
        let resp = match call(
            marker,
            json!({
                "op": "ws_sync",
                "name": marker.workspace,
                "target": oid,
                "mode": mode,
                "target_ref": full_ref,
            }),
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("fatal: {e}");
                return 128;
            }
        };
        if resp["synced"].as_bool() != Some(true) {
            eprintln!("error: switch had conflicts: {}", resp["conflicts"]);
            return 1;
        }
        println!("Switched to a new branch '{new_branch}'");
        return 0;
    }

    let Some(target) = pos.first() else {
        eprintln!("fatal: missing branch or commit argument");
        return 128;
    };
    let branch_ref = if detach {
        None
    } else {
        is_local_branch(marker, target)
    };
    let resp = match call(
        marker,
        json!({
            "op": "ws_sync",
            "name": marker.workspace,
            "target": target,
            "mode": mode,
            "target_ref": branch_ref,
            "detach": detach || branch_ref.is_none(),
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    if resp["synced"].as_bool() != Some(true) {
        eprintln!("error: local changes conflict with `{target}`: {}", resp["conflicts"]);
        return 1;
    }
    if let Some(ref br) = branch_ref {
        println!("Switched to branch '{}'", br.strip_prefix("refs/heads/").unwrap_or(br));
    } else {
        let base = resp["base"].as_str().unwrap_or("");
        println!("HEAD is now at {}", &base[..base.len().min(10)]);
    }
    0
}

pub(super) fn handle_checkout(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    if let Some(dd) = args.iter().position(|a| a == "--") {
        let before = &args[..dd];
        if let Some(arg) = before
            .iter()
            .find(|s| s.starts_with('-') && !matches!(s.as_str(), "-q" | "--quiet"))
        {
            return invalid_option(arg);
        }
        let mut revs = before.iter().filter(|a| !a.starts_with('-'));
        let source = revs.next();
        if revs.next().is_some() || dd + 1 == args.len() {
            return invalid_option("expected at most one revision and at least one path");
        }
        let mut paths = Vec::new();
        for path in &args[dd + 1..] {
            if path.is_empty() || path.starts_with('/') {
                return invalid_option("empty or absolute path");
            }
            paths.push(qualify(rel_prefix, path));
        }
        return match call(
            marker,
            json!({
                "op": "git_restore",
                "name": marker.workspace,
                "staged": source.is_some(),
                "worktree": true,
                "overlay": true,
                "source": source,
                "paths": paths,
            }),
        ) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }

    // Rewrite `-b` / `-B` to `switch -c` / `-C`.
    let mut mapped = Vec::with_capacity(args.len());
    for a in args {
        match a.as_str() {
            "-b" => mapped.push("-c".into()),
            "-B" => mapped.push("-C".into()),
            _ => mapped.push(a.clone()),
        }
    }
    handle_switch(marker, &mapped)
}

pub(super) fn handle_restore(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut staged = false;
    let mut worktree = false;
    let mut source: Option<String> = None;
    let mut paths = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.is_empty() || a.starts_with('/') {
            return invalid_option("empty or absolute path");
        }
        if after_dd {
            paths.push(qualify(rel_prefix, a));
            i += 1;
            continue;
        }
        match a {
            "--" => after_dd = true,
            "-S" | "--staged" => staged = true,
            "-W" | "--worktree" => worktree = true,
            "-SW" | "-WS" => {
                staged = true;
                worktree = true;
            }
            "-s" | "--source" => {
                let Some(s) = args.get(i + 1) else {
                    return invalid_option(a);
                };
                source = Some(s.clone());
                i += 1;
            }
            _ if a.starts_with("--source=") => source = Some(a["--source=".len()..].to_string()),
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            p => paths.push(qualify(rel_prefix, p)),
        }
        i += 1;
    }

    if paths.is_empty() {
        eprintln!("fatal: you must specify paths to restore");
        return 128;
    }
    let do_worktree = worktree || !staged;
    match call_io(
        marker,
        json!({
            "op": "git_restore",
            "name": marker.workspace,
            "staged": staged,
            "worktree": do_worktree,
            "source": source,
            "paths": paths,
        }),
    ) {
        Ok(_) => 0,
        Err(e) => reference_failure(e),
    }
}

fn reset_pathspec_syntax(arg: &str) -> bool {
    arg.starts_with(':') || arg.contains(['*', '?', '[', '\\'])
}

// `git reset <token>` treats <token> as a path only when it does not also
// resolve as a revision. Check the index and worktree without requiring a new
// daemon query protocol; the daemon may return an unfiltered listing.
fn reset_path_matches(marker: &WorkspaceMarker, rel_prefix: &str, arg: &str) -> Result<bool, String> {
    let qualified = qualify(rel_prefix, arg);
    if qualified == ":(outside-workspace)" {
        return Ok(false);
    }
    let literal = super::strip_pathspec_magic(&qualified);
    if !qualified.starts_with(':') && !literal.contains(['*', '?', '[', '\\']) {
        let root = Path::new(&marker.mount).join(&marker.workspace);
        if fs::symlink_metadata(root.join(literal)).is_ok() {
            return Ok(true);
        }
    }
    let query = vec![qualified];
    let specs = Paths::new(&query).map_err(|e| e.to_string())?;
    let response = call(
        marker,
        json!({
            "op": "ls_files",
            "workspace": marker.workspace,
            "cached": true,
            "paths": query.clone(),
        }),
    )
    .map_err(|e| e.to_string())?;
    let files = response["files"]
        .as_array()
        .ok_or_else(|| "missing index listing".to_string())?;
    Ok(files.iter().filter_map(|f| f.as_str()).any(|path| specs.matches(path)))
}

fn reset_revision_exists(marker: &WorkspaceMarker, arg: &str) -> bool {
    call(
        marker,
        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": arg }),
    )
    .is_ok()
}

fn reset_ambiguous(arg: &str, both: bool) -> i32 {
    if both {
        eprintln!("fatal: ambiguous argument '{arg}': both revision and filename");
        eprintln!("Use '--' to separate paths from revisions, like this:");
        eprintln!("'git <command> [<revision>...] -- [<file>...]'");
    } else {
        eprintln!("fatal: ambiguous argument '{arg}': unknown revision or path not in the working tree.");
    }
    128
}

pub(super) fn handle_reset(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut hard = false;
    let mut soft = false;
    let mut mixed = false;
    let mut pos = Vec::new();
    let mut paths = Vec::new();
    let mut after_dd = false;
    let mut saw_dd = false;

    for a in args {
        if after_dd {
            if a.is_empty() || a.starts_with('/') {
                return invalid_option("empty or absolute path");
            }
            paths.push(qualify(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => {
                after_dd = true;
                saw_dd = true;
            }
            "--hard" => hard = true,
            "--soft" => soft = true,
            "--mixed" => mixed = true,
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            v => pos.push(v.to_string()),
        }
    }

    if (hard && soft) || (mixed && (hard || soft)) {
        return invalid_option("incompatible reset arguments");
    }
    let reset_mode = if hard {
        "hard"
    } else if soft {
        "soft"
    } else {
        "mixed"
    };

    if saw_dd {
        if pos.len() > 1 {
            return invalid_option("incompatible reset arguments");
        }
        if !paths.is_empty() {
            if hard || soft {
                eprintln!("fatal: Cannot do {reset_mode} reset with paths.");
                return 128;
            }
            return match call(
                marker,
                json!({
                    "op": "git_restore",
                    "name": marker.workspace,
                    "source": pos.first(),
                    "staged": true,
                    "worktree": false,
                    "reset_paths": true,
                    "paths": paths,
                }),
            ) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("fatal: {e}");
                    128
                }
            };
        }
        if pos.is_empty() && !hard && !soft && !mixed {
            return match call(
                marker,
                json!({ "op": "ws_unstage", "name": marker.workspace, "all": true }),
            ) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("fatal: {e}");
                    128
                }
            };
        }
    } else if pos.is_empty() && !hard && !soft && !mixed {
        return match call(
            marker,
            json!({ "op": "ws_unstage", "name": marker.workspace, "all": true }),
        ) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("fatal: {e}");
                128
            }
        };
    }

    if !saw_dd && !pos.is_empty() {
        let first = pos[0].as_str();
        let path_syntax = reset_pathspec_syntax(first);
        let rev = !path_syntax && reset_revision_exists(marker, first);
        let path = if path_syntax {
            true
        } else {
            match reset_path_matches(marker, rel_prefix, first) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("fatal: {e}");
                    return 128;
                }
            }
        };
        if !path_syntax && rev && path {
            return reset_ambiguous(first, true);
        }
        if hard || soft {
            if path || pos.len() > 1 {
                eprintln!("fatal: Cannot do {reset_mode} reset with paths.");
                return 128;
            }
            if !rev {
                return reset_ambiguous(first, false);
            }
        } else if rev && !path {
            if pos.len() > 1 {
                let target_paths = pos[1..]
                    .iter()
                    .map(|path| qualify(rel_prefix, path))
                    .collect::<Vec<_>>();
                return match call(
                    marker,
                    json!({
                        "op": "git_restore",
                        "name": marker.workspace,
                        "source": first,
                        "staged": true,
                        "worktree": false,
                        "reset_paths": true,
                        "paths": target_paths,
                    }),
                ) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("fatal: {e}");
                        128
                    }
                };
            }
        } else if path {
            let target_paths = pos.iter().map(|path| qualify(rel_prefix, path)).collect::<Vec<_>>();
            return match call(
                marker,
                json!({
                    "op": "git_restore",
                    "name": marker.workspace,
                    "source": null,
                    "staged": true,
                    "worktree": false,
                    "reset_paths": true,
                    "paths": target_paths,
                }),
            ) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("fatal: {e}");
                    128
                }
            };
        } else {
            return reset_ambiguous(first, false);
        }
    }

    let target = pos.first().map(String::as_str).unwrap_or("HEAD");
    let resp = match call(
        marker,
        json!({
            "op": "ws_reset",
            "name": marker.workspace,
            "target": target,
            "mode": reset_mode,
        }),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let resolved = resp["base"].as_str().unwrap_or("");
    println!("HEAD is now at {}", &resolved[..resolved.len().min(10)]);
    0
}

pub(super) fn handle_branch_write(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut delete = false;
    let mut move_branch = false;
    let mut force = false;
    let mut pos = Vec::new();
    for a in args {
        match a.as_str() {
            "-d" | "--delete" => delete = true,
            "-D" => {
                delete = true;
                force = true;
            }
            "-m" | "--move" => move_branch = true,
            "-M" => {
                move_branch = true;
                force = true;
            }
            "-f" | "--force" => force = true,
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            v => pos.push(v.to_string()),
        }
    }
    if move_branch {
        let (old_short, new_short) = match pos.len() {
            1 => {
                let cur = call(
                    marker,
                    json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": "HEAD" }),
                )
                .ok()
                .and_then(|v| v["target_ref"].as_str().map(str::to_string));
                let Some(cur_ref) = cur else {
                    eprintln!("fatal: cannot rename detached HEAD");
                    return 128;
                };
                (
                    cur_ref.strip_prefix("refs/heads/").unwrap_or(&cur_ref).to_string(),
                    pos[0].clone(),
                )
            }
            2 => (pos[0].clone(), pos[1].clone()),
            _ => {
                eprintln!("fatal: usage: git branch -m [<oldbranch>] <newbranch>");
                return 128;
            }
        };
        let old_full = if old_short.starts_with("refs/") {
            old_short.clone()
        } else {
            format!("refs/heads/{old_short}")
        };
        let new_full = if new_short.starts_with("refs/") {
            new_short.clone()
        } else {
            format!("refs/heads/{new_short}")
        };
        return match call(
            marker,
            json!({ "op": "ref_rename", "old": old_full, "new": new_full, "force": force }),
        ) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("fatal: {e}");
                128
            }
        };
    }
    if delete {
        if pos.is_empty() {
            return invalid_option("branch deletion requires a branch name");
        }
        for b in pos {
            let full = if b.starts_with("refs/") {
                b.clone()
            } else {
                format!("refs/heads/{b}")
            };
            if let Err(e) = call(
                marker,
                json!({ "op": "branch_delete", "name": full, "workspace": marker.workspace, "force": force }),
            ) {
                eprintln!("error: {e}");
                return 1;
            }
            println!("Deleted branch {b}");
        }
        return 0;
    }
    let Some(name) = pos.first() else {
        eprintln!("fatal: branch name required");
        return 128;
    };
    let start = pos.get(1).map(String::as_str).unwrap_or("HEAD");
    if !force && is_local_branch(marker, name).is_some() {
        eprintln!("fatal: a branch named '{name}' already exists");
        return 128;
    }
    let oid = match call(
        marker,
        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": start }),
    ) {
        Ok(v) => v["oid"].as_str().unwrap_or("").to_string(),
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    let full = if name.starts_with("refs/") {
        name.clone()
    } else {
        format!("refs/heads/{name}")
    };
    if let Err(e) = call(
        marker,
        json!({ "op": if force { "ref_set" } else { "ref_create" }, "name": full, "oid": oid }),
    ) {
        eprintln!("fatal: {e}");
        return 128;
    }
    0
}

fn reference_failure(error: std::io::Error) -> i32 {
    eprintln!("error: {error}");
    if crate::daemon::is_reference_error(&error) {
        128
    } else {
        1
    }
}

fn stash_selection(args: &[String], allow_index: bool) -> Result<(Option<&str>, bool), i32> {
    let mut spec = None;
    let mut restore_index = false;
    let mut after_dd = false;
    for arg in args {
        if !after_dd {
            match arg.as_str() {
                "--" => {
                    after_dd = true;
                    continue;
                }
                "-q" | "--quiet" => continue,
                "--index" if allow_index => {
                    restore_index = true;
                    continue;
                }
                _ if arg.starts_with('-') => return Err(invalid_option(arg)),
                _ => {}
            }
        }
        if spec.replace(arg.as_str()).is_some() {
            eprintln!("fatal: too many revisions specified for stash");
            return Err(128);
        }
    }
    Ok((spec, restore_index))
}

pub(super) fn handle_stash(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("push");
    let (action, rest) = match sub {
        "push" | "save" | "list" | "pop" | "apply" | "drop" => (sub, args.get(1..).unwrap_or_default()),
        _ if sub.is_empty() || sub.starts_with('-') => ("push", args),
        "show" | "clear" | "create" | "store" | "branch" => {
            eprintln!("error: git stash {sub} is not supported in a giv workspace; no changes were made");
            return 2;
        }
        _ => {
            eprintln!("fatal: subcommand wasn't specified; 'push' can't be assumed due to unexpected token '{sub}'");
            return 128;
        }
    };
    match action {
        "push" | "save" => {
            let mut msg: Option<String> = None;
            let mut keep_index = false;
            let mut include_untracked = false;
            let mut paths = Vec::new();
            let mut after_dd = false;
            let mut i = 0;
            while i < rest.len() {
                let a = rest[i].as_str();
                if (after_dd || action != "save" || msg.is_some()) && (a.is_empty() || a.starts_with('/')) {
                    return invalid_option("empty or absolute path");
                }
                if after_dd {
                    paths.push(qualify(rel_prefix, a));
                    i += 1;
                    continue;
                }
                match a {
                    "--" => after_dd = true,
                    "-m" | "--message" => {
                        if let Some(m) = rest.get(i + 1) {
                            msg = Some(m.clone());
                            i += 1;
                        }
                    }
                    "-k" | "--keep-index" => keep_index = true,
                    "-u" | "--include-untracked" => include_untracked = true,
                    "-q" | "--quiet" => {}
                    _ if a.starts_with('-') => return invalid_option(a),
                    v => {
                        if action == "save" && msg.is_none() {
                            msg = Some(v.to_string());
                        } else {
                            paths.push(qualify(rel_prefix, v));
                        }
                    }
                }
                i += 1;
            }
            match call(
                marker,
                json!({
                    "op": "git_stash_push",
                    "name": marker.workspace,
                    "message": msg,
                    "keep_index": keep_index,
                    "skip_empty_index": true,
                    "tracked_only": !include_untracked,
                    "paths": paths,
                }),
            ) {
                Ok(v) => {
                    if v["stashed"].as_bool() == Some(true) {
                        println!(
                            "Saved working directory ({}): {}",
                            v["stash"]["id"].as_str().unwrap_or(""),
                            v["stash"]["message"].as_str().unwrap_or("")
                        );
                    } else {
                        println!("No local changes to save");
                    }
                    if v["empty_patch"].as_bool() == Some(true) {
                        eprintln!("error: No valid patches in input; stash retained");
                        return 128;
                    }
                    if let Some(path) = v["keep_index_error"].as_str() {
                        eprintln!(
                            "error: pathspec '{path}' did not match any files in the saved index; stash retained"
                        );
                        return 128;
                    }
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    // Git's implicit push returns 1; explicit push/save returns 128.
                    if matches!(args.first().map(String::as_str), Some("push" | "save"))
                        && e.starts_with("cannot stash intent-to-add entries")
                    {
                        128
                    } else {
                        1
                    }
                }
            }
        }
        "list" => match call(marker, json!({ "op": "ws_stash_list", "name": marker.workspace })) {
            Ok(v) => {
                if let Some(arr) = v["stashes"].as_array() {
                    for s in arr {
                        println!(
                            "{}: {} ({})",
                            s["ref"].as_str().unwrap_or(""),
                            s["message"].as_str().unwrap_or(""),
                            s["id"].as_str().unwrap_or("")
                        );
                    }
                }
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        },
        "pop" | "apply" => {
            let (spec, restore_index) = match stash_selection(rest, true) {
                Ok(selection) => selection,
                Err(code) => return code,
            };
            match call_io(
                marker,
                json!({
                    "op": "ws_stash_apply",
                    "name": marker.workspace,
                    "stash": spec,
                    "pop": action == "pop",
                    "restore_index": restore_index,
                }),
            ) {
                Ok(v) => {
                    if v["untracked_conflicts"]
                        .as_array()
                        .is_some_and(|paths| !paths.is_empty())
                    {
                        eprintln!(
                            "error: could not restore untracked files from stash: {}. Stash kept.",
                            v["untracked_conflicts"]
                        );
                        return 128;
                    }
                    if v["index_conflicts"].as_array().is_some_and(|paths| !paths.is_empty()) {
                        eprintln!("error: conflicts in index. Try without --index. Stash kept.");
                        return 128;
                    }
                    if v["local_changes"].as_array().is_some_and(|paths| !paths.is_empty()) {
                        eprintln!(
                            "error: local changes would be overwritten: {}. Stash kept.",
                            v["local_changes"]
                        );
                        return 128;
                    }
                    if v["applied"].as_bool() != Some(true) {
                        eprintln!("CONFLICT applying stash: {}", v["conflicts"]);
                        return 1;
                    }
                    if v["popped"].as_bool() == Some(true) {
                        println!("Dropped {}", v["stash"]["id"].as_str().unwrap_or("stash"));
                    }
                    0
                }
                Err(e) => reference_failure(e),
            }
        }
        "drop" => {
            let (spec, _) = match stash_selection(rest, false) {
                Ok(selection) => selection,
                Err(code) => return code,
            };
            match call_io(
                marker,
                json!({ "op": "ws_stash_drop", "name": marker.workspace, "stash": spec }),
            ) {
                Ok(v) => {
                    println!("Dropped {}", v["stash"]["id"].as_str().unwrap_or("stash"));
                    0
                }
                Err(e) => reference_failure(e),
            }
        }
        _ => 1,
    }
}

pub(super) fn handle_cherry_pick(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut no_commit = false;
    let mut action = "start";
    let mut revs = Vec::new();
    for a in args {
        match a.as_str() {
            "-n" | "--no-commit" => no_commit = true,
            "--abort" => action = "abort",
            "--continue" => action = "continue",
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            v => revs.push(v.to_string()),
        }
    }
    let author = detect_git_author();
    if action != "start" {
        return match call(
            marker,
            json!({
                "op": "ws_cherry_pick",
                "name": marker.workspace,
                "action": action,
                "author": author,
            }),
        ) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }
    if revs.is_empty() {
        eprintln!("fatal: cherry-pick requires a commit");
        return 128;
    }
    for rev in revs {
        match call(
            marker,
            json!({
                "op": "ws_cherry_pick",
                "name": marker.workspace,
                "action": "start",
                "rev": rev,
                "no_commit": no_commit,
                "author": author,
            }),
        ) {
            Ok(v) => {
                if let Some(arr) = v["notices"].as_array() {
                    for n in arr {
                        if let Some(s) = n.as_str() {
                            println!("{s}");
                        }
                    }
                }
                if v["cherry_picked"].as_bool() != Some(true) {
                    eprintln!("CONFLICT during cherry-pick of `{rev}`: {}", v["conflicts"]);
                    return 1;
                }
                if let Some(oid) = v["commit_oid"].as_str() {
                    println!("Cherry-picked {rev} -> {}", &oid[..oid.len().min(10)]);
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        }
    }
    0
}

pub(super) fn handle_merge(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut no_commit = false;
    let mut ff_only = false;
    let mut action = "start";
    let mut message: Option<String> = None;
    let mut revs = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--no-commit" => no_commit = true,
            "--ff-only" => ff_only = true,
            "--" => {
                revs.extend_from_slice(&args[i + 1..]);
                break;
            }
            "--abort" | "--continue" if action != "start" => return invalid_option(a),
            "--abort" => action = "abort",
            "--continue" => action = "continue",
            "-m" => {
                let Some(m) = args.get(i + 1) else {
                    eprintln!("fatal: -m requires a merge message");
                    return 128;
                };
                message = Some(m.clone());
                i += 1;
            }
            "--no-ff" | "--ff" | "--no-edit" => {}
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            v => revs.push(v.to_string()),
        }
        i += 1;
    }
    if revs.len() > 1 || (action != "start" && !revs.is_empty()) {
        eprintln!("fatal: giv supports one merge target and no targets with --abort or --continue");
        return 128;
    }
    let author = detect_git_author();
    if action != "start" {
        return match call(
            marker,
            json!({
                "op": "ws_merge",
                "name": marker.workspace,
                "action": action,
                "message": message,
                "author": author,
            }),
        ) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("fatal: {e}");
                128
            }
        };
    }
    let Some(rev) = revs.first().filter(|rev| !rev.is_empty()) else {
        eprintln!("fatal: merge requires a branch or commit");
        return 128;
    };
    match call(
        marker,
        json!({
            "op": "ws_merge",
            "name": marker.workspace,
            "action": "start",
            "rev": rev,
            "no_commit": no_commit,
            "ff_only": ff_only,
            "message": message,
            "author": author,
        }),
    ) {
        Ok(v) => {
            if let Some(arr) = v["notices"].as_array() {
                for n in arr {
                    if let Some(s) = n.as_str() {
                        println!("{s}");
                    }
                }
            }
            if v["merged"].as_bool() != Some(true) {
                eprintln!("Automatic merge failed; fix conflicts and run `giv resolve` / `git add`, then commit.");
                if let Some(arr) = v["conflicts"].as_array() {
                    for c in arr {
                        eprintln!("  CONFLICT ({}): {}", c["reason"].as_str().unwrap_or(""), c["path"].as_str().unwrap_or(""));
                    }
                }
                return 1;
            }
            println!(
                "Merge status: {} ({})",
                v["status"].as_str().unwrap_or("merged"),
                v["commit_oid"].as_str().map(|s| &s[..s.len().min(10)]).unwrap_or("")
            );
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn push_ref(name: &str) -> Option<String> {
    if name.is_empty() || name.starts_with(['+', '-']) || matches!(name, "@" | "HEAD") {
        return None;
    }
    let full = if name.starts_with("refs/") {
        name.to_owned()
    } else {
        format!("refs/heads/{name}")
    };
    gix::validate::reference::name(full.as_str().into()).ok()?;
    Some(full)
}

pub(super) fn handle_push(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    if let Some(arg) = args
        .iter()
        .find(|s| s.starts_with('-') && !matches!(s.as_str(), "-q" | "--quiet"))
    {
        return invalid_option(arg);
    }
    let quiet = args.iter().any(|s| matches!(s.as_str(), "-q" | "--quiet"));
    let mut pos = args.iter().map(String::as_str).filter(|s| !s.starts_with('-'));
    if pos.next().is_some_and(|remote| remote != "origin") {
        return invalid_option("only the configured origin is supported");
    }
    let spec = pos.next().unwrap_or("HEAD");
    if pos.next().is_some() {
        return invalid_option("multiple push refspecs are not supported");
    }
    let (source, destination) = match spec.split_once(':') {
        Some((source, destination)) => {
            let Some(dst) = push_ref(destination) else {
                return invalid_option(spec);
            };
            (source, Some(dst))
        }
        None => (spec, None),
    };

    if source == "HEAD" {
        // Older daemons must reject this operation, never substitute their
        // default branch for an unsupported pinned commit parameter.
        return match call(
            marker,
            json!({ "op": "git_push_head", "workspace": marker.workspace, "dst_ref": destination }),
        ) {
            Ok(reply) => {
                if !quiet {
                    println!(
                        "Pushed {} -> {}",
                        reply["oid"].as_str().unwrap_or("HEAD"),
                        reply["dst_ref"].as_str().unwrap_or_default()
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("error: push failed: {e}");
                1
            }
        };
    }

    let Some(src_ref) = push_ref(source) else {
        return invalid_option(spec);
    };
    let target_ref = destination.unwrap_or_else(|| src_ref.clone());
    let cfg = read_repo_config(marker);
    let base_git = cfg
        .as_ref()
        .and_then(|v| v.get("base_git_dir"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let remote_url = cfg
        .as_ref()
        .and_then(|v| v.get("git_remote"))
        .and_then(|v| v.as_str())
        .map(str::to_string);

    if let Some(git_dir) = base_git {
        match call(
            marker,
            json!({
                "op": "export_git",
                "git_path": git_dir,
                "src_ref": src_ref,
                "dst_ref": target_ref,
            }),
        ) {
            Ok(v) => {
                if !quiet {
                    println!(
                        "Exported {} -> {} ({} commit(s))",
                        src_ref,
                        target_ref,
                        v["export"]["exported_commits"].as_u64().unwrap_or(0)
                    );
                }
                return 0;
            }
            Err(e) => {
                eprintln!("error: push/export failed: {e}");
                return 1;
            }
        }
    }
    if let Some(url) = remote_url {
        match call(
            marker,
            json!({
                "op": "sync_remote",
                "remote_url": url,
                "src_ref": src_ref,
                "remote_ref": target_ref,
            }),
        ) {
            Ok(_) => {
                if !quiet {
                    println!("Pushed {src_ref} -> {url} ({target_ref})");
                }
                return 0;
            }
            Err(e) => {
                eprintln!("error: push failed: {e}");
                return 1;
            }
        }
    }
    eprintln!("fatal: no base_git_dir or git_remote configured for this giv repo");
    128
}

pub(super) fn handle_fetch(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    if let Some(arg) = args
        .iter()
        .find(|s| s.starts_with('-') && !matches!(s.as_str(), "-q" | "--quiet"))
    {
        return invalid_option(arg);
    }
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let cfg = read_repo_config(marker);
    let Some(base_git) = cfg
        .as_ref()
        .and_then(|v| v.get("base_git_dir"))
        .and_then(|v| v.as_str())
    else {
        eprintln!("fatal: no base_git_dir configured for fetch");
        return 128;
    };
    let src_ref = pos.get(1).map(|s| s.as_str()).unwrap_or("HEAD");
    // This shim supports one source and no destination refspec. Never pass
    // a caller-supplied local branch to the unconditional import endpoint.
    if pos.len() > 2 || src_ref.is_empty() || src_ref.starts_with('+') || src_ref.contains(':') {
        return invalid_option("fetch expects a single source without a destination");
    }
    let dst_ref = if let Some(branch) = src_ref.strip_prefix("refs/heads/") {
        format!("refs/remotes/origin/{branch}")
    } else if src_ref.starts_with("refs/") {
        "refs/remotes/origin/FETCH_HEAD".to_string()
    } else {
        format!("refs/remotes/origin/{src_ref}")
    };
    if gix::validate::reference::name(dst_ref.as_str().into()).is_err() {
        return invalid_option(src_ref);
    }
    match call(
        marker,
        json!({
            "op": "import_git",
            "git_path": base_git,
            "src_ref": src_ref,
            "dst_ref": dst_ref,
            "copy_objects": false,
            "import_tags": true,
        }),
    ) {
        Ok(v) => {
            println!(
                "Fetched {} -> {} ({} tag(s))",
                src_ref,
                dst_ref,
                v["imported_tags"].as_u64().unwrap_or(0)
            );
            0
        }
        Err(e) => {
            eprintln!("error: fetch failed: {e}");
            1
        }
    }
}

pub(super) fn handle_pull(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    if let Some(arg) = args
        .iter()
        .find(|s| s.starts_with('-') && !matches!(s.as_str(), "-q" | "--quiet"))
    {
        return invalid_option(arg);
    }
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let cfg = read_repo_config(marker);
    let Some(base_git) = cfg
        .as_ref()
        .and_then(|v| v.get("base_git_dir"))
        .and_then(|v| v.as_str())
    else {
        eprintln!("fatal: no base_git_dir configured for pull");
        return 128;
    };
    let src_ref = pos.get(1).map(|s| s.as_str()).unwrap_or("HEAD");
    let tmp_ref = "refs/remotes/origin/FETCH_HEAD";
    if let Err(e) = call(
        marker,
        json!({
            "op": "import_git",
            "git_path": base_git,
            "src_ref": src_ref,
            "dst_ref": tmp_ref,
            "copy_objects": false,
            "import_tags": true,
        }),
    ) {
        eprintln!("error: pull fetch failed: {e}");
        return 1;
    }
    handle_merge(marker, &[tmp_ref.to_string()])
}

pub(super) fn handle_mv(
    ws_root: &Path,
    rel_prefix: &str,
    marker: &WorkspaceMarker,
    args: &[String],
) -> i32 {
    let (mut force, mut dry_run, mut after_dd) = (false, false, false);
    let mut pos = Vec::new();
    for a in args {
        if a.is_empty() || a.starts_with('/') {
            return invalid_option("empty or absolute path");
        }
        match a.as_str() {
            "--" if !after_dd => after_dd = true,
            "-f" | "--force" if !after_dd => force = true,
            "-n" | "--dry-run" if !after_dd => dry_run = true,
            "-v" | "--verbose" if !after_dd => {}
            _ if !after_dd && a.starts_with('-') => return invalid_option(a),
            _ => pos.push(qualify(rel_prefix, a)),
        }
    }
    if pos.len() != 2
        || pos
            .iter()
            .any(|p| p.is_empty() || p.starts_with(':') || p.starts_with('/'))
    {
        eprintln!("usage: git mv [-fn] <source> <destination>");
        return 128;
    }
    let from = pos[0].trim_end_matches('/');
    let src = ws_root.join(from);
    let mut dst = ws_root.join(&pos[1]);
    if dst.is_dir() {
        dst.push(src.file_name().unwrap());
    }
    let to = dst.strip_prefix(ws_root).unwrap().to_string_lossy();
    if src == dst
        || fs::symlink_metadata(&src).is_err()
        || [&src, &dst].into_iter().any(|p| {
            p.ancestors()
                .skip(1)
                .take_while(|d| *d != ws_root)
                .any(Path::is_symlink)
        })
    {
        eprintln!("fatal: invalid rename: {from} -> {to}");
        return 128;
    }
    let existed = fs::symlink_metadata(&dst).is_ok();
    if existed && !force {
        eprintln!("fatal: destination exists: {to}");
        return 128;
    }
    let paths = match tracked_paths(marker, &[format!(":(literal){from}")], false) {
        Ok(paths) if !paths.is_empty() => paths,
        _ => {
            eprintln!("fatal: source is not under version control: {from}");
            return 128;
        }
    };
    if dry_run {
        println!("Renaming {from} to {to}");
        return 0;
    }
    // Keep an overwritten destination until the index is durable. A failed
    // staging request can then restore both files with a second exchange.
    #[cfg(target_os = "linux")]
    let rename = |from: &str, to: &str| {
        let flags = if existed {
            libc::RENAME_EXCHANGE
        } else {
            libc::RENAME_NOREPLACE
        };
        crate::longpath::rename_rel(ws_root, None, from.as_bytes(), to.as_bytes(), flags)
    };
    #[cfg(not(target_os = "linux"))]
    let rename = |from: &str, to: &str| {
        if existed {
            return Err(std::io::Error::other("safe forced rename requires Linux"));
        }
        fs::rename(ws_root.join(from), ws_root.join(to))
    };
    if existed && (src.is_dir() || dst.is_dir()) {
        return invalid_option("cannot overwrite directory");
    }
    if let Err(e) = rename(from, &to) {
        eprintln!("fatal: mv failed: {e}");
        return 128;
    }
    if let Err(e) = call(
        marker,
        json!({
            "op": "ws_stage", "name": marker.workspace, "paths": paths,
            "rename_from": from, "rename_to": to,
        }),
    ) {
        eprintln!("fatal: cannot stage rename: {e}");
        if let Err(err) = rename(&to, from) {
            eprintln!("fatal: cannot undo rename: {err}");
        }
        return 128;
    }
    if existed {
        if let Err(e) = fs::remove_file(&src) {
            eprintln!("fatal: rename staged but cannot remove overwritten file at {from}: {e}");
            return 128;
        }
    }
    0
}

pub(super) fn handle_rm(
    ws_root: &Path,
    rel_prefix: &str,
    marker: &WorkspaceMarker,
    args: &[String],
) -> i32 {
    let (mut recursive, mut cached, mut force, mut dry_run) = (false, false, false, false);
    let mut pos = Vec::new();
    let mut after_dd = false;
    for a in args {
        if a.is_empty() || a.starts_with('/') {
            return invalid_option("empty or absolute path");
        }
        match a.as_str() {
            "--" if !after_dd => after_dd = true,
            "--force" if !after_dd => force = true,
            "--cached" if !after_dd => cached = true,
            "--dry-run" if !after_dd => dry_run = true,
            "--quiet" if !after_dd => {}
            _ if !after_dd && a.starts_with('-') => {
                for ch in a[1..].chars() {
                    match ch {
                        'r' => recursive = true,
                        'f' => force = true,
                        'n' => dry_run = true,
                        'q' => {}
                        _ => return invalid_option(a),
                    }
                }
            }
            _ => pos.push(qualify(rel_prefix, a)),
        }
    }
    if pos.is_empty() {
        eprintln!("usage: git rm [-rfn] [--cached] <path...>");
        return 128;
    }
    let paths = match tracked_paths(marker, &pos, false) {
        Ok(paths) => paths,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 128;
        }
    };
    if paths.is_empty() {
        eprintln!("fatal: no matching tracked files");
        return 128;
    }
    if !recursive
        && pos.iter().any(|p| {
            let dir = super::strip_pathspec_magic(p).trim_end_matches('/');
            dir.is_empty() || paths.iter().any(|f| f.starts_with(&format!("{dir}/")))
        })
    {
        eprintln!("fatal: refusing to remove a directory without -r");
        return 128;
    }
    if !force {
        let st = match call(marker, json!({ "op": "ws_status", "name": marker.workspace })) {
            Ok(st) => st,
            Err(e) => {
                eprintln!("fatal: {e}");
                return 128;
            }
        };
        let Some(entries) = st["entries"].as_array() else {
            eprintln!("fatal: missing workspace status");
            return 128;
        };
        for e in entries {
            let Some(path) = e["path"].as_str() else { continue };
            if paths.binary_search_by(|f| f.as_str().cmp(path)).is_err() {
                continue;
            }
            let staged = e["staged"] == true;
            let modified = matches!(e["worktree_status"].as_str(), Some("M" | "T" | "U"));
            let would_lose_changes = if cached { staged && modified } else { staged || modified };
            if e["conflicted"] == true || would_lose_changes {
                eprintln!("error: '{path}' has local modifications");
                return 1;
            }
        }
    }
    if dry_run {
        for p in paths {
            println!("rm '{p}'");
        }
        return 0;
    }
    if !cached {
        for p in &paths {
            let file = ws_root.join(p);
            if file
                .ancestors()
                .skip(1)
                .take_while(|d| *d != ws_root)
                .any(Path::is_symlink)
                || fs::symlink_metadata(&file).is_ok_and(|m| m.is_dir())
            {
                eprintln!("fatal: cannot remove '{p}' through a changed directory");
                return 128;
            }
        }
    }
    // Persist the complete index edit first. An index error must leave the worktree intact.
    if let Err(e) = call(
        marker,
        json!({
            "op": "ws_stage", "name": marker.workspace, "rm_cached": true, "paths": paths,
        }),
    ) {
        eprintln!("fatal: {e}");
        return 128;
    }
    if !cached {
        for p in paths {
            let file = ws_root.join(&p);
            if let Err(e) = fs::remove_file(&file) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("fatal: rm '{p}' failed: {e}");
                    return 128;
                }
            }
            // Only prune directories that actually became empty.
            for dir in file.ancestors().skip(1) {
                if dir == ws_root || fs::remove_dir(dir).is_err() {
                    break;
                }
            }
        }
    }
    0
}

pub(super) fn handle_rebase(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut action = "start";
    let mut onto: Option<String> = None;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--" => {
                pos.extend_from_slice(&args[i + 1..]);
                break;
            }
            "--continue" | "--skip" | "--abort" if action != "start" => return invalid_option(a),
            "--continue" => action = "continue",
            "--skip" => action = "skip",
            "--abort" => action = "abort",
            "--onto" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("fatal: --onto requires a new base");
                    return 128;
                };
                onto = Some(v.clone());
                i += 1;
            }
            _ if a.starts_with("--onto=") => onto = Some(a["--onto=".len()..].to_string()),
            "-i" | "--interactive" => {
                eprintln!("error: interactive rebase (`-i`) is not supported in giv; pass `<onto>` directly or use `--continue`/`--skip`/`--abort`");
                return 2;
            }
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            v => pos.push(v.to_string()),
        }
        i += 1;
    }

    let (onto_rev, upstream_rev) = match (action, pos.as_slice()) {
        ("start", [upstream]) if !upstream.is_empty() && onto.as_deref() != Some("") => {
            (Some(onto.as_ref().unwrap_or(upstream)), Some(upstream))
        }
        ("continue" | "skip" | "abort", []) if onto.is_none() => (None, None),
        _ => {
            eprintln!("usage: git rebase [--onto <newbase>] <upstream> | --continue | --skip | --abort");
            return 128;
        }
    };

    let author = detect_git_author();
    match call(
        marker,
        json!({
            "op": "ws_rebase",
            "name": marker.workspace,
            "action": action,
            "onto": onto_rev,
            "upstream": upstream_rev,
            "author": author,
        }),
    ) {
        Ok(v) => {
            if let Some(arr) = v["notices"].as_array() {
                for n in arr {
                    if let Some(s) = n.as_str() {
                        println!("{s}");
                    }
                }
            }
            let status = v["status"].as_str().unwrap_or("");
            if status == "conflicts" {
                let stopped = v["stopped_at"].as_str().unwrap_or("");
                eprintln!(
                    "CONFLICT during rebase at {}; fix conflicts, run `git add <file>`, then `git rebase --continue` (or `--skip`/`--abort`).",
                    &stopped[..stopped.len().min(10)]
                );
                if let Some(arr) = v["conflicts"].as_array() {
                    for c in arr {
                        eprintln!(
                            "  CONFLICT ({}): {}",
                            c["reason"].as_str().unwrap_or(""),
                            c["path"].as_str().unwrap_or("")
                        );
                    }
                }
                return 1;
            }
            let oid = v["commit_oid"].as_str().unwrap_or("");
            let n = v["replayed"].as_array().map_or(0, Vec::len);
            match status {
                "up_to_date" => println!("Current branch is up to date."),
                "fast_forward" => println!("Fast-forwarded to {}.", &oid[..oid.len().min(10)]),
                "aborted" => println!("Rebase aborted; HEAD restored to {}.", &oid[..oid.len().min(10)]),
                _ => println!(
                    "Successfully rebased ({n} commit(s) replayed) -> {}.",
                    &oid[..oid.len().min(10)]
                ),
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

pub(super) fn handle_revert(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let mut no_commit = false;
    let mut message: Option<String> = None;
    let mut revs = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-n" | "--no-commit" => no_commit = true,
            "-m" | "--message" => {
                if let Some(m) = args.get(i + 1) {
                    message = Some(m.clone());
                    i += 1;
                }
            }
            "--no-edit" | "--edit" => {}
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => return invalid_option(a),
            v => revs.push(v.to_string()),
        }
        i += 1;
    }
    if revs.is_empty() {
        eprintln!("fatal: revert requires a commit");
        return 128;
    }
    let author = detect_git_author();
    for rev in revs {
        match call(
            marker,
            json!({
                "op": "ws_revert",
                "name": marker.workspace,
                "rev": rev,
                "no_commit": no_commit,
                "message": message,
                "author": author,
            }),
        ) {
            Ok(v) => {
                if let Some(arr) = v["notices"].as_array() {
                    for n in arr {
                        if let Some(s) = n.as_str() {
                            println!("{s}");
                        }
                    }
                }
                if v["reverted"].as_bool() != Some(true) {
                    eprintln!("CONFLICT reverting `{rev}`; fix conflicts, run `git add`, then commit.");
                    if let Some(arr) = v["conflicts"].as_array() {
                        for c in arr {
                            eprintln!(
                                "  CONFLICT ({}): {}",
                                c["reason"].as_str().unwrap_or(""),
                                c["path"].as_str().unwrap_or("")
                            );
                        }
                    }
                    return 1;
                }
                if let Some(oid) = v["commit_oid"].as_str() {
                    println!("Reverted {rev} -> {}", &oid[..oid.len().min(10)]);
                } else {
                    println!("Reverted {rev} (staged, not committed)");
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        }
    }
    0
}

pub(super) fn handle_clean(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut force = 0;
    let mut dry_run = false;
    let mut dirs = false;
    let mut ignored = false;
    let mut only_ignored = false;
    let mut paths = Vec::new();
    let mut after_dd = false;

    let mut excludes = Vec::new();
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a.is_empty() || a.starts_with('/') {
            return invalid_option("empty or absolute path");
        }
        if after_dd {
            paths.push(qualify(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "-f" | "--force" => force += 1,
            "-n" | "--dry-run" => dry_run = true,
            "-d" => dirs = true,
            "-e" | "--exclude" => {
                let Some(rule) = iter.next() else {
                    return invalid_option(a);
                };
                excludes.push(rule.clone());
            }
            _ if a.starts_with("--exclude=") => excludes.push(a["--exclude=".len()..].to_owned()),
            _ if a.starts_with("-e") && a.len() > 2 => excludes.push(a[2..].to_owned()),
            "-x" => ignored = true,
            "-X" => only_ignored = true,
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') && !a.starts_with("--") && a.len() > 2 => {
                for ch in a[1..].chars() {
                    match ch {
                        'f' => force += 1,
                        'n' => dry_run = true,
                        'd' => dirs = true,
                        'x' => ignored = true,
                        'X' => only_ignored = true,
                        'q' => {}
                        _ => return invalid_option(a),
                    }
                }
            }
            _ if a.starts_with('-') => return invalid_option(a),
            p => paths.push(qualify(rel_prefix, p)),
        }
    }
    // An explicit pathspec implies recursion. With only exclusions Git clean
    // still limits the implicit positive selection to the current directory.
    dirs |= !paths.is_empty();
    for path in &mut paths {
        if path.is_empty() {
            *path = ".".to_owned();
        }
    }
    if !rel_prefix.is_empty() && Paths::new(&paths).is_ok_and(|spec| !spec.has_positive()) {
        paths.push(format!(":(literal){rel_prefix}"));
    }
    if ignored && only_ignored {
        return invalid_option("-x and -X");
    }
    if !dry_run && force == 0 {
        eprintln!("fatal: clean requires -f (--force) or -n (--dry-run)");
        return 128;
    }
    match call(
        marker,
        json!({
            "op": "clean_with_excludes",
            "git_clean": true,
            "name": marker.workspace,
            "force": force > 0,
            "nested_repos": force > 1,
            "dry_run": dry_run,
            "dirs": dirs,
            "ignored": ignored,
            "only_ignored": only_ignored,
            "excludes": excludes,
            "prefix": rel_prefix,
            "paths": paths,
        }),
    ) {
        Ok(v) => {
            let verb = if dry_run { "Would remove" } else { "Removing" };
            if let Some(arr) = v["removed"].as_array() {
                for item in arr {
                    if let Some(p) = item.as_str() {
                        println!("{verb} {p}");
                    }
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
