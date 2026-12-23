//! Human daily-coding CLI commands and auto-managed local daemon registry (`giv open`,
//! `giv daemon ensure|status|stop`, `giv ws`, `giv branch`, `giv switch`, `giv stage`/`unstage`,
//! `giv restore`, `giv stash`, `giv merge`, `giv cherry-pick`, `giv resolve`, `giv blame`,
//! `giv describe`, `giv push`, `giv pull`).

use super::{daemon_control, die, discover_ctx, get_opt, has_flag, parse_opt, positional, rpc_call_ctx};
use crate::daemon::rpc_call;
use crate::git_bridge;
use crate::git_shim;
use crate::meta::{now_unix, MetaStore, RepoConfig};
use crate::workspace::{make_dir, write_whole};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DaemonEntry {
    pub slug: String,
    pub git_repo: PathBuf,
    pub repo_dir: PathBuf,
    pub state_dir: PathBuf,
    pub mount: PathBuf,
    pub control: PathBuf,
    pub default_ws: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Registry {
    entries: BTreeMap<String, DaemonEntry>,
}

fn giv_home() -> PathBuf {
    if let Ok(v) = env::var("GIV_HOME") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Ok(xdg) = env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("giv");
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local/share/giv")
}

fn giv_mount_root() -> PathBuf {
    if let Ok(v) = env::var("GIV_MOUNT_ROOT") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    let tag = crate::sys::current_user_tag();
    #[cfg(unix)]
    {
        PathBuf::from(format!("/tmp/giv-mnt-{tag}"))
    }
    #[cfg(not(unix))]
    {
        env::temp_dir().join(format!("giv-mnt-{tag}"))
    }
}

fn giv_sock_root() -> PathBuf {
    if let Ok(v) = env::var("GIV_SOCK_ROOT") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    let tag = crate::sys::current_user_tag();
    #[cfg(unix)]
    {
        PathBuf::from(format!("/tmp/giv-ctl-{tag}"))
    }
    #[cfg(not(unix))]
    {
        env::temp_dir().join(format!("giv-ctl-{tag}"))
    }
}

fn registry_path() -> PathBuf {
    giv_home().join("registry.json")
}

fn load_registry() -> Registry {
    let p = registry_path();
    fs::read(&p)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_registry(reg: &Registry) -> io::Result<()> {
    let p = registry_path();
    if let Some(parent) = p.parent() {
        make_dir(parent, true)?;
    }
    let bytes = serde_json::to_vec_pretty(reg).map_err(io::Error::other)?;
    write_whole(&p, &bytes)
}

fn make_slug(canon_repo: &Path) -> String {
    let base = canon_repo
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo");
    let clean: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .take(24)
        .collect();
    let mut h = Sha1::new();
    h.update(canon_repo.to_string_lossy().as_bytes());
    let digest = h.finalize();
    let hex: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    let prefix = clean.trim_matches('-');
    if prefix.is_empty() {
        format!("repo-{hex}")
    } else {
        format!("{prefix}-{hex}")
    }
}

fn ensure_daemon(entry: &DaemonEntry) -> io::Result<bool> {
    match daemon_control::probe_registered(&entry.control, &entry.state_dir) {
        daemon_control::DaemonProbe::Running(_) => return Ok(false),
        daemon_control::DaemonProbe::Unknown(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "cannot determine whether {} is running: {error}",
                    entry.control.display()
                ),
            ))
        }
        daemon_control::DaemonProbe::Stopped => {}
    }
    make_dir(&entry.state_dir, true)?;
    make_dir(&entry.mount, true)?;
    if let Some(parent) = entry.control.parent() {
        make_dir(parent, true)?;
    }
    let log_path = entry.state_dir.join("givd.log");
    let mut log_opts = OpenOptions::new();
    log_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log_opts.mode(0o600);
    }
    let log_file = log_opts.open(&log_path)?;
    let log_err = log_file.try_clone()?;

    let exe = env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.args([
        "daemon",
        "--repo",
        &entry.repo_dir.to_string_lossy(),
        "--state",
        &entry.state_dir.to_string_lossy(),
        "--control",
        &entry.control.to_string_lossy(),
        "--threads",
        "32",
        &entry.mount.to_string_lossy(),
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    crate::sys::detach_daemon_cmd(&mut cmd);
    let mut child = cmd.spawn()?;

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        match daemon_control::probe(&entry.control, Duration::from_millis(500)) {
            daemon_control::DaemonProbe::Running(_) => return Ok(true),
            daemon_control::DaemonProbe::Stopped | daemon_control::DaemonProbe::Unknown(_) => {}
        }
        if let Ok(Some(status)) = child.try_wait() {
            let tail = fs::read_to_string(&log_path)
                .ok()
                .map(|s| s.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            return Err(io::Error::other(format!(
                "givd exited prematurely ({status}); log {}:\n{tail}",
                log_path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("givd did not become ready within 20s (log: {})", log_path.display()),
    ))
}

pub(crate) fn try_autostart_by_socket(sock: &Path) -> io::Result<bool> {
    let reg = load_registry();
    if let Some(entry) = reg.entries.values().find(|e| e.control == sock) {
        return ensure_daemon(entry);
    }
    Ok(false)
}

fn detect_git_branch(git_repo: &Path) -> Option<String> {
    let real_git = git_shim::find_real_git();
    let out = Command::new(real_git)
        .args(["-C", &git_repo.to_string_lossy(), "symbolic-ref", "--short", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn ensure_git_shim_symlink() -> Option<PathBuf> {
    let exe = env::current_exe().ok().and_then(|p| fs::canonicalize(p).ok())?;
    let shim_dir = giv_home().join("shim");
    let _ = make_dir(&shim_dir, true);
    let link = shim_dir.join(if cfg!(windows) { "git.exe" } else { "git" });
    let up_to_date = fs::canonicalize(&link).ok().as_ref() == Some(&exe);
    if !up_to_date {
        let _ = crate::sys::install_git_shim(&exe, &shim_dir);
    }
    Some(shim_dir)
}

fn is_git_shim_first_on_path() -> bool {
    let Ok(me) = env::current_exe().and_then(fs::canonicalize) else {
        return false;
    };
    let Ok(path_var) = env::var("PATH") else {
        return false;
    };
    let git_bin = if cfg!(windows) { "git.exe" } else { "git" };
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(git_bin);
        if cand.is_file() {
            return fs::canonicalize(&cand).ok().as_ref() == Some(&me);
        }
    }
    false
}

pub(crate) fn cmd_open(args: &[String]) {
    let src_ref = get_opt(args, "--ref").unwrap_or("HEAD");
    let explicit_branch = get_opt(args, "--branch").map(str::to_string);
    let explicit_mount = get_opt(args, "--mount").map(PathBuf::from);
    let explicit_state = get_opt(args, "--state").map(PathBuf::from);
    let copy_objects = has_flag(args, "--copy");
    let skip_admission = has_flag(args, "--skip-admission");
    let as_json = has_flag(args, "--json");
    let pos = positional(args, &["--ref", "--branch", "--mount", "--state"]);

    let raw_repo = pos
        .first()
        .unwrap_or_else(|| die("usage: giv open <git-repo> [ws-name] [--ref <ref>] [--branch <branch>]"));
    let ws_name = pos.get(1).map(String::as_str).unwrap_or("main");
    let canon_repo = fs::canonicalize(raw_repo)
        .unwrap_or_else(|e| die(format!("cannot access git repo `{raw_repo}`: {e}")));

    let slug = make_slug(&canon_repo);
    let mut reg = load_registry();
    let entry = reg.entries.entry(slug.clone()).or_insert_with(|| {
        let home = giv_home();
        DaemonEntry {
            slug: slug.clone(),
            git_repo: canon_repo.clone(),
            repo_dir: home.join("repos").join(&slug),
            state_dir: explicit_state.clone().unwrap_or_else(|| home.join("state").join(&slug)),
            mount: explicit_mount.clone().unwrap_or_else(|| giv_mount_root().join(&slug)),
            control: giv_sock_root().join(format!("{slug}.sock")),
            default_ws: ws_name.to_string(),
            created_at: now_unix(),
        }
    });
    if let Some(m) = explicit_mount {
        entry.mount = m;
    }
    if let Some(s) = explicit_state {
        entry.state_dir = s;
    }
    let entry = entry.clone();

    let branch_name = explicit_branch
        .or_else(|| detect_git_branch(&canon_repo))
        .unwrap_or_else(|| "main".into());
    let branch_ref = if branch_name.starts_with("refs/") {
        branch_name.clone()
    } else {
        format!("refs/heads/{branch_name}")
    };

    if !entry.repo_dir.join("config.json").exists() {
        if !skip_admission {
            let (_, violations, _) = git_bridge::check_git_admission_detailed(&canon_repo, src_ref)
                .unwrap_or_else(|e| die(e));
            if !violations.is_empty() {
                let preview: Vec<String> = violations
                    .iter()
                    .take(5)
                    .map(|v| format!("{}: {}", v.path, v.reason))
                    .collect();
                die(format!(
                    "admission check failed ({} violation(s)): {}",
                    violations.len(),
                    preview.join("; ")
                ));
            }
        }
        let base_git_dir = if copy_objects {
            None
        } else {
            Some(canon_repo.to_string_lossy().into_owned())
        };
        let git_remote = git_bridge::read_origin_remote_url(&canon_repo);
        let cfg = RepoConfig {
            base_git_dir,
            git_remote,
            default_ref: branch_ref.clone(),
            ..Default::default()
        };
        let (store, meta) = MetaStore::init_writer(&entry.repo_dir, cfg).unwrap_or_else(|e| die(e));
        let _ = git_bridge::import_from_git(
            &store,
            &meta,
            &canon_repo,
            src_ref,
            &branch_ref,
            copy_objects,
            true,
        )
        .unwrap_or_else(|e| die(e));
        if branch_ref != "refs/heads/main" {
            if let Some(oid) = meta.get_ref(&branch_ref) {
                let _ = meta.set_ref_cas("refs/heads/main", None, oid, "open", "open", json!({}));
            }
        }
        let _ = git_bridge::import_tags_from_git(&meta, &canon_repo);
    }

    save_registry(&reg).unwrap_or_else(|e| die(format!("failed to save registry: {e}")));
    let started = ensure_daemon(&entry).unwrap_or_else(|e| die(e));

    let ws_list = rpc_call(&entry.control, &json!({ "op": "ws_list" })).unwrap_or_else(|e| die(e));
    let exists = ws_list["workspaces"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|w| w["name"].as_str() == Some(ws_name)));
    if !exists {
        rpc_call(
            &entry.control,
            &json!({
                "op": "ws_create",
                "name": ws_name,
                "human": true,
                "branch": branch_ref,
            }),
        )
        .unwrap_or_else(|e| die(e));
    }

    let shim_dir = ensure_git_shim_symlink();
    let ws_path = entry.mount.join(ws_name);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "slug": entry.slug,
                "workspace": ws_name,
                "path": ws_path,
                "mount": entry.mount,
                "control": entry.control,
                "repo": entry.repo_dir,
                "branch": branch_ref,
                "shim_dir": shim_dir,
                "daemon_started": started,
            }))
            .unwrap()
        );
    } else {
        if let Some(ref sd) = shim_dir {
            if !is_git_shim_first_on_path() {
                eprintln!(
                    "giv: tip — run `export PATH=\"{}:$PATH\"` to use standard `git` commands directly inside this workspace",
                    sd.display()
                );
            }
        }
        println!("{}", ws_path.display());
    }
}

