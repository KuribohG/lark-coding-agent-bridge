//! Core repository, daemon server, snapshot, commit, landing, observation, and plumbing CLI commands.

use super::{die, discover_ctx, get_opt, has_flag, parse_opt, parse_opt_some, positional, rpc_call_ctx};
use crate::daemon::{self, rpc_call};
use crate::exec;
use crate::git_bridge;
use crate::git_shim;
use crate::lfs::LfsStore;
use crate::meta::{self, MetaStore, RepoConfig};
use crate::sandbox::{SandboxMode, SandboxNet, SandboxPolicy};
use crate::store::{self, ObjectStore};
use crate::submodule::SubmoduleRegistry;
use crate::tap;
use crate::workspace::{self, ReadCtx};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::exit;

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, md: &log::Metadata) -> bool {
        md.level()
            <= if md.target().starts_with("fuser") {
                log::Level::Error
            } else {
                log::Level::Info
            }
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if record.target().starts_with("fuser")
            && record.args().to_string().starts_with("Failed to send FUSE reply: No such file")
        {
            return;
        }
        eprintln!("givd {:5} {}", record.level(), record.args());
    }

    fn flush(&self) {}
}

pub(crate) fn cmd_init(args: &[String]) {
    let from_git = get_opt(args, "--from-git").map(PathBuf::from);
    let src_ref = get_opt(args, "--ref").unwrap_or("HEAD");
    let copy_objects = has_flag(args, "--copy");
    let skip_admission = has_flag(args, "--skip-admission");
    let pos = positional(args, &["--from-git", "--ref"]);
    let repo_dir = PathBuf::from(pos.first().unwrap_or_else(|| die("init requires <giv-repo>")));

    let base_git_dir = if !copy_objects {
        from_git
            .as_ref()
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()).to_string_lossy().into_owned())
    } else {
        None
    };

    if let Some(ref git_repo) = from_git {
        if !skip_admission {
            let (_, violations, _) =
                git_bridge::check_git_admission_detailed(git_repo, src_ref).unwrap_or_else(|e| die(e));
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
    }

    let git_remote = from_git
        .as_ref()
        .and_then(|g| git_bridge::read_origin_remote_url(g));

    let cfg = RepoConfig {
        base_git_dir,
        git_remote,
        ..Default::default()
    };
    let (store, meta) = MetaStore::init_writer(&repo_dir, cfg).unwrap_or_else(|e| die(e));

    if let Some(git_repo) = from_git {
        let rep = git_bridge::import_from_git(
            &store,
            &meta,
            &git_repo,
            src_ref,
            "refs/heads/main",
            copy_objects,
            true,
        )
        .unwrap_or_else(|e| die(e));
        let _ = git_bridge::import_tags_from_git(&meta, &git_repo);
        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
    } else {
        let empty_tree = store.empty_tree_oid().unwrap_or_else(|e| die(e));
        let ts = meta::now_unix();
        let c = store::CommitObj {
            tree: empty_tree,
            parents: vec![],
            author: format!("giv <giv@local> {ts} +0000"),
            committer: format!("giv <giv@local> {ts} +0000"),
            message: "initial empty commit\n".into(),
            extra_headers: vec![],
        };
        let cid = store.write_commit(&c).unwrap_or_else(|e| die(e));
        store.sync_slab().unwrap_or_else(|e| die(e));
        meta.set_ref_cas("refs/heads/main", None, cid, "init", "init", json!({}))
            .unwrap_or_else(|e| die(e));
        println!("{}", json!({ "repo": repo_dir, "main": cid, "tree": empty_tree }));
    }
}

pub(crate) fn cmd_check_git(args: &[String]) {
    let ref_spec = get_opt(args, "--ref").unwrap_or("HEAD");
    let pos = positional(args, &["--ref"]);
    let git_repo = PathBuf::from(pos.first().unwrap_or_else(|| die("check-git requires <git-repo>")));
    let (commit, violations, features) =
        git_bridge::check_git_admission_detailed(&git_repo, ref_spec).unwrap_or_else(|e| die(e));
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "repo": git_repo,
            "ref": ref_spec,
            "commit": commit,
            "compliant": violations.is_empty(),
            "features": features,
            "violations": violations,
        }))
        .unwrap()
    );
    if !violations.is_empty() {
        exit(1);
    }
}

pub(crate) fn cmd_import_git(args: &[String]) {
    let repo_dir = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let from_git = PathBuf::from(get_opt(args, "--from-git").unwrap_or_else(|| die("--from-git required")));
    let src_ref = get_opt(args, "--ref").unwrap_or("HEAD");
    let dst_ref = get_opt(args, "--as").unwrap_or("refs/heads/main");
    let copy = has_flag(args, "--copy");
    let skip_adm = has_flag(args, "--skip-admission");
    let (store, meta) = MetaStore::open_writer(&repo_dir).unwrap_or_else(|e| die(e));
    let rep = git_bridge::import_from_git(&store, &meta, &from_git, src_ref, dst_ref, copy, skip_adm)
        .unwrap_or_else(|e| die(e));
    if has_flag(args, "--tags") {
        git_bridge::import_requested_tags(&store, &meta, &from_git, copy, dst_ref).unwrap_or_else(|e| die(e));
    }
    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
}

pub(crate) fn cmd_export_git(args: &[String]) {
    let to_git = PathBuf::from(get_opt(args, "--to-git").unwrap_or_else(|| die("--to-git required")));
    let src_ref = get_opt(args, "--ref").unwrap_or("refs/heads/main");
    let dst_ref = get_opt(args, "--as").unwrap_or("refs/heads/main");
    // When `--control` is provided (or `--repo` is omitted), dispatch over the running daemon's
    // control socket instead of contending on the writable objects lock.
    if get_opt(args, "--control").is_some() || get_opt(args, "--repo").is_none() {
        let ctx = discover_ctx(args);
        let resp = rpc_call_ctx(
            &ctx,
            json!({
                "op": "export_git",
                "git_path": to_git,
                "src_ref": src_ref,
                "dst_ref": dst_ref,
            }),
        )
        .unwrap_or_else(|e| die(e));
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }
    let repo_dir = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let (store, meta) = MetaStore::open_writer(&repo_dir).unwrap_or_else(|e| die(e));
    let real_git = git_shim::find_real_git();
    let lfs = LfsStore::open(Some(&repo_dir), meta.config().base_git_dir.as_deref().map(Path::new));
    let rep =
        git_bridge::export_to_git(&store, &meta, &lfs, &to_git, src_ref, dst_ref, &real_git).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
}

pub(crate) fn cmd_sync_remote(args: &[String]) {
    let repo_dir = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let remote_url = get_opt(args, "--remote").unwrap_or_else(|| die("--remote required"));
    let src_ref = get_opt(args, "--ref").unwrap_or("refs/heads/main");
    let remote_ref = get_opt(args, "--remote-ref").unwrap_or("refs/heads/main");
    let (store, meta) = MetaStore::open_writer(&repo_dir).unwrap_or_else(|e| die(e));
    let real_git = git_shim::find_real_git();
    let rep = git_bridge::sync_remote(&store, &meta, &repo_dir, remote_url, src_ref, remote_ref, &real_git)
        .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
}

