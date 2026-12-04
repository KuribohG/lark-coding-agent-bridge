//! `giv`: scalable snapshot-first VCS, FUSE workspace daemon, GitLab bridge, and Tier-2 `git` shim.
//!
//! Multi-call binary:
//! - When invoked as `git` (via symlink `git -> giv`), runs the lightweight `git` shim.
//! - Otherwise runs the `giv` CLI / `giv daemon` server.

mod admission;
mod daemon;
mod exec;
mod fs;
mod git_bridge;
mod git_shim;
mod ignore;
mod merge;
mod meta;
mod oid;
mod setbase;
mod store;
mod workspace;

use crate::daemon::rpc_call;
use crate::meta::{MetaStore, RepoConfig};
use crate::store::ObjectStore;
use serde_json::{json, Value};
use std::env;
use std::path::{Path, PathBuf};
use std::process::exit;

const USAGE: &str = "\
usage:
  giv init [--from-git <git-repo> [--ref <ref>] [--copy] [--skip-admission]] <giv-repo>
  giv check-git <git-repo> [--ref <ref>]
  giv import-git --repo <giv-repo> --from-git <git-repo> [--ref <ref>] [--as <giv-ref>] [--copy]
  giv export-git --repo <giv-repo> --to-git <git-repo> [--ref <giv-ref>] [--as <git-ref>]
  giv sync-remote --repo <giv-repo> --remote <url> [--ref <giv-ref>] [--remote-ref <git-ref>]
  giv materialize --repo <giv-repo> (--snapshot <sid> | --rev <rev>) [--threads <n>] <dest>
  giv exec [--repo <giv-repo>|--control <sock>] (--snapshot <sid>|--rev <rev>) [--mode auto|fuse|materialize] [--daemon-socket <sock>] [--writable] [--cache-target <name>] [--skip-if-cached] [--record-obs] [--json] -- <cmd...>
  giv compact --repo <giv-repo> [--gc] [--grace-secs <secs>] [--compact-meta] [--prune-snapshots-older-than <secs>] [--keep-snapshots <n>]
  giv daemon --repo <giv-repo> --state <dir> --control <socket> [--worker-control <socket>] [--threads <n>] [--readonly] [--gc-interval-secs <n>] [--snapshot-ttl-secs <n>] [--keep-snapshots <n>] [--compact-grace-secs <n>] [--auto-compact-segments <n>] [--auto-compact-events-mb <n>] [--max-rss-mb <n>] <mountpoint>
  giv ctl --control <socket> <op> [key=value ...]
  giv git-shim [git args...]

workspace commands (auto-discover daemon via .giv-ws in cwd, or pass --control <sock> --ws <name>):
  giv status [--ignored]
  giv diff [<revA> [<revB>]] [--name-only|--name-status|--stat]
  giv snap [--label <label>] [--no-tree]
  giv snap show [--repo <giv-repo>|--control <sock>] <snap_id>
  giv snap list [--repo <giv-repo>|--control <sock>]
  giv commit -m <msg> [--author <author>] [--new]
  giv sync [<target>] [--mode reset|keep]
  giv land <change_id...> [--target <ref>] [--dry-run]
  giv revert <rev> [--target <ref>]
  giv changes [--status open|landed]
  giv log [-n <N>] [<rev>]
  giv obs record [--repo <giv-repo>|--control <sock>] --target <name> --status <pass|fail> [--snapshot <sid>|--tree <oid>|--rev <r>] [--duration-ms <ms>]
  giv obs query [--repo <giv-repo>|--control <sock>] [--snapshot <sid>|--tree <oid>|--rev <r>] [--target <name>]
  giv op-log [-n <N>]
  giv undo [<op_id>]
  giv stat";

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

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("giv: {msg}");
    exit(1);
}

fn get_opt<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            return args.get(i + 1).map(String::as_str);
        }
        if let Some(v) = args[i].strip_prefix(&format!("{flag}=")) {
            return Some(v);
        }
        i += 1;
    }
    None
}

fn parse_opt<T: std::str::FromStr>(args: &[String], flag: &str, default: T) -> T {
    match get_opt(args, flag) {
        Some(raw) => raw
            .parse::<T>()
            .unwrap_or_else(|_| die(format!("invalid integer value for {flag}: `{raw}`"))),
        None => default,
    }
}

