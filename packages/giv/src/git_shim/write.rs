//! Human-mode mutating `git` shim handlers (ONLY active when `marker.human == true`
//! or `GIV_GIT_SHIM_MODE=human`; never reachable from agent workspaces).

use super::{call, detect_git_author, qualify_path, read_repo_config, WorkspaceMarker};
use serde_json::{json, Value};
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

pub(super) fn handle_add(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut all = false;
    let mut update_only = false;
    let mut force = false;
    let mut paths = Vec::new();
    let mut after_dd = false;
    for a in args {
        if after_dd {
            paths.push(qualify_path(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "-A" | "--all" => all = true,
            "-u" | "--update" => update_only = true,
            "-f" | "--force" => force = true,
            _ if a.starts_with('-') => {}
            p => {
                let qp = qualify_path(rel_prefix, p);
                if qp.is_empty() || qp == "." {
                    if !update_only {
                        all = true;
                    }
                } else {
                    paths.push(qp);
                }
            }
        }
    }
    if !all && !update_only && paths.is_empty() {
        eprintln!("Nothing specified, nothing added.");
        return 0;
    }

    // Auto-resolve any conflicted paths that the user explicitly `git add`s (matching standard Git workflow).
    if let Ok(st) = call(marker, json!({ "op": "ws_status", "name": marker.workspace })) {
        if st["conflicts"].as_array().is_some_and(|a| !a.is_empty()) {
            let res = call(
                marker,
                json!({
                    "op": "ws_resolve",
                    "name": marker.workspace,
                    "all": all || (update_only && paths.is_empty()),
                    "paths": paths,
                }),
            );
            if let Err(e) = res {
                eprintln!("error: {e}");
                return 1;
            }
        }
    }

    match call(
        marker,
        json!({
            "op": "ws_stage",
            "name": marker.workspace,
            "all": all,
            "update": update_only,
            "force": force,
            "paths": paths,
        }),
    ) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

pub(super) fn handle_commit(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut messages: Vec<String> = Vec::new();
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
        if after_dd {
            paths.push(qualify_path(rel_prefix, a));
            i += 1;
            continue;
        }
        match a {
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
            "-s" | "--signoff" | "--no-verify" | "-q" | "--quiet" => {}
            "--author" => {
                if let Some(au) = args.get(i + 1) {
                    author = Some(au.clone());
                    i += 1;
                }
            }
            _ if a.starts_with("--author=") => author = Some(a["--author=".len()..].to_string()),
            _ if a.starts_with('-') => {}
            p => paths.push(qualify_path(rel_prefix, p)),
        }
        i += 1;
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
            _ if a.starts_with('-') => {}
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
        let paths: Vec<String> = args[dd + 1..]
            .iter()
            .map(|p| qualify_path(rel_prefix, p))
            .collect();
        let source = before.iter().find(|a| !a.starts_with('-')).map(String::as_str);
        return match call(
            marker,
            json!({
                "op": "ws_restore",
                "name": marker.workspace,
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
        if after_dd {
            paths.push(qualify_path(rel_prefix, a));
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
                if let Some(s) = args.get(i + 1) {
                    source = Some(s.clone());
                    i += 1;
                }
            }
            _ if a.starts_with("--source=") => source = Some(a["--source=".len()..].to_string()),
            _ if a.starts_with('-') => {}
            p => paths.push(qualify_path(rel_prefix, p)),
        }
        i += 1;
    }

    let do_worktree = worktree || !staged;
    match call(
        marker,
        json!({
            "op": "ws_restore",
            "name": marker.workspace,
            "staged": staged,
            "worktree": do_worktree,
            "source": source,
            "paths": paths,
        }),
    ) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

pub(super) fn handle_reset(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let mut hard = false;
    let mut soft = false;
    let mut mixed = false;
    let mut pos = Vec::new();
    let mut paths = Vec::new();
    let mut after_dd = false;

    for a in args {
        if after_dd {
            paths.push(qualify_path(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "--hard" => hard = true,
            "--soft" => soft = true,
            "--mixed" => mixed = true,
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') => {}
            v => pos.push(v.to_string()),
        }
    }

    if !paths.is_empty() {
        return match call(
            marker,
            json!({ "op": "ws_unstage", "name": marker.workspace, "paths": paths }),
        ) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("fatal: {e}");
                128
            }
        };
    }

    // `git reset` with no args -> unstage all (matching Git's default `git reset --mixed HEAD`).
    if !hard && !soft && pos.is_empty() {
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

    // Check if single arg is a path rather than a rev (e.g. `git reset file.txt`).
    if !hard && !soft && !mixed && pos.len() == 1 {
        if call(
            marker,
            json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": pos[0] }),
        )
        .is_err()
        {
            return match call(
                marker,
                json!({
                    "op": "ws_unstage",
                    "name": marker.workspace,
                    "paths": [qualify_path(rel_prefix, &pos[0])],
                }),
            ) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("fatal: {e}");
                    128
                }
            };
        }
    }

    let target = pos.first().map(String::as_str).unwrap_or("HEAD");
    let reset_mode = if hard {
        "hard"
    } else if soft {
        "soft"
    } else {
        "mixed"
    };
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
            _ if a.starts_with('-') => {}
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
        let head_info = call(
            marker,
            json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": "HEAD" }),
        )
        .ok();
        let cur_ref = head_info
            .as_ref()
            .and_then(|v| v["target_ref"].as_str())
            .map(str::to_string);
        let head_oid = head_info
            .as_ref()
            .and_then(|v| v["oid"].as_str())
            .map(str::to_string);
        for b in pos {
            let full = if b.starts_with("refs/") {
                b.clone()
            } else {
                format!("refs/heads/{b}")
            };
            if cur_ref.as_deref() == Some(full.as_str()) {
                eprintln!("error: cannot delete branch '{b}' used by current workspace");
                return 1;
            }
            if !force {
                let br_oid = call(
                    marker,
                    json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": &full }),
                )
                .ok()
                .and_then(|v| v["oid"].as_str().map(str::to_string));
                if let (Some(bo), Some(ho)) = (br_oid, &head_oid) {
                    let mb = call(
                        marker,
                        json!({ "op": "merge_base", "workspace": marker.workspace, "a": &bo, "b": ho }),
                    )
                    .ok()
                    .and_then(|v| v["merge_base"].as_str().map(str::to_string));
                    if mb.as_deref() != Some(bo.as_str()) {
                        eprintln!(
                            "error: the branch '{b}' is not fully merged.\nIf you are sure you want to delete it, run 'git branch -D {b}'."
                        );
                        return 1;
                    }
                }
            }
            if let Err(e) = call(marker, json!({ "op": "ref_del", "name": full })) {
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

pub(super) fn handle_stash(marker: &WorkspaceMarker, rel_prefix: &str, args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("push");
    let (action, rest) = match sub {
        "push" | "save" | "list" | "pop" | "apply" | "drop" => (sub, &args[1..]),
        _ => ("push", args),
    };
    match action {
        "push" | "save" => {
            let mut msg: Option<String> = None;
            let mut keep_index = false;
            let mut paths = Vec::new();
            let mut after_dd = false;
            let mut i = 0;
            while i < rest.len() {
                let a = rest[i].as_str();
                if after_dd {
                    paths.push(qualify_path(rel_prefix, a));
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
                    "-u" | "--include-untracked" => {}
                    _ if a.starts_with('-') => {}
                    v => {
                        if action == "save" && msg.is_none() {
                            msg = Some(v.to_string());
                        } else {
                            paths.push(qualify_path(rel_prefix, v));
                        }
                    }
                }
                i += 1;
            }
            match call(
                marker,
                json!({
                    "op": "ws_stash_push",
                    "name": marker.workspace,
                    "message": msg,
                    "keep_index": keep_index,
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
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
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
            let spec = rest.iter().find(|a| !a.starts_with('-')).map(String::as_str);
            match call(
                marker,
                json!({
                    "op": "ws_stash_apply",
                    "name": marker.workspace,
                    "stash": spec,
                    "pop": action == "pop",
                }),
            ) {
                Ok(v) => {
                    if v["applied"].as_bool() != Some(true) {
                        eprintln!("CONFLICT applying stash: {}", v["conflicts"]);
                        return 1;
                    }
                    if v["popped"].as_bool() == Some(true) {
                        println!("Dropped {}", v["stash"]["id"].as_str().unwrap_or("stash"));
                    }
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        "drop" => {
            let spec = rest.iter().find(|a| !a.starts_with('-')).map(String::as_str);
            match call(
                marker,
                json!({ "op": "ws_stash_drop", "name": marker.workspace, "stash": spec }),
            ) {
                Ok(v) => {
                    println!("Dropped {}", v["stash"]["id"].as_str().unwrap_or("stash"));
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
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
            _ if a.starts_with('-') => {}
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
            "--abort" => action = "abort",
            "--continue" => action = "continue",
            "-m" => {
                if let Some(m) = args.get(i + 1) {
                    message = Some(m.clone());
                    i += 1;
                }
            }
            "--no-ff" | "--ff" | "--no-edit" => {}
            _ if a.starts_with('-') => {}
            v => revs.push(v.to_string()),
        }
        i += 1;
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
    let Some(rev) = revs.first() else {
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

pub(super) fn handle_push(marker: &WorkspaceMarker, args: &[String]) -> i32 {
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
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

    let head_ref = call(
        marker,
        json!({ "op": "resolve_rev", "workspace": marker.workspace, "rev": "HEAD" }),
    )
    .ok()
    .and_then(|v| v["target_ref"].as_str().map(str::to_string))
    .unwrap_or_else(|| "refs/heads/main".into());

    let normalize_ref = |s: &str| -> String {
        if s.starts_with("refs/") {
            s.to_string()
        } else {
            format!("refs/heads/{s}")
        }
    };
    let (src_ref, target_ref) = match pos.get(1) {
        Some(spec) => {
            if let Some((s, d)) = spec.split_once(':') {
                let src = if s.is_empty() || s == "HEAD" {
                    head_ref.clone()
                } else {
                    normalize_ref(s)
                };
                let dst = if d.is_empty() {
                    src.clone()
                } else {
                    normalize_ref(d)
                };
                (src, dst)
            } else {
                let r = if *spec == "HEAD" {
                    head_ref.clone()
                } else {
                    normalize_ref(spec)
                };
                (r.clone(), r)
            }
        }
        None => (head_ref.clone(), head_ref.clone()),
    };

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
                println!(
                    "Exported {} -> {} ({} commit(s))",
                    src_ref,
                    target_ref,
                    v["export"]["exported_commits"].as_u64().unwrap_or(0)
                );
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
                println!("Pushed {src_ref} -> {url} ({target_ref})");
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
    let dst_ref = if src_ref == "HEAD" {
        "refs/remotes/origin/HEAD".to_string()
    } else if src_ref.starts_with("refs/") {
        src_ref.to_string()
    } else {
        format!("refs/remotes/origin/{src_ref}")
    };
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
    let mut force = false;
    let mut pos: Vec<&String> = Vec::new();
    let mut after_dd = false;
    for a in args {
        if after_dd {
            pos.push(a);
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "-f" | "--force" => force = true,
            _ if a.starts_with('-') => {}
            _ => pos.push(a),
        }
    }
    if pos.len() != 2 {
        eprintln!("usage: git mv [-f] <source> <destination>");
        return 128;
    }
    let src_rel = qualify_path(rel_prefix, pos[0]);
    let dst_rel = qualify_path(rel_prefix, pos[1]);
    let src = ws_root.join(&src_rel);
    let dst = ws_root.join(&dst_rel);
    if fs::symlink_metadata(&src).is_err() {
        eprintln!("fatal: bad source, source={src_rel}, destination={dst_rel}");
        return 128;
    }
    // Verify source is tracked (present in HEAD or staged) — refuse moving untracked files like real Git.
    let ls = call(
        marker,
        json!({ "op": "ls_files", "workspace": marker.workspace, "cached": true, "paths": [&src_rel] }),
    );
    let mut is_tracked = ls
        .ok()
        .and_then(|v| v["files"].as_array().map(|a| !a.is_empty()))
        .unwrap_or(false);
    if !is_tracked {
        if let Ok(st) = call(marker, json!({ "op": "ws_status", "name": marker.workspace })) {
            let prefix = format!("{src_rel}/");
            is_tracked = st["staged"]
                .as_array()
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|p| p == src_rel || p.starts_with(&prefix))
                });
        }
    }
    if !is_tracked {
        eprintln!("fatal: not under version control, source={src_rel}, destination={dst_rel}");
        return 128;
    }
    let final_dst = if dst.is_dir() {
        match src.file_name() {
            Some(n) => dst.join(n),
            None => dst,
        }
    } else {
        dst
    };
    if !force && fs::symlink_metadata(&final_dst).is_ok() {
        eprintln!(
            "fatal: destination exists, source={src_rel}, destination={}",
            final_dst
                .strip_prefix(ws_root)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| dst_rel.clone())
        );
        return 128;
    }
    if let Err(e) = fs::rename(&src, &final_dst) {
        eprintln!("fatal: mv failed: {e}");
        return 128;
    }
    // Stage both sides of the move (matches real `git mv`).
    let final_rel = final_dst
        .strip_prefix(ws_root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(dst_rel);
    let _ = call(
        marker,
        json!({ "op": "ws_stage", "name": marker.workspace, "paths": [src_rel, final_rel] }),
    );
    0
}

pub(super) fn handle_rm(
    ws_root: &Path,
    rel_prefix: &str,
    marker: &WorkspaceMarker,
    args: &[String],
) -> i32 {
    let mut recursive = false;
    let mut cached = false;
    let mut force = false;
    let mut pos: Vec<String> = Vec::new();
    let mut after_dd = false;
    for a in args {
        if after_dd {
            pos.push(qualify_path(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "-r" => recursive = true,
            "-f" | "--force" => force = true,
            "--cached" => cached = true,
            _ if a.starts_with('-') && !a.starts_with("--") && a.len() > 2 => {
                for ch in a[1..].chars() {
                    match ch {
                        'r' => recursive = true,
                        'f' => force = true,
                        _ => {}
                    }
                }
            }
            _ if a.starts_with('-') => {}
            p => pos.push(qualify_path(rel_prefix, p)),
        }
    }
    if pos.is_empty() {
        eprintln!("usage: git rm [-r] [-f] [--cached] <path...>");
        return 128;
    }
    if cached {
        return match call(
            marker,
            json!({ "op": "ws_stage", "name": marker.workspace, "rm_cached": true, "paths": pos }),
        ) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("fatal: {e}");
                128
            }
        };
    }
    // Without `-f`, refuse removing files with uncommitted local modifications (matching real Git).
    if !force {
        if let Ok(st) = call(marker, json!({ "op": "ws_status", "name": marker.workspace })) {
            if let Some(entries) = st["entries"].as_array() {
                let mut dirty: Vec<String> = Vec::new();
                for e in entries {
                    let Some(ep) = e["path"].as_str() else { continue };
                    let matched = pos.iter().any(|p| {
                        let c = p.trim_matches('/');
                        ep == c || (recursive && ep.starts_with(&format!("{c}/")))
                    });
                    if matched {
                        let kind = e["kind"].as_str().unwrap_or("");
                        if matches!(kind, "modified" | "added") || e["staged"].as_bool() == Some(true) {
                            dirty.push(ep.to_string());
                        }
                    }
                }
                if !dirty.is_empty() {
                    eprintln!(
                        "error: the following file(s) have local modifications:\n    {}\n(use --cached to keep the file, or -f to force removal)",
                        dirty.join("\n    ")
                    );
                    return 1;
                }
            }
        }
    }
    for p in &pos {
        let full = ws_root.join(p);
        let res = if full.is_dir() && recursive {
            fs::remove_dir_all(&full)
        } else {
            fs::remove_file(&full)
        };
        if let Err(e) = res {
            eprintln!("fatal: rm '{p}' failed: {e}");
            return 128;
        }
    }
    // Always stage deletions (matches real `git rm`).
    let _ = call(
        marker,
        json!({ "op": "ws_stage", "name": marker.workspace, "paths": pos }),
    );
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
            "--continue" => action = "continue",
            "--skip" => action = "skip",
            "--abort" => action = "abort",
            "--onto" => {
                if let Some(v) = args.get(i + 1) {
                    onto = Some(v.clone());
                    i += 1;
                }
            }
            _ if a.starts_with("--onto=") => onto = Some(a["--onto=".len()..].to_string()),
            "-i" | "--interactive" => {
                eprintln!("error: interactive rebase (`-i`) is not supported in giv; pass `<onto>` directly or use `--continue`/`--skip`/`--abort`");
                return 2;
            }
            _ if a.starts_with('-') => {}
            v => pos.push(v.to_string()),
        }
        i += 1;
    }

    let (onto_rev, upstream_rev) = if action == "start" {
        if let Some(o) = onto {
            let up = pos.first().cloned().unwrap_or_else(|| o.clone());
            (Some(o), Some(up))
        } else if let Some(u) = pos.first() {
            (Some(u.clone()), Some(u.clone()))
        } else {
            eprintln!("usage: git rebase [--onto <newbase>] <upstream> | --continue | --skip | --abort");
            return 128;
        }
    } else {
        (None, None)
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
            _ if a.starts_with('-') => {}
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
    let mut force = false;
    let mut dry_run = false;
    let mut dirs = false;
    let mut ignored = false;
    let mut only_ignored = false;
    let mut paths = Vec::new();
    let mut after_dd = false;

    for a in args {
        if after_dd {
            paths.push(qualify_path(rel_prefix, a));
            continue;
        }
        match a.as_str() {
            "--" => after_dd = true,
            "-f" | "--force" => force = true,
            "-n" | "--dry-run" => dry_run = true,
            "-d" => dirs = true,
            "-x" => ignored = true,
            "-X" => only_ignored = true,
            "-q" | "--quiet" => {}
            _ if a.starts_with('-') && !a.starts_with("--") && a.len() > 2 => {
                for ch in a[1..].chars() {
                    match ch {
                        'f' => force = true,
                        'n' => dry_run = true,
                        'd' => dirs = true,
                        'x' => ignored = true,
                        'X' => only_ignored = true,
                        _ => {}
                    }
                }
            }
            _ if a.starts_with('-') => {}
            p => paths.push(qualify_path(rel_prefix, p)),
        }
    }
    if !dry_run && !force {
        eprintln!("fatal: clean requires -f (--force) or -n (--dry-run)");
        return 128;
    }
    match call(
        marker,
        json!({
            "op": "ws_clean",
            "name": marker.workspace,
            "force": force,
            "dry_run": dry_run,
            "dirs": dirs,
            "ignored": ignored,
            "only_ignored": only_ignored,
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