pub(crate) fn cmd_materialize(args: &[String]) {
    let repo_dir = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let snapshot_id = get_opt(args, "--snapshot");
    let rev = get_opt(args, "--rev");
    let threads: usize = parse_opt(args, "--threads", 16);
    let pos = positional(args, &["--repo", "--snapshot", "--rev", "--threads"]);
    let dest = PathBuf::from(pos.first().unwrap_or_else(|| die("materialize requires <dest>")));
    let meta = MetaStore::open_readonly(&repo_dir).unwrap_or_else(|e| die(e));
    let base_git = meta.config().base_git_dir;
    let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref().map(Path::new))
        .unwrap_or_else(|e| die(e));
    let submodules = SubmoduleRegistry::open(Some(&repo_dir), base_git.as_deref().map(Path::new));
    let lfs = LfsStore::open(Some(&repo_dir), base_git.as_deref().map(Path::new));
    let tree_oid = if let Some(sid) = snapshot_id {
        let snap = meta
            .get_snapshot(sid)
            .unwrap_or_else(|| die(format!("snapshot `{sid}` not found")));
        snap.tree_oid
            .unwrap_or_else(|| die(format!("snapshot `{sid}` has no materialized tree_oid")))
    } else if let Some(r) = rev {
        let oid = meta
            .resolve_named_or_oid(&store, r)
            .unwrap_or_else(|e| die(e))
            .unwrap_or_else(|| die(format!("unknown revision `{r}`")));
        store.commit_tree(&oid).unwrap_or_else(|e| die(e))
    } else {
        die("materialize requires --snapshot <sid> or --rev <rev>")
    };
    let ctx = ReadCtx {
        store: &store,
        submodules: &submodules,
        lfs: &lfs,
    };
    let count = workspace::materialize_tree_with_ctx(&ctx, &tree_oid, &dest, threads).unwrap_or_else(|e| die(e));
    println!("{}", json!({ "dest": dest, "tree_oid": tree_oid, "files": count }));
}

pub(crate) fn cmd_compact(args: &[String]) {
    let gc = has_flag(args, "--gc");
    let grace_secs: u64 = parse_opt(args, "--grace-secs", 0);
    let prune_age: Option<u64> = parse_opt_some(args, "--prune-snapshots-older-than");
    let keep_snaps: Option<usize> = parse_opt_some(args, "--keep-snapshots");
    let do_meta = has_flag(args, "--compact-meta") || prune_age.is_some() || keep_snaps.is_some();
    if get_opt(args, "--control").is_none() {
        if let Some(repo) = get_opt(args, "--repo") {
            let repo_dir = PathBuf::from(repo);
            let state = get_opt(args, "--state");
            let bare = has_flag(args, "--no-workspaces");
            if state.is_some() && bare {
                die("--state and --no-workspaces are mutually exclusive");
            }
            let destructive = gc || prune_age.is_some() || keep_snaps.is_some();
            let (_state_lock, roots) = match state {
                Some(dir) => {
                    let (lock, roots) = crate::gc::Roots::offline(Path::new(dir)).unwrap_or_else(|e| die(e));
                    (Some(lock), roots)
                }
                None if destructive && !bare => die(
                    "offline GC and pruning require --state <givd-state-dir>; use --control for a running daemon or --no-workspaces for a repository without workspaces",
                ),
                None => (None, Default::default()),
            };
            let (store, meta) = MetaStore::open_writer(&repo_dir).unwrap_or_else(|e| die(e));
            let meta_rep = if do_meta {
                Some(
                    meta.compact_meta(prune_age, keep_snaps, &roots.snapshots)
                        .unwrap_or_else(|e| die(e)),
                )
            } else {
                None
            };
            let rep = if gc {
                let keep = meta
                    .gc_roots(roots)
                    .and_then(|roots| roots.reachable(&store))
                    .unwrap_or_else(|e| die(e));
                store.compact(Some(&keep), grace_secs).unwrap_or_else(|e| die(e))
            } else {
                store.compact(None, grace_secs).unwrap_or_else(|e| die(e))
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({ "compact": rep, "meta_compact": meta_rep })).unwrap()
            );
            return;
        }
    }
    let ctx = discover_ctx(args);
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "compact",
            "gc": gc,
            "grace_secs": grace_secs,
            "compact_meta": do_meta,
            "prune_snapshots_older_than": prune_age,
            "keep_snapshots": keep_snaps,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_daemon_serve(args: &[String]) {
    let _ = log::set_logger(&Logger);
    log::set_max_level(log::LevelFilter::Info);
    let repo = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let state = PathBuf::from(get_opt(args, "--state").unwrap_or_else(|| die("--state required")));
    let control = PathBuf::from(get_opt(args, "--control").unwrap_or_else(|| die("--control required")));
    let worker_control = get_opt(args, "--worker-control").map(PathBuf::from);
    let threads: usize = parse_opt(args, "--threads", 64);
    let readonly = has_flag(args, "--readonly");
    let mut maintenance = daemon::MaintenanceConfig::default();
    if let Some(v) = parse_opt_some(args, "--gc-interval-secs") {
        maintenance.gc_interval_secs = v;
    }
    if let Some(v) = parse_opt_some(args, "--snapshot-ttl-secs") {
        maintenance.snapshot_ttl_secs = v;
    }
    if let Some(v) = parse_opt_some(args, "--keep-snapshots") {
        maintenance.keep_snapshots = v;
    }
    if let Some(v) = parse_opt_some(args, "--compact-grace-secs") {
        maintenance.compact_grace_secs = v;
    }
    if let Some(v) = parse_opt_some(args, "--auto-compact-segments") {
        maintenance.auto_compact_segments = v;
    }
    if let Some(v) = parse_opt_some::<u64>(args, "--auto-compact-events-mb") {
        maintenance.auto_compact_events_bytes = v.saturating_mul(1 << 20);
    }
    if let Some(v) = parse_opt_some(args, "--max-rss-mb") {
        maintenance.max_rss_mb = v;
    }
    let pos = positional(
        args,
        &[
            "--repo",
            "--state",
            "--control",
            "--worker-control",
            "--threads",
            "--gc-interval-secs",
            "--snapshot-ttl-secs",
            "--keep-snapshots",
            "--compact-grace-secs",
            "--auto-compact-segments",
            "--auto-compact-events-mb",
            "--max-rss-mb",
        ],
    );
    let mount = PathBuf::from(pos.first().unwrap_or_else(|| die("daemon requires <mountpoint>")));
    if let Err(e) = daemon::run_daemon(repo, state, control, worker_control, mount, threads, readonly, maintenance) {
        die(e);
    }
}