fn parse_opt_some<T: std::str::FromStr>(args: &[String], flag: &str) -> Option<T> {
    get_opt(args, flag).map(|raw| {
        raw.parse::<T>()
            .unwrap_or_else(|_| die(format!("invalid integer value for {flag}: `{raw}`")))
    })
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn positional(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if value_flags.contains(&a) {
            i += 2;
            continue;
        }
        if value_flags.iter().any(|f| a.starts_with(&format!("{f}="))) || a.starts_with('-') {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

struct Ctx {
    sock: PathBuf,
    ws: Option<String>,
    token: Option<String>,
}

fn discover_ctx(args: &[String]) -> Ctx {
    let opt_sock = get_opt(args, "--control").map(PathBuf::from);
    let opt_ws = get_opt(args, "--ws").map(str::to_string);
    let opt_token = get_opt(args, "--token").map(str::to_string);
    if let Some(s) = opt_sock {
        return Ctx {
            sock: s,
            ws: opt_ws,
            token: opt_token.or_else(|| env::var("GIV_TOKEN").ok()),
        };
    }
    if let Ok(cwd) = env::current_dir() {
        if let Some((_, m)) = git_shim::discover_giv_workspace(&cwd) {
            return Ctx {
                sock: PathBuf::from(m.socket),
                ws: opt_ws.or(Some(m.workspace)),
                token: opt_token.or(m.token),
            };
        }
    }
    if let Ok(s) = env::var("GIV_CONTROL") {
        return Ctx {
            sock: PathBuf::from(s),
            ws: opt_ws.or_else(|| env::var("GIV_WORKSPACE").ok()),
            token: opt_token.or_else(|| env::var("GIV_TOKEN").ok()),
        };
    }
    die("not inside a giv workspace and --control / $GIV_CONTROL not set");
}

fn rpc_call_ctx(ctx: &Ctx, mut req: Value) -> std::io::Result<Value> {
    if let Some(ref tok) = ctx.token {
        if let Some(obj) = req.as_object_mut() {
            obj.entry("token".to_string()).or_insert_with(|| Value::String(tok.clone()));
        }
    }
    rpc_call(&ctx.sock, &req)
}

fn main() {
    let raw_args: Vec<String> = env::args().collect();
    let exe_name = Path::new(raw_args.first().map(String::as_str).unwrap_or("giv"))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("giv");

    // Multi-call entrypoint: when invoked via `git` symlink, act as the Tier-2 git shim!
    if exe_name == "git" {
        git_shim::run_git_shim(&raw_args[1..]);
    }

    let args = &raw_args[1..];
    let cmd = args.first().map(String::as_str).unwrap_or("--help");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };

    match cmd {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
        }
        "git-shim" => git_shim::run_git_shim(rest),
        "init" => cmd_init(rest),
        "check-git" => cmd_check_git(rest),
        "import-git" => cmd_import_git(rest),
        "export-git" => cmd_export_git(rest),
        "sync-remote" => cmd_sync_remote(rest),
        "materialize" => cmd_materialize(rest),
        "exec" => cmd_exec(rest),
        "compact" => cmd_compact(rest),
        "daemon" => cmd_daemon(rest),
        "ctl" => cmd_ctl(rest),
        "status" => cmd_status(rest),
        "diff" => cmd_diff(rest),
        "snap" => cmd_snap(rest),
        "commit" => cmd_commit(rest),
        "sync" => cmd_sync(rest),
        "land" => cmd_land(rest),
        "revert" => cmd_revert(rest),
        "changes" => cmd_changes(rest),
        "log" => cmd_log(rest),
        "obs" => cmd_obs(rest),
        "op-log" => cmd_op_log(rest),
        "undo" => cmd_undo(rest),
        "stat" => cmd_stat(rest),
        other => die(format!("unknown subcommand `{other}`\n{USAGE}")),
    }
}

fn cmd_init(args: &[String]) {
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

    // Validate admission on source Git repo BEFORE creating `repo_dir` so rejected repos leave no partial dir.
    if let Some(ref git_repo) = from_git {
        if !skip_admission {
            let (_, violations) = git_bridge::check_git_admission(git_repo, src_ref).unwrap_or_else(|e| die(e));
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

    let cfg = RepoConfig {
        base_git_dir: base_git_dir.clone(),
        ..Default::default()
    };
    let meta = MetaStore::init(&repo_dir, cfg).unwrap_or_else(|e| die(e));
    let store = ObjectStore::open(&repo_dir.join("objects"), base_git_dir.as_deref().map(Path::new))
        .unwrap_or_else(|e| die(e));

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
        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
    } else {
        // Create an empty initial commit on refs/heads/main.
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

fn cmd_check_git(args: &[String]) {
    let ref_spec = get_opt(args, "--ref").unwrap_or("HEAD");
    let pos = positional(args, &["--ref"]);
    let git_repo = PathBuf::from(pos.first().unwrap_or_else(|| die("check-git requires <git-repo>")));
    let (commit, violations) = git_bridge::check_git_admission(&git_repo, ref_spec).unwrap_or_else(|e| die(e));
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "repo": git_repo,
            "ref": ref_spec,
            "commit": commit,
            "compliant": violations.is_empty(),
            "violations": violations,
        }))
        .unwrap()
    );
    if !violations.is_empty() {
        exit(1);
    }
}