pub(crate) fn cmd_daemon_manage(action: &str, args: &[String]) {
    let as_json = has_flag(args, "--json");
    let pos = positional(args, &[]);
    let selector = pos.first().map(String::as_str);
    let reg = load_registry();

    let matching: Vec<&DaemonEntry> = match selector {
        None => reg.entries.values().collect(),
        Some(sel) => {
            let canon = fs::canonicalize(sel).ok();
            reg.entries
                .values()
                .filter(|e| e.slug == sel || canon.as_ref().is_some_and(|c| &e.git_repo == c))
                .collect()
        }
    };

    match action {
        "status" => {
            let mut rows = Vec::new();
            for e in matching {
                let (running, state, error, workspaces, rss_kb) =
                    match daemon_control::probe_registered(&e.control, &e.state_dir) {
                        daemon_control::DaemonProbe::Running(status) => (
                            true,
                            "running",
                            None,
                            status["workspaces"].as_u64(),
                            status["rss_kb"].as_u64(),
                        ),
                        daemon_control::DaemonProbe::Stopped => (false, "stopped", None, None, None),
                        daemon_control::DaemonProbe::Unknown(error) => {
                            (false, "unknown", Some(error.to_string()), None, None)
                        }
                    };
                let mut row = json!({
                    "slug": e.slug,
                    "running": running,
                    "state": state,
                    "git_repo": e.git_repo,
                    "mount": e.mount,
                    "control": e.control,
                    "workspaces": workspaces,
                    "rss_kb": rss_kb,
                });
                if let Some(error) = error {
                    row["error"] = json!(error);
                }
                rows.push(row);
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&json!({ "daemons": rows })).unwrap());
            } else if rows.is_empty() {
                println!("no registered giv daemons");
            } else {
                for r in rows {
                    let state = match r["state"].as_str() {
                        Some("running") => format!(
                            "running (ws={}, rss={} MiB)",
                            r["workspaces"].as_u64().unwrap_or(0),
                            r["rss_kb"].as_u64().unwrap_or(0) / 1024
                        ),
                        Some("unknown") => {
                            format!("unknown ({})", r["error"].as_str().unwrap_or("status query failed"))
                        }
                        _ => "stopped".into(),
                    };
                    println!(
                        "{:28} {:26} mount={}",
                        r["slug"].as_str().unwrap_or(""),
                        state,
                        r["mount"].as_str().unwrap_or("")
                    );
                }
            }
        }
        "ensure" => {
            if matching.is_empty() {
                die("no matching registered daemon (use `giv open <git-repo>` first)");
            }
            for e in matching {
                let started = ensure_daemon(e).unwrap_or_else(|err| die(err));
                println!(
                    "{}: {} (mount={})",
                    e.slug,
                    if started { "started" } else { "already running" },
                    e.mount.display()
                );
            }
        }
        "stop" => {
            if selector.is_some() && matching.is_empty() {
                die("no matching registered daemon");
            }
            let mut failures = Vec::new();
            for e in matching {
                match daemon_control::stop(
                    &e.control,
                    &e.state_dir,
                    &e.mount,
                    daemon_control::StopTimeouts::default(),
                ) {
                    Ok(daemon_control::StopOutcome::Stopped) => println!("{}: stopped", e.slug),
                    Ok(daemon_control::StopOutcome::AlreadyStopped) => println!("{}: already stopped", e.slug),
                    Err(error) => failures.push(format!("{}: {error}", e.slug)),
                }
            }
            if !failures.is_empty() {
                die(failures.join("\n"));
            }
        }
        _ => die(format!("unknown daemon subcommand `{action}`")),
    }
}