pub(crate) fn cmd_ctl(args: &[String]) {
    let control = PathBuf::from(get_opt(args, "--control").unwrap_or_else(|| die("--control required")));
    let pos = positional(args, &["--control"]);
    let op = pos.first().unwrap_or_else(|| die("ctl requires <op>"));
    let mut map = serde_json::Map::new();
    map.insert("op".into(), Value::String(op.clone()));
    let string_keys = [
        "name", "workspace", "src", "from", "dst", "rev", "rev_a", "rev_b", "a", "b", "oid", "expected", "base",
        "onto", "head", "target", "target_ref", "branch", "commit", "message", "author", "label", "token",
        "snapshot", "change", "status", "mode", "src_ref", "dst_ref", "remote_ref", "git_path", "remote_url",
        "dest", "spec", "path", "tree", "actor", "diff_filter", "landed_oid", "stash", "side", "source",
    ];
    for kv in &pos[1..] {
        let Some((k, v)) = kv.split_once('=') else {
            die(format!("expected key=value, got `{kv}`"));
        };
        let parsed = if string_keys.contains(&k) {
            Value::String(v.to_string())
        } else if v == "true" {
            Value::Bool(true)
        } else if v == "false" {
            Value::Bool(false)
        } else if v.starts_with('[') || v.starts_with('{') {
            serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.to_string()))
        } else if let Ok(n) = v.parse::<u64>() {
            if v.len() <= 16 {
                Value::Number(n.into())
            } else {
                Value::String(v.to_string())
            }
        } else {
            Value::String(v.to_string())
        };
        map.insert(k.to_string(), parsed);
    }
    let resp = rpc_call(&control, &Value::Object(map)).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_status(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "ws_status", "name": ws, "include_ignored": has_flag(args, "--ignored") }),
    )
    .unwrap_or_else(|e| die(e));
    if has_flag(args, "--json") {
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }
    let branch = resp["target_ref"]
        .as_str()
        .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r))
        .unwrap_or("-");
    println!(
        "workspace={} branch={} base={} change={}",
        ws,
        branch,
        resp["base"].as_str().unwrap_or("").get(..12).unwrap_or(""),
        resp["change_id"].as_str().unwrap_or("-")
    );
    if let Some(onto) = resp["rebasing"].as_str() {
        println!(
            "  [REBASING onto {}] run `giv rebase --continue` / `--skip` / `--abort`",
            &onto[..onto.len().min(10)]
        );
    }
    if let Some(arr) = resp["entries"].as_array() {
        if arr.is_empty() {
            println!("clean");
        } else {
            for e in arr {
                let xy = if e["conflicted"].as_bool() == Some(true) {
                    let x = e["index_status"].as_str().unwrap_or("U");
                    let y = e["worktree_status"].as_str().unwrap_or("U");
                    format!("{x}{y}")
                } else if e["ignored"].as_bool() == Some(true) {
                    "!!".to_string()
                } else {
                    let x = e["index_status"].as_str().unwrap_or(" ");
                    let y = e["worktree_status"].as_str().unwrap_or(" ");
                    format!("{x}{y}")
                };
                println!(
                    "  {xy} {:18} {}",
                    e["kind"].as_str().unwrap_or(""),
                    e["path"].as_str().unwrap_or("")
                );
            }
        }
    }
    if let Some(arr) = resp["ignored_build_config"].as_array() {
        if !arr.is_empty() {
            let paths = arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ");
            println!("warning: ignored build configuration is active in this workspace: {paths}");
        }
    }
}

pub(crate) fn cmd_diff(args: &[String]) {
    let ctx = discover_ctx(args);
    let (before_dd, after_dd) = match args.iter().position(|a| a == "--") {
        Some(idx) => (&args[..idx], args[idx + 1..].to_vec()),
        None => (args, Vec::new()),
    };
    let mode = if has_flag(before_dd, "--name-only") {
        "name_only"
    } else if has_flag(before_dd, "--name-status") {
        "name_status"
    } else if has_flag(before_dd, "--shortstat") {
        "shortstat"
    } else if has_flag(before_dd, "--stat") {
        "stat"
    } else if has_flag(before_dd, "--numstat") {
        "numstat"
    } else {
        "patch"
    };
    let staged = has_flag(before_dd, "--staged") || has_flag(before_dd, "--cached");
    let pos = positional(before_dd, &["--control", "--ws", "--token"]);
    let mut req = json!({
        "op": "diff",
        "workspace": ctx.ws,
        "mode": mode,
        "staged": staged,
        "allow_at_snap": true,
        "paths": after_dd,
    });
    if let Some(a) = pos.first() {
        req["rev_a"] = json!(a);
    }
    if let Some(b) = pos.get(1) {
        req["rev_b"] = json!(b);
    }
    let resp = rpc_call_ctx(&ctx, req).unwrap_or_else(|e| die(e));
    print!("{}", resp["text"].as_str().unwrap_or(""));
}