fn cmd_import_git(args: &[String]) {
    let repo_dir = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let from_git = PathBuf::from(get_opt(args, "--from-git").unwrap_or_else(|| die("--from-git required")));
    let src_ref = get_opt(args, "--ref").unwrap_or("HEAD");
    let dst_ref = get_opt(args, "--as").unwrap_or("refs/heads/main");
    let copy = has_flag(args, "--copy");
    let skip_adm = has_flag(args, "--skip-admission");
    let meta = MetaStore::open(&repo_dir).unwrap_or_else(|e| die(e));
    let base_git = meta.config().base_git_dir;
    let store = ObjectStore::open(&repo_dir.join("objects"), base_git.as_deref().map(Path::new))
        .unwrap_or_else(|e| die(e));
    let rep = git_bridge::import_from_git(&store, &meta, &from_git, src_ref, dst_ref, copy, skip_adm)
        .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
}

fn cmd_export_git(args: &[String]) {
    let repo_dir = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let to_git = PathBuf::from(get_opt(args, "--to-git").unwrap_or_else(|| die("--to-git required")));
    let src_ref = get_opt(args, "--ref").unwrap_or("refs/heads/main");
    let dst_ref = get_opt(args, "--as").unwrap_or("refs/heads/main");
    let meta = MetaStore::open(&repo_dir).unwrap_or_else(|e| die(e));
    let base_git = meta.config().base_git_dir;
    let store = ObjectStore::open(&repo_dir.join("objects"), base_git.as_deref().map(Path::new))
        .unwrap_or_else(|e| die(e));
    let real_git = git_shim::find_real_git();
    let rep = git_bridge::export_to_git(&store, &meta, &to_git, src_ref, dst_ref, &real_git)
        .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
}

fn cmd_sync_remote(args: &[String]) {
    let repo_dir = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let remote_url = get_opt(args, "--remote").unwrap_or_else(|| die("--remote required"));
    let src_ref = get_opt(args, "--ref").unwrap_or("refs/heads/main");
    let remote_ref = get_opt(args, "--remote-ref").unwrap_or("refs/heads/main");
    let meta = MetaStore::open(&repo_dir).unwrap_or_else(|e| die(e));
    let base_git = meta.config().base_git_dir;
    let store = ObjectStore::open(&repo_dir.join("objects"), base_git.as_deref().map(Path::new))
        .unwrap_or_else(|e| die(e));
    let real_git = git_shim::find_real_git();
    let rep = git_bridge::sync_remote(&store, &meta, &repo_dir, remote_url, src_ref, remote_ref, &real_git)
        .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
}

fn cmd_materialize(args: &[String]) {
    let repo_dir = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let snapshot_id = get_opt(args, "--snapshot");
    let rev = get_opt(args, "--rev");
    let threads: usize = parse_opt(args, "--threads", 16);
    let pos = positional(args, &["--repo", "--snapshot", "--rev", "--threads"]);
    let dest = PathBuf::from(pos.first().unwrap_or_else(|| die("materialize requires <dest>")));
    let meta = MetaStore::open_readonly(&repo_dir).unwrap_or_else(|e| die(e));
    let base_git = meta.config().base_git_dir;
    // Strict read-only open: safe on any remote HFAI node sharing 3FS/Weka!
    let store = ObjectStore::open_readonly(&repo_dir.join("objects"), base_git.as_deref().map(Path::new))
        .unwrap_or_else(|e| die(e));
    let tree_oid = if let Some(sid) = snapshot_id {
        let snap = meta
            .get_snapshot(sid)
            .unwrap_or_else(|| die(format!("snapshot `{sid}` not found")));
        snap.tree_oid
            .unwrap_or_else(|| die(format!("snapshot `{sid}` has no materialized tree_oid")))
    } else if let Some(r) = rev {
        let oid = meta
            .resolve_named(r)
            .or_else(|| store.resolve_oid_prefix(r).ok().flatten())
            .unwrap_or_else(|| die(format!("unknown revision `{r}`")));
        store.commit_tree(&oid).unwrap_or_else(|e| die(e))
    } else {
        die("materialize requires --snapshot <sid> or --rev <rev>")
    };
    let count = workspace::materialize_tree(&store, &tree_oid, &dest, threads).unwrap_or_else(|e| die(e));
    println!("{}", json!({ "dest": dest, "tree_oid": tree_oid, "files": count }));
}