pub(crate) fn cmd_ws(args: &[String]) {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    let ctx = discover_ctx(rest);

    match sub {
        "list" | "ls" => {
            let resp = rpc_call_ctx(&ctx, json!({ "op": "ws_list" })).unwrap_or_else(|e| die(e));
            if has_flag(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                return;
            }
            if let Some(arr) = resp["workspaces"].as_array() {
                for w in arr {
                    let name = w["name"].as_str().unwrap_or("");
                    let mark = if ctx.ws.as_deref() == Some(name) { "*" } else { " " };
                    let branch = w["target_ref"]
                        .as_str()
                        .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r))
                        .unwrap_or("(detached)");
                    let base = w["base"].as_str().unwrap_or("");
                    let mode = if w["readonly"].as_bool() == Some(true) {
                        "ro"
                    } else if w["human"].as_bool() == Some(true) {
                        "human"
                    } else {
                        "agent"
                    };
                    println!(
                        "{mark} {:20} {:16} {:10} [{mode}] {}",
                        name,
                        branch,
                        &base[..base.len().min(10)],
                        w["path"].as_str().unwrap_or("")
                    );
                }
            }
        }
        "create" | "new" => {
            let pos = positional(rest, &["--control", "--ws", "--token", "--branch", "--rev", "--base"]);
            let name = pos
                .first()
                .unwrap_or_else(|| die("usage: giv ws create <name> [--branch <b>] [--rev <r>]"));
            let readonly = has_flag(rest, "--readonly");
            let human = !readonly && !has_flag(rest, "--agent");
            let resp = rpc_call_ctx(
                &ctx,
                json!({
                    "op": "ws_create",
                    "name": name,
                    "branch": get_opt(rest, "--branch"),
                    "rev": get_opt(rest, "--rev").or_else(|| get_opt(rest, "--base")),
                    "readonly": readonly,
                    "human": human,
                }),
            )
            .unwrap_or_else(|e| die(e));
            if has_flag(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!("{}", resp["path"].as_str().unwrap_or(""));
            }
        }
        "clone" | "fork" => {
            let pos = positional(rest, &["--control", "--ws", "--token", "--branch"]);
            let src = pos.first().unwrap_or_else(|| {
                die("usage: giv ws clone <src> <dst> [--branch <b>] [--readonly] [--agent|--human] [--exclude-ignored] [--json]")
            });
            let dst = pos.get(1).unwrap_or_else(|| {
                die("usage: giv ws clone <src> <dst> [--branch <b>] [--readonly] [--agent|--human] [--exclude-ignored] [--json]")
            });
            let readonly = has_flag(rest, "--readonly");
            let human: Option<bool> = if has_flag(rest, "--agent") {
                Some(false)
            } else if has_flag(rest, "--human") {
                Some(true)
            } else {
                None
            };
            let mut req = json!({
                "op": "ws_clone",
                "src": src,
                "name": dst,
                "branch": get_opt(rest, "--branch"),
                "readonly": readonly,
                "exclude_ignored": has_flag(rest, "--exclude-ignored"),
            });
            if let Some(h) = human {
                req["human"] = json!(h);
            }
            let resp = rpc_call_ctx(&ctx, req).unwrap_or_else(|e| die(e));
            if has_flag(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!("{}", resp["path"].as_str().unwrap_or(""));
            }
        }
        "rm" | "remove" => {
            let pos = positional(rest, &["--control", "--ws", "--token"]);
            let name = pos.first().unwrap_or_else(|| die("usage: giv ws rm <name>"));
            let resp = rpc_call_ctx(
                &ctx,
                json!({
                    "op": "ws_remove",
                    "name": name,
                    "abandon_changes": has_flag(rest, "--abandon"),
                }),
            )
            .unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        }
        "path" => {
            let pos = positional(rest, &["--control", "--ws", "--token"]);
            let name = pos
                .first()
                .map(String::as_str)
                .or(ctx.ws.as_deref())
                .unwrap_or_else(|| die("usage: giv ws path <name>"));
            let resp = rpc_call_ctx(&ctx, json!({ "op": "ws_list" })).unwrap_or_else(|e| die(e));
            let found = resp["workspaces"]
                .as_array()
                .and_then(|arr| arr.iter().find(|w| w["name"].as_str() == Some(name)))
                .and_then(|w| w["path"].as_str());
            match found {
                Some(p) => println!("{p}"),
                None => die(format!("workspace `{name}` not found")),
            }
        }
        _ => die("usage: giv ws list|create|rm|path ..."),
    }
}