pub(crate) fn cmd_snap(args: &[String]) {
    if let Some(sub) = args.first().map(String::as_str) {
        if sub == "show" {
            let rest = &args[1..];
            let pos = positional(rest, &["--repo", "--control", "--ws", "--token"]);
            let sid = pos.first().unwrap_or_else(|| die("snap show requires <snap_id>"));
            if let Some(repo) = get_opt(rest, "--repo") {
                let meta = MetaStore::open_readonly(Path::new(repo)).unwrap_or_else(|e| die(e));
                let snap = meta
                    .get_snapshot(sid)
                    .unwrap_or_else(|| die(format!("snapshot `{sid}` not found")));
                let obs = snap
                    .tree_oid
                    .map(|t| meta.query_observations(&t, None))
                    .unwrap_or_default();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "snapshot": snap, "observations": obs })).unwrap()
                );
                return;
            }
            let ctx = discover_ctx(rest);
            let resp = rpc_call_ctx(&ctx, json!({ "op": "snap_get", "snapshot": sid }))
                .unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            return;
        }
        if sub == "list" {
            let rest = &args[1..];
            if let Some(repo) = get_opt(rest, "--repo") {
                let meta = MetaStore::open_readonly(Path::new(repo)).unwrap_or_else(|e| die(e));
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "snapshots": meta.list_snapshots() })).unwrap()
                );
                return;
            }
            let ctx = discover_ctx(rest);
            let resp = rpc_call_ctx(&ctx, json!({ "op": "snap_list" })).unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            return;
        }
    }
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_snap",
            "name": ws,
            "label": get_opt(args, "--label"),
            "compute_tree": !has_flag(args, "--no-tree"),
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_exec(args: &[String]) {
    let sep = args.iter().position(|a| a == "--");
    let (opt_args, cmd_args) = match sep {
        Some(idx) => (&args[..idx], args[idx + 1..].to_vec()),
        None => die("exec requires `-- <command> [args...]`"),
    };
    if cmd_args.is_empty() {
        die("exec requires a command after `--`");
    }

    let repo_dir = if let Some(r) = get_opt(opt_args, "--repo") {
        PathBuf::from(r)
    } else if let Some(dsock) = get_opt(opt_args, "--daemon-socket") {
        let st = rpc_call(Path::new(dsock), &json!({ "op": "stat" })).unwrap_or_else(|e| die(e));
        st["repo"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| die("daemon stat did not report repo path"))
    } else {
        let ctx = discover_ctx(opt_args);
        let st = rpc_call_ctx(&ctx, json!({ "op": "stat" })).unwrap_or_else(|e| die(e));
        st["repo"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| die("daemon stat did not report repo path"))
    };

    let mode = exec::ExecMode::parse(get_opt(opt_args, "--mode").unwrap_or("auto")).unwrap_or_else(|e| die(e));
    let threads: usize = parse_opt(opt_args, "--threads", 16);
    let mut input_paths = collect_inputs_arg(opt_args);
    if let Some(ifile) = get_opt(opt_args, "--inputs-file") {
        let text = std::fs::read_to_string(ifile)
            .unwrap_or_else(|e| die(format!("cannot read --inputs-file `{ifile}`: {e}")));
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                input_paths.push(trimmed.to_string());
            }
        }
    }

    let sandbox_mode = SandboxMode::parse(get_opt(opt_args, "--sandbox").unwrap_or("off")).unwrap_or_else(|e| die(e));
    let sandbox_net = SandboxNet::parse(get_opt(opt_args, "--sandbox-net").unwrap_or("deny")).unwrap_or_else(|e| die(e));
    let collect_multi = |flag: &str| -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < opt_args.len() {
            if opt_args[i] == flag {
                if let Some(v) = opt_args.get(i + 1) {
                    for part in v.split(',') {
                        let t = part.trim();
                        if !t.is_empty() {
                            out.push(t.to_string());
                        }
                    }
                    i += 2;
                    continue;
                }
            } else if let Some(v) = opt_args[i].strip_prefix(&format!("{flag}=")) {
                for part in v.split(',') {
                    let t = part.trim();
                    if !t.is_empty() {
                        out.push(t.to_string());
                    }
                }
            }
            i += 1;
        }
        out
    };
    let sandbox = SandboxPolicy {
        mode: sandbox_mode,
        net: sandbox_net,
        pass_env: collect_multi("--sandbox-pass-env"),
        extra_ro: collect_multi("--sandbox-ro").into_iter().map(PathBuf::from).collect(),
        extra_rw: collect_multi("--sandbox-rw").into_iter().map(PathBuf::from).collect(),
    };

    let opts = exec::ExecOptions {
        repo_dir,
        snapshot_id: get_opt(opt_args, "--snapshot").map(str::to_string),
        rev: get_opt(opt_args, "--rev").map(str::to_string),
        mode,
        daemon_socket: get_opt(opt_args, "--daemon-socket").map(PathBuf::from),
        writable: has_flag(opt_args, "--writable"),
        trace_reads: has_flag(opt_args, "--trace-reads"),
        extra_fingerprint: get_opt(opt_args, "--extra-fingerprint").map(str::to_string),
        workdir_rel: get_opt(opt_args, "--cwd").map(str::to_string),
        env_vars: Vec::new(),
        link_deps: Vec::new(),
        timeout_secs: parse_opt_some(opt_args, "--timeout-secs"),
        cache_target: get_opt(opt_args, "--cache-target").map(str::to_string),
        input_paths,
        skip_if_cached: has_flag(opt_args, "--skip-if-cached"),
        record_obs: has_flag(opt_args, "--record-obs"),
        json_output: has_flag(opt_args, "--json"),
        capture_output: false,
        threads,
        sandbox,
        command: cmd_args,
    };

    match exec::run_exec(opts) {
        Ok(code) => exit(code),
        Err(e) => die(e),
    }
}

fn resolve_tap_repo_and_target(
    args: &[String],
    allow_auto_snap: bool,
) -> (PathBuf, Option<PathBuf>, Option<String>, Option<String>) {
    let explicit_snap = get_opt(args, "--snapshot").map(str::to_string);
    let explicit_rev = get_opt(args, "--rev").map(str::to_string);
    let explicit_dsock = get_opt(args, "--daemon-socket").map(PathBuf::from);

    if let Some(r) = get_opt(args, "--repo") {
        return (PathBuf::from(r), explicit_dsock, explicit_snap, explicit_rev);
    }
    if let Some(ref ds) = explicit_dsock {
        let st = rpc_call(ds, &json!({ "op": "stat" })).unwrap_or_else(|e| die(e));
        let repo = st["repo"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| die("daemon stat did not report repo path"));
        return (repo, explicit_dsock, explicit_snap, explicit_rev);
    }

    let ctx = discover_ctx(args);
    let st = rpc_call_ctx(&ctx, json!({ "op": "stat" })).unwrap_or_else(|e| die(e));
    let repo = st["repo"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| die("daemon stat did not report repo path"));
    let admin_sock = st["control"].as_str().map(PathBuf::from);

    if !allow_auto_snap || explicit_snap.is_some() || explicit_rev.is_some() {
        return (repo, admin_sock, explicit_snap, explicit_rev);
    }

    // Inside a live workspace without --rev/--snapshot: auto-snapshot dirty edits so TAP tests exact WIP!
    if let Some(ref ws) = ctx.ws {
        if let Ok(ws_st) = rpc_call_ctx(&ctx, json!({ "op": "ws_status", "name": ws })) {
            let dirty = ws_st["entries"].as_array().is_some_and(|a| !a.is_empty());
            if dirty {
                let snap = rpc_call_ctx(
                    &ctx,
                    json!({ "op": "ws_snap", "name": ws, "label": "tap:run", "compute_tree": true }),
                )
                .unwrap_or_else(|e| die(e));
                let sid = snap["snapshot"]["id"].as_str().map(str::to_string);
                return (repo, admin_sock, sid, None);
            }
            if let Some(base) = ws_st["base"].as_str() {
                return (repo, admin_sock, None, Some(base.to_string()));
            }
        }
    }
    (repo, admin_sock, None, None)
}

fn parse_shard_opt(raw: &str) -> (usize, usize) {
    let Some((a, b)) = raw.split_once('/') else {
        die(format!("invalid --shard `{raw}` (expected i/k, e.g. 1/4)"));
    };
    let idx: usize = a
        .parse()
        .unwrap_or_else(|_| die(format!("invalid shard index `{a}`")));
    let total: usize = b
        .parse()
        .unwrap_or_else(|_| die(format!("invalid shard total `{b}`")));
    if idx == 0 || total == 0 || idx > total {
        die(format!("--shard must satisfy 1 <= i <= k, got {idx}/{total}"));
    }
    (idx, total)
}