fn cmd_compact(args: &[String]) {
    let gc = has_flag(args, "--gc");
    let grace_secs: u64 = parse_opt(args, "--grace-secs", 0);
    let prune_age: Option<u64> = parse_opt_some(args, "--prune-snapshots-older-than");
    let keep_snaps: Option<usize> = parse_opt_some(args, "--keep-snapshots");
    let do_meta = has_flag(args, "--compact-meta") || prune_age.is_some() || keep_snaps.is_some();
    if let Some(repo) = get_opt(args, "--repo") {
        let repo_dir = PathBuf::from(repo);
        // Open writable ObjectStore FIRST so `.writer.lock` rejects concurrent offline compaction while givd runs!
        let ro_meta = MetaStore::open_readonly(&repo_dir).unwrap_or_else(|e| die(e));
        let base_git = ro_meta.config().base_git_dir;
        drop(ro_meta);
        let store = ObjectStore::open(&repo_dir.join("objects"), base_git.as_deref().map(Path::new))
            .unwrap_or_else(|e| die(e));
        let meta = MetaStore::open(&repo_dir).unwrap_or_else(|e| die(e));
        let meta_rep = if do_meta {
            Some(meta.compact_meta(prune_age, keep_snaps).unwrap_or_else(|e| die(e)))
        } else {
            None
        };
        let rep = if gc {
            let keep = meta.reachable_slab_oids(&store).unwrap_or_else(|e| die(e));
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

fn cmd_daemon(args: &[String]) {
    let _ = log::set_logger(&Logger);
    log::set_max_level(log::LevelFilter::Info);
    let repo = PathBuf::from(get_opt(args, "--repo").unwrap_or_else(|| die("--repo required")));
    let state = PathBuf::from(get_opt(args, "--state").unwrap_or_else(|| die("--state required")));
    let control = PathBuf::from(get_opt(args, "--control").unwrap_or_else(|| die("--control required")));
    let worker_control = get_opt(args, "--worker-control").map(PathBuf::from);
    let threads: usize = parse_opt(args, "--threads", 64);
    let readonly = has_flag(args, "--readonly");
    let mut maintenance = fs::MaintenanceConfig::default();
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

fn cmd_ctl(args: &[String]) {
    let control = PathBuf::from(get_opt(args, "--control").unwrap_or_else(|| die("--control required")));
    let pos = positional(args, &["--control"]);
    let op = pos.first().unwrap_or_else(|| die("ctl requires <op>"));
    let mut map = serde_json::Map::new();
    map.insert("op".into(), Value::String(op.clone()));
    let string_keys = [
        "name", "workspace", "rev", "rev_a", "rev_b", "a", "b", "oid", "expected", "base", "onto", "head",
        "target", "commit", "message", "author", "label", "token", "snapshot", "change", "status", "mode",
        "src_ref", "dst_ref", "remote_ref", "git_path", "remote_url", "dest", "spec", "path", "tree",
        "actor", "diff_filter", "landed_oid",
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

fn cmd_status(args: &[String]) {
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
    println!(
        "workspace={} base={} change={}",
        ws,
        resp["base"].as_str().unwrap_or("").get(..12).unwrap_or(""),
        resp["change_id"].as_str().unwrap_or("-")
    );
    if let Some(arr) = resp["entries"].as_array() {
        if arr.is_empty() {
            println!("clean");
        } else {
            for e in arr {
                println!("  {:10} {}", e["kind"].as_str().unwrap_or(""), e["path"].as_str().unwrap_or(""));
            }
        }
    }
}

fn cmd_diff(args: &[String]) {
    let ctx = discover_ctx(args);
    let mode = if has_flag(args, "--name-only") {
        "name_only"
    } else if has_flag(args, "--name-status") {
        "name_status"
    } else if has_flag(args, "--stat") {
        "stat"
    } else {
        "patch"
    };
    let pos = positional(args, &["--control", "--ws", "--token"]);
    let mut req = json!({ "op": "diff", "workspace": ctx.ws, "mode": mode });
    if let Some(a) = pos.first() {
        req["rev_a"] = json!(a);
    }
    if let Some(b) = pos.get(1) {
        req["rev_b"] = json!(b);
    }
    let resp = rpc_call_ctx(&ctx, req).unwrap_or_else(|e| die(e));
    print!("{}", resp["text"].as_str().unwrap_or(""));
}

fn cmd_snap(args: &[String]) {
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
            let resp = rpc_call_ctx(&ctx, json!({ "op": "snap_get", "snapshot": sid })).unwrap_or_else(|e| die(e));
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

fn cmd_exec(args: &[String]) {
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

    let opts = exec::ExecOptions {
        repo_dir,
        snapshot_id: get_opt(opt_args, "--snapshot").map(str::to_string),
        rev: get_opt(opt_args, "--rev").map(str::to_string),
        mode,
        daemon_socket: get_opt(opt_args, "--daemon-socket").map(PathBuf::from),
        writable: has_flag(opt_args, "--writable"),
        cache_target: get_opt(opt_args, "--cache-target").map(str::to_string),
        skip_if_cached: has_flag(opt_args, "--skip-if-cached"),
        record_obs: has_flag(opt_args, "--record-obs"),
        json_output: has_flag(opt_args, "--json"),
        threads,
        command: cmd_args,
    };

    match exec::run_exec(opts) {
        Ok(code) => exit(code),
        Err(e) => die(e),
    }
}

fn cmd_commit(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let msg = get_opt(args, "-m")
        .or_else(|| get_opt(args, "--message"))
        .unwrap_or_else(|| die("commit requires -m <message>"));
    let resp = rpc_call_ctx(
        &ctx,
        json!({
            "op": "ws_commit",
            "name": ws,
            "message": msg,
            "author": get_opt(args, "--author"),
            "new_change": has_flag(args, "--new"),
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn cmd_sync(args: &[String]) {
    let ctx = discover_ctx(args);
    let ws = ctx.ws.clone().unwrap_or_else(|| die("workspace not detected"));
    let pos = positional(args, &["--control", "--ws", "--token", "--mode"]);
    let target = pos.first().map(String::as_str).unwrap_or("main");
    let mode = get_opt(args, "--mode").unwrap_or("keep");
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "ws_sync", "name": ws, "target": target, "mode": mode }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn cmd_land(args: &[String]) {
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
        }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn cmd_revert(args: &[String]) {
    let ctx = discover_ctx(args);
    let pos = positional(args, &["--control", "--ws", "--token", "--target"]);
    let rev = pos.first().unwrap_or_else(|| die("revert requires <rev>"));
    let resp = rpc_call_ctx(
        &ctx,
        json!({ "op": "revert", "rev": rev, "target": get_opt(args, "--target") }),
    )
    .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn cmd_changes(args: &[String]) {
    let ctx = discover_ctx(args);
    let resp = rpc_call_ctx(&ctx, json!({ "op": "change_list", "status": get_opt(args, "--status") }))
        .unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn cmd_log(args: &[String]) {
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

fn cmd_obs(args: &[String]) {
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
                    .resolve_named(rev)
                    .or_else(|| store.resolve_oid_prefix(rev).ok().flatten())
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
                let ts = meta::now_unix();
                let ts_ms = meta::now_unix_ms();
                let obs = meta::Observation {
                    id: meta::make_obs_id(&tree_oid, target),
                    tree_oid,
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
                let list = meta.query_observations(&tree_oid, get_opt(rest, "--target"));
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "tree_oid": tree_oid, "observations": list })).unwrap()
                );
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
                }),
            )
            .unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        }
        "query" => {
            let resp = rpc_call_ctx(
                &ctx,
                json!({
                    "op": "obs_query",
                    "workspace": ctx.ws,
                    "snapshot": get_opt(rest, "--snapshot"),
                    "rev": get_opt(rest, "--rev").unwrap_or("HEAD"),
                    "tree": get_opt(rest, "--tree"),
                    "target": get_opt(rest, "--target"),
                }),
            )
            .unwrap_or_else(|e| die(e));
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        }
        _ => die("usage: giv obs record|query ..."),
    }
}

fn cmd_op_log(args: &[String]) {
    let ctx = discover_ctx(args);
    let limit: u64 = parse_opt(args, "-n", 20);
    let resp = rpc_call_ctx(&ctx, json!({ "op": "op_log", "limit": limit })).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn cmd_undo(args: &[String]) {
    let ctx = discover_ctx(args);
    let pos = positional(args, &["--control", "--ws", "--token"]);
    let op_id = pos.first().map(|s| {
        s.parse::<u64>()
            .unwrap_or_else(|_| die(format!("invalid op_id `{s}` (expected positive integer)")))
    });
    let resp = rpc_call_ctx(&ctx, json!({ "op": "undo", "op_id": op_id })).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}

fn cmd_stat(args: &[String]) {
    let ctx = discover_ctx(args);
    let resp = rpc_call_ctx(&ctx, json!({ "op": "stat" })).unwrap_or_else(|e| die(e));
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
}