pub(crate) fn cmd_branch(args: &[String]) {
    let ctx = discover_ctx(args);
    let delete_soft = has_flag(args, "-d") || has_flag(args, "--delete");
    let delete_force = has_flag(args, "-D");
    let delete = delete_soft || delete_force;
    let rename_soft = has_flag(args, "-m") || has_flag(args, "--move");
    let rename_force = has_flag(args, "-M");
    let rename = rename_soft || rename_force;
    let pos = positional(args, &["--control", "--ws", "--token"]);

    if rename {
        let (old_ref, new_name) = match pos.len() {
            1 => {
                let Some(wn) = ctx.ws.as_deref() else {
                    die("cannot rename current branch without a workspace");
                };
                let cur = rpc_call_ctx(&ctx, json!({ "op": "resolve_rev", "workspace": wn, "rev": "HEAD" }))
                    .ok()
                    .and_then(|v| v["target_ref"].as_str().map(str::to_string))
                    .unwrap_or_else(|| die("cannot rename detached HEAD"));
                (cur, pos[0].clone())
            }
            2 => {
                let o = if pos[0].starts_with("refs/") {
                    pos[0].clone()
                } else {
                    format!("refs/heads/{}", pos[0])
                };
                (o, pos[1].clone())
            }
            _ => die("usage: giv branch -m|-M [<old>] <new>"),
        };
        let new_ref = if new_name.starts_with("refs/") {
            new_name.clone()
        } else {
            format!("refs/heads/{new_name}")
        };
        rpc_call_ctx(
            &ctx,
            json!({ "op": "ref_rename", "old": old_ref, "new": new_ref, "force": rename_force }),
        )
        .unwrap_or_else(|e| die(e));
        println!("renamed branch to {new_name}");
        return;
    }

    if delete {
        let name = pos.first().unwrap_or_else(|| die("usage: giv branch -d <name>"));
        let full = if name.starts_with("refs/") {
            name.clone()
        } else {
            format!("refs/heads/{name}")
        };
        if let Some(wn) = ctx.ws.as_deref() {
            if let Ok(head_v) = rpc_call_ctx(&ctx, json!({ "op": "resolve_rev", "workspace": wn, "rev": "HEAD" })) {
                if head_v["target_ref"].as_str() == Some(full.as_str()) {
                    die(format!("cannot delete branch `{name}` currently checked out"));
                }
                if !delete_force {
                    let head_oid = head_v["oid"].as_str().unwrap_or("");
                    if let Ok(br_v) = rpc_call_ctx(&ctx, json!({ "op": "resolve_rev", "workspace": wn, "rev": full })) {
                        let br_oid = br_v["oid"].as_str().unwrap_or("");
                        if !head_oid.is_empty() && !br_oid.is_empty() && br_oid != head_oid {
                            let mb = rpc_call_ctx(
                                &ctx,
                                json!({ "op": "merge_base", "workspace": wn, "a": head_oid, "b": br_oid }),
                            );
                            let merged = mb.ok().and_then(|v| v["base"].as_str().map(|s| s == br_oid)).unwrap_or(false);
                            if !merged {
                                die(format!("branch `{name}` is not fully merged (use -D to force)"));
                            }
                        }
                    }
                }
            }
        }
        rpc_call_ctx(&ctx, json!({ "op": "ref_del", "name": full })).unwrap_or_else(|e| die(e));
        println!("deleted branch {name}");
        return;
    }

    if let Some(name) = pos.first() {
        let start = pos.get(1).map(String::as_str).unwrap_or("HEAD");
        let resolved = rpc_call_ctx(
            &ctx,
            json!({ "op": "resolve_rev", "workspace": ctx.ws, "rev": start }),
        )
        .unwrap_or_else(|e| die(e));
        let oid = resolved["oid"].as_str().unwrap_or("");
        let full = if name.starts_with("refs/") {
            name.clone()
        } else {
            format!("refs/heads/{name}")
        };
        let op = if has_flag(args, "-f") || has_flag(args, "--force") { "ref_set" } else { "ref_create" };
        rpc_call_ctx(&ctx, json!({ "op": op, "name": full, "oid": oid }))
            .unwrap_or_else(|e| die(e));
        println!("created branch {name} at {}", &oid[..oid.len().min(10)]);
        return;
    }

    let current = ctx.ws.as_ref().and_then(|wn| {
        rpc_call_ctx(&ctx, json!({ "op": "resolve_rev", "workspace": wn, "rev": "HEAD" }))
            .ok()
            .and_then(|v| v["target_ref"].as_str().map(str::to_string))
    });
    let refs = rpc_call_ctx(&ctx, json!({ "op": "refs" })).unwrap_or_else(|e| die(e));
    if has_flag(args, "--json") {
        println!("{}", serde_json::to_string_pretty(&refs).unwrap());
        return;
    }
    if let Some(obj) = refs["refs"].as_object() {
        for (k, v) in obj {
            if let Some(short) = k.strip_prefix("refs/heads/") {
                let mark = if current.as_deref() == Some(k.as_str()) { "*" } else { " " };
                let oid = v.as_str().unwrap_or("");
                println!("{mark} {:24} {}", short, &oid[..oid.len().min(10)]);
            }
        }
    }
}