pub(crate) fn cmd_tap(args: &[String]) {
    let sub = args.first().map(String::as_str).unwrap_or("run");
    let (action, rest) = match sub {
        "run" | "list" | "bisect" | "watch" | "suspects" | "affected" => (sub, &args[1..]),
        _ => ("run", args),
    };

    match action {
        "run" | "list" => {
            let (repo_dir, daemon_socket, snapshot_id, rev) = resolve_tap_repo_and_target(rest, true);
            let mode = exec::ExecMode::parse(get_opt(rest, "--mode").unwrap_or("auto"))
                .unwrap_or_else(|e| die(e));
            let jobs: Option<usize> = parse_opt_some(rest, "--jobs").or_else(|| parse_opt_some(rest, "-j"));
            let shard = get_opt(rest, "--shard").map(parse_shard_opt);
            let threads: usize = parse_opt(rest, "--threads", 16);
            let sandbox = get_opt(rest, "--sandbox").map(|s| SandboxMode::parse(s).unwrap_or_else(|e| die(e)));
            let sandbox_net = get_opt(rest, "--sandbox-net").map(|s| SandboxNet::parse(s).unwrap_or_else(|e| die(e)));
            let opts = tap::TapRunOptions {
                repo_dir,
                snapshot_id,
                rev,
                config_path: get_opt(rest, "--config").map(PathBuf::from),
                daemon_socket,
                build_dir: get_opt(rest, "--build-dir").map(PathBuf::from),
                mode,
                stage: get_opt(rest, "--stage").map(str::to_string),
                filter: get_opt(rest, "--filter").map(str::to_string),
                shard,
                jobs,
                no_cache: has_flag(rest, "--no-cache"),
                no_trace: has_flag(rest, "--no-trace"),
                list_only: action == "list",
                threads,
                sandbox,
                sandbox_net,
                verify_determinism: has_flag(rest, "--verify-determinism"),
            };
            let report = tap::run_tap(opts).unwrap_or_else(|e| die(e));
            if has_flag(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                tap::print_human_report(&report);
            }
            if !report.ok {
                exit(1);
            }
        }
        "bisect" => {
            let (repo_dir, daemon_socket, _, _) = resolve_tap_repo_and_target(rest, false);
            let good_rev = get_opt(rest, "--good")
                .unwrap_or_else(|| die("tap bisect requires --good <rev>"))
                .to_string();
            let bad_rev = get_opt(rest, "--bad")
                .unwrap_or_else(|| die("tap bisect requires --bad <rev>"))
                .to_string();
            let target_name = get_opt(rest, "--target")
                .unwrap_or_else(|| die("tap bisect requires --target <name>"))
                .to_string();
            let mode = exec::ExecMode::parse(get_opt(rest, "--mode").unwrap_or("auto"))
                .unwrap_or_else(|e| die(e));
            let threads: usize = parse_opt(rest, "--threads", 16);
            let opts = tap::TapBisectOptions {
                repo_dir,
                good_rev,
                bad_rev,
                target_name,
                config_path: get_opt(rest, "--config").map(PathBuf::from),
                daemon_socket,
                build_dir: get_opt(rest, "--build-dir").map(PathBuf::from),
                mode,
                no_cache: has_flag(rest, "--no-cache"),
                no_prune: has_flag(rest, "--no-prune"),
                threads,
            };
            let rep = tap::run_tap_bisect(opts).unwrap_or_else(|e| die(e));
            if has_flag(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            } else {
                let prune_note = if rep.pruned {
                    format!(", pruned {}/{} commits", rep.pruned_commits, rep.chain_len.saturating_sub(1))
                } else {
                    String::new()
                };
                println!(
                    "giv tap bisect: target={} culprit={} change={} ({} steps{}, {} ms)",
                    rep.target,
                    rep.culprit_commit.short(12),
                    rep.culprit_change_id.as_deref().unwrap_or("-"),
                    rep.steps.len(),
                    prune_note,
                    rep.duration_ms
                );
                println!("  author : {}", rep.culprit_author);
                println!("  subject: {}", rep.culprit_subject);
                println!("  last_ok: {}", rep.last_good_commit.short(12));
            }
        }
        "suspects" => {
            let (repo_dir, _, _, _) = resolve_tap_repo_and_target(rest, false);
            let targets_raw = get_opt(rest, "--targets")
                .or_else(|| get_opt(rest, "--target"))
                .unwrap_or_else(|| die("tap suspects requires --targets <t1,t2,...>"));
            let target_names: Vec<String> = targets_raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let heads: Vec<String> = get_opt(rest, "--heads")
                .map(|raw| {
                    raw.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let opts = tap::TapSuspectsOptions {
                repo_dir,
                target_names,
                heads,
                good_rev: get_opt(rest, "--good").map(str::to_string),
                bad_rev: get_opt(rest, "--bad").map(str::to_string),
                config_path: get_opt(rest, "--config").map(PathBuf::from),
            };
            let analysis = tap::run_tap_suspects(opts).unwrap_or_else(|e| die(e));
            if has_flag(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&analysis).unwrap());
            } else {
                println!(
                    "giv tap suspects: pruned={} reason={} suspects={:?} ({}/{} steps skipped)",
                    analysis.pruned,
                    analysis.reason,
                    analysis.suspects,
                    analysis.skipped_steps,
                    analysis.total_steps
                );
            }
        }
        "affected" => {
            let (repo_dir, _, _, _) = resolve_tap_repo_and_target(rest, false);
            let from_rev = get_opt(rest, "--from")
                .or_else(|| get_opt(rest, "--base"))
                .unwrap_or_else(|| die("tap affected requires --from <rev>"))
                .to_string();
            let opts = tap::TapAffectedOptions {
                repo_dir,
                from_rev,
                to_rev: get_opt(rest, "--to").or_else(|| get_opt(rest, "--rev")).map(str::to_string),
                config_path: get_opt(rest, "--config").map(PathBuf::from),
            };
            let rep = tap::run_tap_affected(opts).unwrap_or_else(|e| die(e));
            if has_flag(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            } else {
                println!(
                    "giv tap affected: {}..{} ({} changed files, config_changed={}) -> {}/{} targets, {}/{} builds ({} ms)",
                    rep.from_commit.short(12),
                    rep.to_commit.short(12),
                    rep.changed_files,
                    rep.config_changed,
                    rep.affected_targets.len(),
                    rep.indexed_targets,
                    rep.affected_builds.len(),
                    rep.indexed_builds,
                    rep.duration_ms
                );
                for b in &rep.affected_builds {
                    println!("  [BUILD ] {b}");
                }
                for t in &rep.affected_targets {
                    println!("  [TARGET] {t}");
                }
            }
        }
        "watch" => {
            let (repo_dir, daemon_socket, _, _) = resolve_tap_repo_and_target(rest, false);
            let admin_control = get_opt(rest, "--control")
                .map(PathBuf::from)
                .or_else(|| daemon_socket.clone());
            let mode = exec::ExecMode::parse(get_opt(rest, "--mode").unwrap_or("auto"))
                .unwrap_or_else(|e| die(e));
            let jobs: Option<usize> = parse_opt_some(rest, "--jobs").or_else(|| parse_opt_some(rest, "-j"));
            let threads: usize = parse_opt(rest, "--threads", 16);
            let interval_secs: u64 = parse_opt(rest, "--interval-secs", 15);
            let auto_bisect = !has_flag(rest, "--no-auto-bisect");
            let json_output = has_flag(rest, "--json");
            let opts = tap::TapWatchOptions {
                repo_dir,
                ref_name: get_opt(rest, "--ref").unwrap_or("refs/heads/main").to_string(),
                config_path: get_opt(rest, "--config").map(PathBuf::from),
                daemon_socket,
                admin_control,
                build_dir: get_opt(rest, "--build-dir").map(PathBuf::from),
                state_file: get_opt(rest, "--state-file").map(PathBuf::from),
                mode,
                stage: get_opt(rest, "--stage").map(str::to_string),
                filter: get_opt(rest, "--filter").map(str::to_string),
                jobs,
                interval_secs,
                once: has_flag(rest, "--once"),
                force: has_flag(rest, "--force"),
                auto_bisect,
                auto_revert: has_flag(rest, "--auto-revert"),
                json_output,
                threads,
            };
            match tap::run_tap_watch(opts) {
                Ok(Some(tick)) => {
                    if json_output {
                        println!("{}", serde_json::to_string_pretty(&tick).unwrap());
                    } else {
                        tap::print_human_report(&tick.run);
                        for c in &tick.culprits {
                            println!(
                                "  CULPRIT target={} commit={} change={} subject={}",
                                c.target,
                                c.culprit_commit.short(12),
                                c.culprit_change_id.as_deref().unwrap_or("-"),
                                c.culprit_subject
                            );
                        }
                    }
                    if !tick.run.ok {
                        exit(1);
                    }
                }
                Ok(None) => {
                    if json_output {
                        println!("{}", json!({ "idle": true }));
                    } else {
                        println!("giv tap watch: ref unchanged (idle)");
                    }
                }
                Err(e) => die(e),
            }
        }
        _ => unreachable!(),
    }
}