pub(crate) fn cmd_switch(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let create = get_opt(args, "-c")
        .or_else(|| get_opt(args, "--create"))
        .or_else(|| get_opt(args, "-C"));
    let force_create = get_opt(args, "-C").is_some();
    let detach = has_flag(args, "--detach") || has_flag(args, "-d");
    let mode = if has_flag(args, "-f") || has_flag(args, "--force") {
        "reset"
    } else if has_flag(args, "-m") || has_flag(args, "--merge") {
        "merge"
    } else {
        "keep"
    };
    let pos = positional(args, &["--control", "--ws", "--token", "-c", "--create", "-C"]);

    if let Some(new_branch) = create {
        let start = pos.first().map(String::as_str).unwrap_or("HEAD");
        let full = if new_branch.starts_with("refs/") {
            new_branch.to_string()
        } else {
            format!("refs/heads/{new_branch}")
        };
        if !force_create {
            if let Ok(refs) = rpc_call_ctx(&ctx, json!({ "op": "refs" })) {
                if refs["refs"].as_object().is_some_and(|m| m.contains_key(&full)) {
                    die(format!("branch `{new_branch}` already exists (use -C to reset it)"));
                }
            }
        }
        let resolved = rpc_call_ctx(
            &ctx,
            json!({ "op": "resolve_rev", "workspace": ws, "rev": start }),
        )
        .unwrap_or_else(|e| die(e));
        let oid = resolved["oid"].as_str().unwrap_or("");
        let op = if force_create { "ref_set" } else { "ref_create" };
        rpc_call_ctx(&ctx, json!({ "op": op, "name": full, "oid": oid }))
            .unwrap_or_else(|e| die(e));
        let resp = rpc_call_ctx(
            &ctx,
            json!({
                "op": "ws_sync",
                "name": ws,
                "target": oid,
                "mode": mode,
                "target_ref": full,
            }),
        )
        .unwrap_or_else(|e| die(e));
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        if resp["synced"].as_bool() != Some(true) {
            std::process::exit(1);
        }
        return;
    }

    let target = pos
        .first()
        .unwrap_or_else(|| die("usage: giv switch [-c <new-branch>] <branch-or-rev>"));
    let refs = rpc_call_ctx(&ctx, json!({ "op": "refs" })).unwrap_or_else(|e| die(e));
    let full_branch = if target.starts_with("refs/heads/") {
        target.clone()
    } else {
        format!("refs/heads/{target}")
    };
    let branch_ref = if !detach
        && refs["refs"]
            .as_object()
            .is_some_and(|m| m.contains_key(&full_branch))
    {
        Some(full_branch)
    } else {
        None
    };

    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_sync",
            "name": ws,
            "target": target,
            "mode": mode,
            "target_ref": branch_ref,
            "detach": detach || branch_ref.is_none(),
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    if resp["synced"].as_bool() != Some(true) {
        std::process::exit(1);
    }
}

pub(crate) fn cmd_stage(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let mut all = has_flag(args, "-a") || has_flag(args, "--all") || has_flag(args, "-A");
    let update = has_flag(args, "-u") || has_flag(args, "--update");
    let force = has_flag(args, "-f") || has_flag(args, "--force");
    let mut pos = positional(args, &["--control", "--ws", "--token"]);
    if pos.iter().any(|p| p == ".") {
        if !update {
            all = true;
        }
        pos.retain(|p| p != ".");
    }
    if !all && !update && pos.is_empty() {
        die("usage: giv add [-A|--all] [-u|--update] [-f|--force] <path...>");
    }
    if let Ok(st) = rpc_call_ctx(&ctx, json!({ "op": "ws_status", "name": ws })) {
        if st["conflicts"].as_array().is_some_and(|a| !a.is_empty()) {
            rpc_call_ctx(
                &ctx,
                json!({
                    "op": "ws_resolve",
                    "name": ws,
                    "all": all || (update && pos.is_empty()),
                    "paths": pos,
                }),
            )
            .unwrap_or_else(|e| die(e));
        }
    }
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "ws_stage", "name": ws, "all": all, "update": update, "force": force, "paths": pos }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_unstage(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let all = has_flag(args, "-a") || has_flag(args, "--all");
    let pos = positional(args, &["--control", "--ws", "--token"]);
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "ws_unstage", "name": ws, "all": all || pos.is_empty(), "paths": pos }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_reset(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let hard = has_flag(args, "--hard");
    let soft = has_flag(args, "--soft");
    let mixed = has_flag(args, "--mixed");
    let has_dd = args.iter().any(|a| a == "--");
    let pos = positional(args, &["--control", "--ws", "--token"]);

    if has_dd && !pos.is_empty() {
        let resp = rpc_call_ctx(&ctx, json!({ "op": "ws_unstage", "name": ws, "paths": pos }))
            .unwrap_or_else(|e| die(e));
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }
    if !hard && !soft && pos.is_empty() {
        let resp = rpc_call_ctx(&ctx, json!({ "op": "ws_unstage", "name": ws, "all": true }))
            .unwrap_or_else(|e| die(e));
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }
    if !hard && !soft && !mixed && pos.len() == 1 {
        if rpc_call_ctx(&ctx, json!({ "op": "resolve_rev", "workspace": ws, "rev": pos[0] })).is_err() {
            let resp = rpc_call_ctx(&ctx, json!({ "op": "ws_unstage", "name": ws, "paths": pos }))
                .unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            return;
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
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "ws_reset", "name": ws, "target": target, "mode": reset_mode }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_rebase(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let action = if has_flag(args, "--continue") {
        "continue"
    } else if has_flag(args, "--skip") {
        "skip"
    } else if has_flag(args, "--abort") {
        "abort"
    } else {
        "start"
    };
    let onto_opt = get_opt(args, "--onto").map(str::to_string);
    let author = get_opt(args, "--author")
        .map(str::to_string)
        .unwrap_or_else(git_shim::detect_git_author);
    let pos = positional(args, &["--control", "--ws", "--token", "--onto", "--author"]);
    let (onto, upstream) = if action == "start" {
        if let Some(o) = onto_opt {
            let up = pos.first().cloned().unwrap_or_else(|| o.clone());
            (Some(o), Some(up))
        } else if let Some(u) = pos.first() {
            (Some(u.clone()), Some(u.clone()))
        } else {
            die("usage: giv rebase [--onto <newbase>] <upstream> | --continue | --skip | --abort");
        }
    } else {
        (None, None)
    };
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_rebase",
            "name": ws,
            "action": action,
            "onto": onto,
            "upstream": upstream,
            "author": author,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    if resp["status"].as_str() == Some("conflicts") {
        std::process::exit(1);
    }
}

// Do not let a filename after `--` enable force, change the source or
// redirect an operation to a different workspace.
fn worktree_args(args: &[String]) -> (&[String], Vec<&str>, &[String]) {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let opts = &args[..end];
    let mut local = Vec::new();
    let mut it = opts.iter();
    while let Some(a) = it.next() {
        if super::GLOBAL_VALUE_FLAGS.contains(&a.as_str()) {
            it.next().unwrap_or_else(|| die("missing global option value"));
        } else if !super::GLOBAL_VALUE_FLAGS
            .iter()
            .any(|flag| a.starts_with(&format!("{flag}=")))
        {
            local.push(a.as_str());
        }
    }
    (opts, local, args.get(end + 1..).unwrap_or_default())
}

fn worktree_paths<'a>(mut paths: Vec<&'a str>, tail: &'a [String]) -> Vec<&'a str> {
    paths.extend(tail.iter().map(String::as_str));
    if paths.iter().any(|p| p.is_empty() || p.starts_with('/')) {
        die("expected a nonempty workspace-relative path");
    }
    paths
}

pub(crate) fn cmd_clean(args: &[String]) {
    let (opts, local, tail) = worktree_args(args);
    let ctx = discover_ctx(opts);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let (mut force, mut dry_run, mut dirs, mut ignored, mut only_ignored) = (false, false, false, false, false);
    let mut paths = Vec::new();
    for a in local {
        match a {
            "--force" => force = true,
            "--dry-run" => dry_run = true,
            "-" => die("use -- before a filename beginning with '-'"),
            _ if a.starts_with('-') => {
                for ch in a[1..].chars() {
                    match ch {
                        'f' => force = true,
                        'n' => dry_run = true,
                        'd' => dirs = true,
                        'x' => ignored = true,
                        'X' => only_ignored = true,
                        _ => die("unsupported clean option"),
                    }
                }
            }
            _ => paths.push(a),
        }
    }
    if ignored && only_ignored {
        die("cannot combine -x and -X");
    }
    let pos = worktree_paths(paths, tail);
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_clean",
            "name": ws,
            "force": force,
            "dry_run": dry_run,
            "dirs": dirs,
            "ignored": ignored,
            "only_ignored": only_ignored,
            "paths": pos,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_restore(args: &[String]) {
    let (opts, local, tail) = worktree_args(args);
    let ctx = discover_ctx(opts);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let (mut staged, mut worktree, mut source) = (false, false, None);
    let mut paths = Vec::new();
    let mut it = local.into_iter();
    while let Some(a) = it.next() {
        match a {
            "-S" | "--staged" => staged = true,
            "-W" | "--worktree" => worktree = true,
            "-SW" | "-WS" => {
                staged = true;
                worktree = true;
            }
            "-s" | "--source" => source = Some(it.next().unwrap_or_else(|| die("missing restore source"))),
            _ if a.starts_with("--source=") || a.starts_with("-s=") => source = Some(a.split_once('=').unwrap().1),
            _ if a.starts_with('-') => die("unsupported restore option"),
            _ => paths.push(a),
        }
    }
    worktree |= !staged;
    let pos = worktree_paths(paths, tail);
    if pos.is_empty() {
        die("usage: giv restore [--staged] [--worktree] [--source <rev>] <path...>");
    }
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_restore",
            "name": ws,
            "staged": staged,
            "worktree": worktree,
            "source": source,
            "paths": pos,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_stash(args: &[String]) {
    let sub = args.first().map(String::as_str).unwrap_or("push");
    let (action, rest) = match sub {
        "push" | "save" | "list" | "pop" | "apply" | "drop" => (sub, &args[1..]),
        _ => ("push", args),
    };
    let ctx = discover_ctx(rest);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));

    let resp = match action {
        "push" | "save" => {
            let msg = get_opt(rest, "-m").or_else(|| get_opt(rest, "--message"));
            let keep_index = has_flag(rest, "--keep-index") || has_flag(rest, "-k");
            let pos = positional(rest, &["--control", "--ws", "--token", "-m", "--message"]);
            rpc_call_ctx(
                &ctx,
                json!({
                    "op": "ws_stash_push",
                    "name": ws,
                    "message": msg,
                    "keep_index": keep_index,
                    "paths": pos,
                }),
            )
            .unwrap_or_else(|e| die(e))
        }
        "list" => rpc_call_ctx(&ctx, json!({ "op": "ws_stash_list", "name": ws }))
            .unwrap_or_else(|e| die(e)),
        "pop" | "apply" => {
            let pos = positional(rest, &["--control", "--ws", "--token"]);
            rpc_call_ctx(
                &ctx,
                json!({
                    "op": "ws_stash_apply",
                    "name": ws,
                    "stash": pos.first(),
                    "pop": action == "pop",
                }),
            )
            .unwrap_or_else(|e| die(e))
        }
        "drop" => {
            let pos = positional(rest, &["--control", "--ws", "--token"]);
            rpc_call_ctx(
                &ctx,
                json!({ "op": "ws_stash_drop", "name": ws, "stash": pos.first() }),
            )
            .unwrap_or_else(|e| die(e))
        }
        _ => die("usage: giv stash push|list|pop|apply|drop ..."),
    };
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    if matches!(action, "pop" | "apply") && resp["applied"].as_bool() != Some(true) {
        std::process::exit(1);
    }
}

pub(crate) fn cmd_merge(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let action = if has_flag(args, "--abort") {
        "abort"
    } else if has_flag(args, "--continue") {
        "continue"
    } else {
        "start"
    };
    let pos = positional(args, &["--control", "--ws", "--token", "-m", "--message", "--author"]);
    let rev = if action == "start" {
        Some(
            pos.first()
                .unwrap_or_else(|| die("usage: giv merge <rev> [--no-commit] [--ff-only] [-m <msg>] | --abort | --continue"))
                .clone(),
        )
    } else {
        None
    };
    let author = get_opt(args, "--author")
        .map(str::to_string)
        .unwrap_or_else(git_shim::detect_git_author);
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_merge",
            "name": ws,
            "action": action,
            "rev": rev,
            "message": get_opt(args, "-m").or_else(|| get_opt(args, "--message")),
            "author": author,
            "no_commit": has_flag(args, "--no-commit"),
            "ff_only": has_flag(args, "--ff-only"),
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    if action == "start" && resp["merged"].as_bool() != Some(true) {
        std::process::exit(1);
    }
}

pub(crate) fn cmd_cherry_pick(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let action = if has_flag(args, "--abort") {
        "abort"
    } else if has_flag(args, "--continue") {
        "continue"
    } else {
        "start"
    };
    let pos = positional(args, &["--control", "--ws", "--token", "--author"]);
    let rev = if action == "start" {
        Some(
            pos.first()
                .unwrap_or_else(|| die("usage: giv cherry-pick <rev> [--no-commit] | --abort | --continue"))
                .clone(),
        )
    } else {
        None
    };
    let author = get_opt(args, "--author")
        .map(str::to_string)
        .unwrap_or_else(git_shim::detect_git_author);
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_cherry_pick",
            "name": ws,
            "action": action,
            "rev": rev,
            "author": author,
            "no_commit": has_flag(args, "--no-commit") || has_flag(args, "-n"),
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    if action == "start" && resp["cherry_picked"].as_bool() != Some(true) {
        std::process::exit(1);
    }
}

pub(crate) fn cmd_resolve(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let side = if has_flag(args, "--ours") {
        Some("ours")
    } else if has_flag(args, "--theirs") {
        Some("theirs")
    } else {
        None
    };
    let pos = positional(args, &["--control", "--ws", "--token"]);
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_resolve",
            "name": ws,
            "list": has_flag(args, "--list") || (pos.is_empty() && !has_flag(args, "--all")),
            "all": has_flag(args, "--all"),
            "force": has_flag(args, "--force"),
            "side": side,
            "paths": pos,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_blame(args: &[String]) {
    let ctx = discover_ctx(args);
    let rev = get_opt(args, "--rev").unwrap_or("HEAD");
    let mut start_line: Option<u64> = None;
    let mut end_line: Option<u64> = None;
    if let Some(range) = get_opt(args, "-L") {
        if let Some((s, e)) = range.split_once(',') {
            start_line = s.parse().ok();
            end_line = e.parse().ok();
        }
    }
    let pos = positional(args, &["--control", "--ws", "--token", "--rev", "-L"]);
    let path = pos
        .first()
        .unwrap_or_else(|| die("usage: giv blame [-L <start>,<end>] [--rev <rev>] <path>"));
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "blame",
            "workspace": ctx.ws,
            "rev": rev,
            "path": path,
            "start_line": start_line,
            "end_line": end_line,
        }),
    )
    .unwrap_or_else(|e| die(e));
    if has_flag(args, "--json") {
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }
    if let Some(lines) = resp["lines"].as_array() {
        for l in lines {
            let oid = l["commit"].as_str().unwrap_or("");
            println!(
                "{} ({:16} {:10} {:4}) {}",
                &oid[..oid.len().min(8)],
                l["author"].as_str().unwrap_or(""),
                l["timestamp"].as_i64().unwrap_or(0),
                l["line_no"].as_u64().unwrap_or(0),
                l["text"].as_str().unwrap_or(""),
            );
        }
    }
}