pub(crate) fn cmd_share(args: &[String]) {
    let mut args_iter = args.iter();
    let mut op = None;
    let mut merge = false;
    while let Some(arg) = args_iter.next() {
        let (key, inline) = arg.split_once('=').map_or((arg.as_str(), false), |(k, _)| (k, true));
        if matches!(key, "--store" | "--branch") || super::GLOBAL_VALUE_FLAGS.contains(&key) {
            if !inline && args_iter.next().is_none() {
                die(format!("missing value for {key}"));
            }
        } else {
            match arg.as_str() {
                "push" if op.is_none() => op = Some("share_push"),
                "pull" if op.is_none() => op = Some("share_pull"),
                "--auto-merge" => merge = true,
                _ => die(format!("invalid share argument: {arg}")),
            }
        }
    }
    let op = op.unwrap_or_else(|| die("share requires push or pull"));
    let path = get_opt(args, "--store").unwrap_or_else(|| die("share requires --store"));
    let path = std::fs::canonicalize(path).unwrap_or_else(|e| die(e));
    let branch = get_opt(args, "--branch").unwrap_or_else(|| die("share requires --branch"));
    let ctx = discover_ctx(args);
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": op, "name": ctx.ws, "store": path, "branch": branch, "auto_merge": merge,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_commit(args: &[String]) {
    use super::COMMIT_VALUE_FLAGS as VALUE_FLAGS;
    let mut auto_merge = false;
    let mut snapshot = None;
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == "--" {
            break;
        }
        let (key, inline) = a.split_once('=').map_or((a.as_str(), false), |(k, _)| (k, true));
        if a == "--auto-merge" {
            auto_merge = true;
        } else if VALUE_FLAGS.contains(&key) || super::GLOBAL_VALUE_FLAGS.contains(&key) {
            let value = if inline {
                &a[key.len() + 1..]
            } else {
                iter.next()
                    .unwrap_or_else(|| die(format!("missing value for {key}")))
                    .as_str()
            };
            if key == "--snapshot" && (value.is_empty() || snapshot.replace(value).is_some()) {
                die("expected one nonempty --snapshot value");
            }
        } else if a.starts_with('-')
            && !matches!(
                a.as_str(),
                "--amend" | "--no-edit" | "-a" | "--all" | "--new" | "--allow-empty" | "--ignore-submodules"
            )
        {
            die(format!("unsupported commit option: {a}"));
        }
    }
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let amend = has_flag(args, "--amend");
    let no_edit = has_flag(args, "--no-edit");
    let mut msg = get_opt(args, "-m")
        .or_else(|| get_opt(args, "--message"))
        .map(str::to_string);
    if msg.is_none() && !(amend && no_edit) {
        if ctx.human {
            let st = rpc_call_ctx(&ctx, json!({ "op": "ws_status", "name": ws })).ok();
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
                rpc_call_ctx(&ctx, json!({ "op": "log", "workspace": ws, "rev": "HEAD", "limit": 1 }))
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
            msg = Some(
                git_shim::edit_commit_message(&initial, branch, &status_lines)
                    .unwrap_or_else(|e| die(e)),
            );
        } else if !amend {
            die("commit requires -m <message> (or --amend)");
        }
    }
    let author = get_opt(args, "--author").map(str::to_string).or_else(|| {
        if ctx.human {
            Some(git_shim::detect_git_author())
        } else {
            None
        }
    });
    let paths = positional(args, VALUE_FLAGS);
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": if auto_merge || snapshot.is_some() { "ws_commit_captured" } else { "ws_commit" },
            "auto_merge": auto_merge,
            "snapshot": snapshot,
            "name": ws,
            "message": msg,
            "author": author,
            "new_change": has_flag(args, "--new"),
            "parent_change": get_opt(args, "--parent"),
            "amend": amend,
            "all": has_flag(args, "--all") || has_flag(args, "-a"),
            "allow_empty": has_flag(args, "--allow-empty"),
            "ignore_submodules": has_flag(args, "--ignore-submodules"),
            "paths": paths,
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_sync(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let pos = positional(args, &["--control", "--ws", "--token", "--mode"]);
    let target = pos.first().map(String::as_str);
    let mode = get_opt(args, "--mode").unwrap_or("keep");
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "ws_sync", "name": ws, "target": target, "mode": mode }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    if resp["synced"].as_bool() != Some(true) {
        std::process::exit(1);
    }
}