pub(crate) fn cmd_describe(args: &[String]) {
    let ctx = discover_ctx(args);
    let abbrev: u64 = parse_opt(args, "--abbrev", 7);
    let pos = positional(args, &["--control", "--ws", "--token", "--abbrev"]);
    let rev = pos.first().map(String::as_str).unwrap_or("HEAD");
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "describe",
            "workspace": ctx.ws,
            "rev": rev,
            "abbrev": abbrev,
            "long": has_flag(args, "--long"),
            "always": has_flag(args, "--always"),
        }),
    )
    .unwrap_or_else(|e| die(e));
    let mut out = resp["describe"].as_str().unwrap_or("").to_string();
    if has_flag(args, "--dirty") {
        if let Some(ref wn) = ctx.ws {
            if let Ok(st) = rpc_call_ctx(&ctx, json!({ "op": "ws_status", "name": wn })) {
                let dirty = st["entries"].as_array().is_some_and(|arr| {
                    arr.iter()
                        .any(|e| matches!(e["kind"].as_str(), Some("modified" | "deleted" | "added")))
                });
                if dirty {
                    out.push_str("-dirty");
                }
            }
        }
    }
    println!("{out}");
}

fn read_ctx_repo_config(ctx: &super::Ctx) -> Option<Value> {
    let repo = match &ctx.repo {
        Some(r) => r.clone(),
        None => {
            let st = rpc_call_ctx(ctx, json!({ "op": "stat" })).ok()?;
            PathBuf::from(st["repo"].as_str()?)
        }
    };
    let text = fs::read_to_string(repo.join("config.json")).ok()?;
    serde_json::from_str(&text).ok()
}