pub(crate) fn cmd_land(args: &[String]) {
    let ctx = discover_ctx(args);
    let pos = positional(args, &["--control", "--ws", "--token", "--target"]);
    if pos.is_empty() {
        die("land requires one or more change IDs or commit OIDs");
    }
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "land",
            "changes": pos,
            "target": get_opt(args, "--target"),
            "dry_run": has_flag(args, "--dry-run"),
            "stack": has_flag(args, "--stack"),
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_stack(args: &[String]) {
    let ctx = discover_ctx(args);
    let sub = args.first().map(String::as_str).unwrap_or("show");
    let (action, rest) = match sub {
        "show" | "sync" | "reparent" => (sub, &args[1..]),
        _ => ("show", args),
    };
    let resp = match action {
        "show" => {
            let pos = positional(rest, &["--control", "--ws", "--token"]);
            rpc_call_ctx(&ctx, json!({ "op": "stack_show", "change": pos.first() }))
        }
        "sync" => {
            let pos = positional(rest, &["--control", "--ws", "--token", "--onto"]);
            let chg = pos.first().unwrap_or_else(|| die("stack sync requires <change_id>"));
            rpc_call_ctx(
                &ctx,
                json!({
                    "op": "stack_sync",
                    "change": chg,
                    "onto": get_opt(rest, "--onto"),
                    "sync_workspaces": !has_flag(rest, "--no-sync-workspaces"),
                }),
            )
        }
        "reparent" => {
            let pos = positional(rest, &["--control", "--ws", "--token"]);
            let chg = pos.first().unwrap_or_else(|| die("stack reparent requires <change_id> <parent_id|none>"));
            let parent = pos.get(1).map(String::as_str);
            rpc_call_ctx(&ctx, json!({ "op": "change_reparent", "change": chg, "parent": parent }))
        }
        _ => die("usage: giv stack [show [<chg>] | sync <chg> [--onto <rev>] | reparent <chg> <parent|none>]"),
    }
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_index_history(args: &[String]) {
    let ctx = discover_ctx(args);
    let limit: u64 = parse_opt(args, "-n", 5000);
    let pos = positional(args, &["--control", "--ws", "--token", "-n"]);
    let rev = pos.first().map(String::as_str).unwrap_or("HEAD");
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "index_history", "workspace": ctx.ws, "rev": rev, "limit": limit }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn collect_inputs_arg(args: &[String]) -> Vec<String> {
    let args = super::before_paths(args);
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let val = if args[i] == "--inputs" {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            args[i].strip_prefix("--inputs=")
        };
        if let Some(v) = val {
            for part in v.split(',') {
                let t = part.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
        }
        i += 1;
    }
    out
}

pub(crate) fn cmd_revert(args: &[String]) {
    let ctx = discover_ctx(args);
    let pos = positional(
        args,
        &["--control", "--ws", "--token", "--target", "-m", "--message", "--author"],
    );
    let rev = pos.first().unwrap_or_else(|| die("revert requires <rev>"));
    if ctx.human && get_opt(args, "--target").is_none() {
        if let Some(ref ws) = ctx.ws {
            let author = get_opt(args, "--author")
                .map(str::to_string)
                .unwrap_or_else(git_shim::detect_git_author);
            let resp = rpc_call_ctx(
                &ctx,
                json!({
                    "op": "ws_revert",
                    "name": ws,
                    "rev": rev,
                    "no_commit": has_flag(args, "-n") || has_flag(args, "--no-commit"),
                    "message": get_opt(args, "-m").or_else(|| get_opt(args, "--message")),
                    "author": author,
                }),
            )
            .unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            if resp["reverted"].as_bool() != Some(true) {
                exit(1);
            }
            return;
        }
    }
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "revert", "rev": rev, "target": get_opt(args, "--target") }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_changes(args: &[String]) {
    let ctx = discover_ctx(args);
    let resp = rpc_call_ctx(&ctx, json!({ "op": "change_list", "status": get_opt(args, "--status") }))
        .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn parse_rev_num(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('r')
        .or_else(|| trimmed.strip_prefix('R'))
        .or_else(|| trimmed.strip_prefix('v'))
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    stripped.parse::<u32>().ok()
}

pub(crate) fn cmd_change(args: &[String]) {
    let ctx = discover_ctx(args);
    let sub = args.first().map(String::as_str).unwrap_or("");
    let (action, rest) = match sub {
        "show" | "diff" => (sub, &args[1..]),
        "" => die("usage: giv change show <chg_id> | giv change diff <chg_id> [r1..r2 | r2] [--full|--stat|--shortstat|--name-only|--name-status|--numstat|--json] [-- <path...>]"),
        _ => ("show", args),
    };
    match action {
        "show" => {
            let pos = positional(rest, &["--control", "--ws", "--token"]);
            let cid = pos.first().unwrap_or_else(|| die("change show requires <chg_id>"));
            let resp = rpc_call_ctx(&ctx, json!({ "op": "change_show", "change": cid }))
                .unwrap_or_else(|e| die(e));
            if has_flag(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                return;
            }
            let ch = &resp["change"];
            println!(
                "change {}  status={}  ws={}  parent={}",
                ch["id"].as_str().unwrap_or(cid),
                ch["status"].as_str().unwrap_or("-"),
                ch["workspace"].as_str().unwrap_or("-"),
                ch["parent_change_id"].as_str().unwrap_or("-"),
            );
            if let Some(revs) = ch["revisions"].as_array() {
                for r in revs {
                    let rev_n = r["rev"].as_u64().unwrap_or(0);
                    let base = r["base_commit"].as_str().unwrap_or("");
                    let commit = r["commit_oid"].as_str().unwrap_or("");
                    let msg = r["message"].as_str().unwrap_or("").lines().next().unwrap_or("");
                    println!(
                        "  r{:<3} commit={} base={}  {}",
                        rev_n,
                        &commit[..commit.len().min(10)],
                        &base[..base.len().min(10)],
                        msg
                    );
                }
            }
        }
        "diff" => {
            let (before_dd, after_dd) = match rest.iter().position(|a| a == "--") {
                Some(idx) => (&rest[..idx], rest[idx + 1..].to_vec()),
                None => (rest, Vec::new()),
            };
            let mode = if has_flag(before_dd, "--name-only") {
                "name_only"
            } else if has_flag(before_dd, "--name-status") {
                "name_status"
            } else if has_flag(before_dd, "--shortstat") {
                "shortstat"
            } else if has_flag(before_dd, "--stat") {
                "stat"
            } else if has_flag(before_dd, "--numstat") {
                "numstat"
            } else {
                "patch"
            };
            let full = has_flag(before_dd, "--full");
            let as_json = has_flag(before_dd, "--json");
            let pos = positional(before_dd, &["--control", "--ws", "--token"]);
            let cid = pos
                .first()
                .unwrap_or_else(|| die("change diff requires <chg_id> [r1..r2 | r2]"));

            let mut from_rev: Option<u32> = None;
            let mut to_rev: Option<u32> = None;
            if let Some(spec) = pos.get(1) {
                if let Some((a, b)) = spec.split_once("..") {
                    if !a.is_empty() {
                        from_rev = Some(
                            parse_rev_num(a)
                                .unwrap_or_else(|| die(format!("invalid revision number `{a}` in `{spec}`"))),
                        );
                    }
                    if !b.is_empty() {
                        to_rev = Some(
                            parse_rev_num(b)
                                .unwrap_or_else(|| die(format!("invalid revision number `{b}` in `{spec}`"))),
                        );
                    }
                } else if let Some(r1) = parse_rev_num(spec) {
                    if let Some(spec2) = pos.get(2) {
                        from_rev = Some(r1);
                        to_rev = Some(
                            parse_rev_num(spec2)
                                .unwrap_or_else(|| die(format!("invalid revision number `{spec2}`"))),
                        );
                    } else {
                        to_rev = Some(r1);
                    }
                } else {
                    die(format!("invalid revision range `{spec}` (expected r1..r2 or r2)"));
                }
            }

            let mut req = json!({
                "op": "change_diff",
                "change": cid,
                "mode": mode,
                "full": full,
                "paths": after_dd,
            });
            if let Some(f) = from_rev {
                req["from_rev"] = json!(f);
            }
            if let Some(t) = to_rev {
                req["to_rev"] = json!(t);
            }
            let resp = rpc_call_ctx(&ctx, req).unwrap_or_else(|e| die(e));
            if as_json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                print!("{}", resp["text"].as_str().unwrap_or(""));
            }
        }
        _ => unreachable!(),
    }
}

pub(crate) fn cmd_log(args: &[String]) {
    let ctx = discover_ctx(args);
    let limit: u64 = parse_opt(args, "-n", 20);
    let pos = positional(args, &["--control", "--ws", "--token", "-n"]);
    let rev = pos.first().map(String::as_str).unwrap_or("HEAD");
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "log", "workspace": ctx.ws, "rev": rev, "limit": limit }),
    )
    .unwrap_or_else(|e| die(e));
    if has_flag(args, "--json") {
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }
    if let Some(arr) = resp["commits"].as_array() {
        for c in arr {
            let oid = c["oid"].as_str().unwrap_or("");
            println!("{} {}", &oid[..oid.len().min(12)], c["subject"].as_str().unwrap_or(""));
        }
    }
}

pub(crate) fn cmd_obs(args: &[String]) {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };

    if let Some(repo) = get_opt(rest, "--repo") {
        let repo_dir = PathBuf::from(repo);
        let meta = MetaStore::open_readonly(&repo_dir).unwrap_or_else(|e| die(e));
        let base_git = meta.config().base_git_dir.map(PathBuf::from);
        let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref())
            .unwrap_or_else(|e| die(e));
        let resolve_tree = || -> crate::oid::Oid {
            if let Some(t) = get_opt(rest, "--tree") {
                crate::oid::Oid::from_hex(t).unwrap_or_else(|e| die(e))
            } else if let Some(sid) = get_opt(rest, "--snapshot") {
                let snap = meta
                    .get_snapshot(sid)
                    .unwrap_or_else(|| die(format!("snapshot `{sid}` not found")));
                snap.tree_oid
                    .unwrap_or_else(|| die(format!("snapshot `{sid}` has no tree_oid")))
            } else {
                let rev = get_opt(rest, "--rev").unwrap_or("main");
                let cid = meta
                    .resolve_named_or_oid(&store, rev)
                    .unwrap_or_else(|e| die(e))
                    .unwrap_or_else(|| die(format!("revision `{rev}` not found")));
                store.commit_tree(&cid).unwrap_or_else(|e| die(e))
            }
        };
        match sub {
            "record" => {
                let target = get_opt(rest, "--target").unwrap_or_else(|| die("--target required"));
                let status = get_opt(rest, "--status").unwrap_or_else(|| die("--status required"));
                let duration_ms: u64 = parse_opt(rest, "--duration-ms", 0);
                let tree_oid = resolve_tree();
                let raw_inputs = collect_inputs_arg(rest);
                let (input_digest, input_paths) = if !raw_inputs.is_empty() {
                    let (d, norm) = meta::compute_inputs_digest(&store, &tree_oid, &raw_inputs)
                        .unwrap_or_else(|e| die(e));
                    (Some(d), norm)
                } else {
                    (None, Vec::new())
                };
                let ts = meta::now_unix();
                let ts_ms = meta::now_unix_ms();
                let obs = meta::Observation {
                    id: meta::make_obs_id(&tree_oid, target),
                    tree_oid,
                    input_digest,
                    input_paths,
                    snapshot_id: get_opt(rest, "--snapshot").map(str::to_string),
                    change_id: get_opt(rest, "--change").map(str::to_string),
                    target: target.to_string(),
                    status: status.to_string(),
                    duration_ms,
                    recorded_at: ts,
                    recorded_at_ms: ts_ms,
                    meta: Value::Null,
                };
                let saved = meta.record_observation(obs).unwrap_or_else(|e| die(e));
                println!("{}", serde_json::to_string_pretty(&json!({ "observation": saved })).unwrap());
            }
            "query" => {
                let tree_oid = resolve_tree();
                let raw_inputs = collect_inputs_arg(rest);
                if !raw_inputs.is_empty() {
                    let (d, norm) = meta::compute_inputs_digest(&store, &tree_oid, &raw_inputs)
                        .unwrap_or_else(|e| die(e));
                    let list = meta.query_observations_by_inputs(&d, get_opt(rest, "--target"));
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "tree_oid": tree_oid,
                            "input_digest": d,
                            "input_paths": norm,
                            "observations": list
                        }))
                        .unwrap()
                    );
                } else {
                    let list = meta.query_observations(&tree_oid, get_opt(rest, "--target"));
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "tree_oid": tree_oid, "observations": list })).unwrap()
                    );
                }
            }
            _ => die("usage: giv obs record|query ..."),
        }
        return;
    }

    let ctx = discover_ctx(rest);
    match sub {
        "record" => {
            let target = get_opt(rest, "--target").unwrap_or_else(|| die("--target required"));
            let status = get_opt(rest, "--status").unwrap_or_else(|| die("--status required"));
            let duration_ms: u64 = parse_opt(rest, "--duration-ms", 0);
            let inputs = collect_inputs_arg(rest);
            let resp = rpc_call_ctx(
                &ctx,
                json!({
                    "op": "obs_record",
                    "workspace": ctx.ws,
                    "target": target,
                    "status": status,
                    "duration_ms": duration_ms,
                    "snapshot": get_opt(rest, "--snapshot"),
                    "change": get_opt(rest, "--change"),
                    "rev": get_opt(rest, "--rev"),
                    "tree": get_opt(rest, "--tree"),
                    "inputs": inputs,
                }),
            )
            .unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        }
        "query" => {
            let inputs = collect_inputs_arg(rest);
            let resp = rpc_call_ctx(
                &ctx,
                json!({
                    "op": "obs_query",
                    "workspace": ctx.ws,
                    "snapshot": get_opt(rest, "--snapshot"),
                    "rev": get_opt(rest, "--rev").unwrap_or("HEAD"),
                    "tree": get_opt(rest, "--tree"),
                    "target": get_opt(rest, "--target"),
                    "inputs": inputs,
                }),
            )
            .unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        }
        _ => die("usage: giv obs record|query ..."),
    }
}

pub(crate) fn cmd_op_log(args: &[String]) {
    let ctx = discover_ctx(args);
    let limit: u64 = parse_opt(args, "-n", 20);
    let resp = rpc_call_ctx(&ctx, json!({ "op": "op_log", "limit": limit })).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_undo(args: &[String]) {
    let ctx = discover_ctx(args);
    if has_flag(args, "--workspace") || has_flag(args, "-w") {
        let ws = ctx.ws.as_deref().unwrap_or_else(|| die("--ws required for --workspace undo"));
        let pos = positional(args, &["--control", "--ws", "--token"]);
        let steps: u64 = pos.first().and_then(|s| s.parse().ok()).unwrap_or(1);
        let resp = rpc_call_ctx(&ctx, json!({ "op": "ws_rewind", "name": ws, "steps": steps }))
            .unwrap_or_else(|e| die(e));
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return;
    }
    let pos = positional(args, &["--control", "--ws", "--token"]);
    let op_id = pos.first().map(|s| {
        s.parse::<u64>()
            .unwrap_or_else(|_| die(format!("invalid op_id `{s}` (expected positive integer)")))
    });
    let resp = rpc_call_ctx(&ctx, json!({ "op": "undo", "op_id": op_id })).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

pub(crate) fn cmd_stat(args: &[String]) {
    let ctx = discover_ctx(args);
    let resp = rpc_call_ctx(&ctx, json!({ "op": "stat" })).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}