pub(crate) fn cmd_push(args: &[String]) {
    let ctx = discover_ctx(args);
    let cfg = read_ctx_repo_config(&ctx);
    let head_ref = ctx
        .ws
        .as_ref()
        .and_then(|wn| {
            rpc_call_ctx(&ctx, json!({ "op": "resolve_rev", "workspace": wn, "rev": "HEAD" }))
                .ok()
                .and_then(|v| v["target_ref"].as_str().map(str::to_string))
        })
        .unwrap_or_else(|| "refs/heads/main".into());
    let src_ref = get_opt(args, "--ref").unwrap_or(&head_ref);
    let dst_ref = get_opt(args, "--as").unwrap_or(src_ref);

    if let Some(remote) = get_opt(args, "--remote") {
        let resp = rpc_call_ctx(
            &ctx,
            json!({
                "op": "sync_remote",
                "remote_url": remote,
                "src_ref": src_ref,
                "remote_ref": dst_ref,
            }),
        )
        .unwrap_or_else(|e| die(e));
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }

    let to_git = get_opt(args, "--to-git")
        .map(str::to_string)
        .or_else(|| {
            cfg.as_ref()
                .and_then(|v| v.get("base_git_dir"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    if let Some(git_path) = to_git {
        let resp = rpc_call_ctx(
            &ctx,
            json!({
                "op": "export_git",
                "git_path": git_path,
                "src_ref": src_ref,
                "dst_ref": dst_ref,
            }),
        )
        .unwrap_or_else(|e| die(e));
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }

    if let Some(remote) = cfg
        .as_ref()
        .and_then(|v| v.get("git_remote"))
        .and_then(Value::as_str)
    {
        let resp = rpc_call_ctx(
            &ctx,
            json!({
                "op": "sync_remote",
                "remote_url": remote,
                "src_ref": src_ref,
                "remote_ref": dst_ref,
            }),
        )
        .unwrap_or_else(|e| die(e));
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }
    die("no --to-git, --remote, base_git_dir, or git_remote configured");
}

pub(crate) fn cmd_pull(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let cfg = read_ctx_repo_config(&ctx);
    let from_git = get_opt(args, "--from-git")
        .map(str::to_string)
        .or_else(|| {
            cfg.as_ref()
                .and_then(|v| v.get("base_git_dir"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| die("no --from-git or base_git_dir configured"));
    let src_ref = get_opt(args, "--ref").unwrap_or("HEAD");
    let fetch_ref = "refs/remotes/origin/FETCH_HEAD";
    let imp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "import_git",
            "git_path": from_git,
            "src_ref": src_ref,
            "dst_ref": fetch_ref,
            "copy_objects": false,
            "import_tags": true,
        }),
    )
    .unwrap_or_else(|e| die(e));
    let author = git_shim::detect_git_author();
    let merged = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_merge",
            "name": ws,
            "rev": fetch_ref,
            "author": author,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({ "import": imp, "merge": merged })).unwrap()
    );
    if merged["merged"].as_bool() != Some(true) {
        std::process::exit(1);
    }
}

pub(crate) fn cmd_sparse(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.as_deref().unwrap_or_else(|| die("--ws required"));
    let sub = args.first().map(String::as_str).unwrap_or("show");
    let (mode, rest) = match sub {
        "show" | "set" | "add" | "clear" => (sub, &args[1..]),
        _ => ("show", args),
    };
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    let mut in_exclude = false;
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        match a {
            "--exclude" | "-x" => {
                in_exclude = true;
            }
            "--include" | "-i" => {
                in_exclude = false;
            }
            "--control" | "--ws" | "--token" => {
                i += 1;
            }
            s if s.starts_with('-') => {}
            p => {
                if in_exclude {
                    exclude.push(p.to_string());
                } else {
                    include.push(p.to_string());
                }
            }
        }
        i += 1;
    }
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_sparse",
            "name": ws,
            "mode": mode,
            "include": include,
            "exclude": exclude,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_history(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.as_deref().unwrap_or_else(|| die("--ws required"));
    let limit: u64 = parse_opt(args, "-n", 32);
    let resp = rpc_call_ctx(&ctx, json!({ "op": "ws_history", "name": ws, "limit": limit }))
        .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_rewind(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.as_deref().unwrap_or_else(|| die("--ws required"));
    let (before_dd, after_dd) = match args.iter().position(|a| a == "--") {
        Some(idx) => (&args[..idx], args[idx + 1..].to_vec()),
        None => (args, Vec::new()),
    };
    let pos = positional(before_dd, &["--control", "--ws", "--token"]);
    let target = pos.first().cloned();
    let mut paths = if pos.len() > 1 { pos[1..].to_vec() } else { Vec::new() };
    paths.extend(after_dd);

    let mut req = if let Some(t) = target {
        json!({ "op": "ws_rewind", "name": ws, "snapshot_id": t })
    } else {
        json!({ "op": "ws_rewind", "name": ws, "steps": 1 })
    };
    if !paths.is_empty() {
        req["paths"] = json!(paths);
    }
    let resp = rpc_call_ctx(&ctx, req).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}
