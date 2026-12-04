//! `giv` CLI entrypoint, shared argument helpers, and workspace context auto-discovery.

mod ops;
mod user;

use crate::daemon::rpc_call;
use crate::git_shim;
use serde_json::{json, Value};
use std::env;
use std::path::PathBuf;
use std::process::exit;

pub(crate) const USAGE: &str = "\
usage:
  human daily commands (or use standard `git` directly via ~/.local/share/giv/shim on PATH):
    giv open <git-repo> [ws-name] [--ref <ref>] [--branch <branch>] [--mount <dir>] [--state <dir>] [--copy] [--json]
    giv daemon status|ensure|stop [<slug-or-repo>]
    giv ws create <name> [--branch <b>] [--rev <r>] [--readonly] [--agent]
    giv ws list [--json]
    giv ws rm|remove <name>
    giv ws path <name>
    giv branch [<name> [<start>] | -d|-D <name>]
    giv switch [-c|-C <branch>] [-m|--merge] [-f|--force] [--detach] <target>
    giv add|stage [-A|--all] [-u|--update] [<path...>]
    giv reset [--hard|--soft|--mixed] [<rev>] | giv reset|unstage [<path...>]
    giv restore [--staged] [--source <rev>] <path...>
    giv stash [push [-m <msg>] [<path...>] | list | pop [<ref>] | apply [<ref>] | drop [<ref>]]
    giv merge <rev> [--no-commit] [--ff-only] [-m <msg>]
    giv rebase [--onto <newbase>] <upstream> | --continue | --skip | --abort
    giv cherry-pick <rev> [--no-commit]
    giv clean [-f|--force] [-d] [-x] [-n|--dry-run] [<path...>]
    giv resolve [--list] [--ours|--theirs] [--all] [--force] [<path...>]
    giv blame [-L <start>,<end>] [--rev <r>] <path>
    giv describe [--abbrev <n>] [--long] [--always] [--dirty] [<rev>]
    giv sparse [show | set <path...> [--exclude <path...>] | add <path...> [--exclude <path...>] | clear]
    giv history [-n <N>]
    giv rewind [<snap_id> | @~<N>]
    giv push [--to-git <path> | --remote <url>] [--ref <src>] [--as <dst>]
    giv pull [--from-git <path>] [--ref <src>]

  workspace & agent commands (auto-discover daemon via .giv-ws, or --control <sock> --ws <name>):
    giv status [--ignored] [--json]
    giv diff [<revA> [<revB>]] [--staged] [--name-only|--name-status|--stat]
    giv snap [--label <label>] [--no-tree]
    giv snap show|list [--repo <giv-repo>|--control <sock>] [<snap_id>]
    giv commit [-m <msg>] [--author <author>] [--amend [--no-edit]] [-a|--all] [--new] [--parent <chg_id>] [--ignore-submodules] [<path...>]
    giv sync [<target>] [--mode reset|keep|merge]
    giv land [--stack] <change_id...> [--target <ref>] [--dry-run]
    giv stack [show [<chg_id>] | sync <chg_id> [--onto <rev>] | reparent <chg_id> <parent_id|none>]
    giv revert <rev> [-n|--no-commit] [--target <ref>]
    giv changes [--status open|landed]
    giv log [-n <N>] [<rev>]
    giv index-history [<rev>] [-n <N>]
    giv obs record|query [--repo <giv-repo>|--control <sock>] [--inputs <p1,p2,...>] ...
    giv op-log [-n <N>]
    giv undo [--workspace] [<op_id>]
    giv stat

  repository & daemon plumbing:
    giv init [--from-git <git-repo> [--ref <ref>] [--copy] [--skip-admission]] <giv-repo>
    giv check-git <git-repo> [--ref <ref>]
    giv import-git --repo <giv-repo> --from-git <git-repo> [--ref <ref>] [--as <giv-ref>] [--copy]
    giv export-git --repo <giv-repo> --to-git <git-repo> [--ref <giv-ref>] [--as <git-ref>]
    giv sync-remote --repo <giv-repo> --remote <url> [--ref <giv-ref>] [--remote-ref <git-ref>]
    giv materialize --repo <giv-repo> (--snapshot <sid> | --rev <rev>) [--threads <n>] <dest>
    giv exec [--repo <giv-repo>|--control <sock>] (--snapshot <sid>|--rev <rev>) [--mode auto|fuse|materialize] ... -- <cmd...>
    giv compact --repo <giv-repo> [--gc] [--grace-secs <secs>] [--compact-meta] ...
    giv daemon --repo <giv-repo> --state <dir> --control <socket> [--worker-control <socket>] [--threads <n>] [--readonly] ... <mountpoint>
    giv ctl --control <socket> <op> [key=value ...]
    giv git-shim [git args...]";

pub(crate) fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("giv: {msg}");
    exit(1);
}

pub(crate) fn get_opt<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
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

pub(crate) fn parse_opt<T: std::str::FromStr>(args: &[String], flag: &str, default: T) -> T {
    match get_opt(args, flag) {
        Some(raw) => raw
            .parse::<T>()
            .unwrap_or_else(|_| die(format!("invalid value for {flag}: `{raw}`"))),
        None => default,
    }
}

pub(crate) fn parse_opt_some<T: std::str::FromStr>(args: &[String], flag: &str) -> Option<T> {
    get_opt(args, flag).map(|raw| {
        raw.parse::<T>()
            .unwrap_or_else(|_| die(format!("invalid value for {flag}: `{raw}`")))
    })
}

pub(crate) fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

pub(crate) fn positional(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut after_dd = false;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            out.push(args[i].clone());
            i += 1;
            continue;
        }
        if a == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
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

pub(crate) struct Ctx {
    pub sock: PathBuf,
    pub ws: Option<String>,
    pub token: Option<String>,
    pub human: bool,
    pub repo: Option<PathBuf>,
}

pub(crate) fn discover_ctx(args: &[String]) -> Ctx {
    let opt_sock = get_opt(args, "--control").map(PathBuf::from);
    let opt_ws = get_opt(args, "--ws").map(str::to_string);
    let opt_token = get_opt(args, "--token").map(str::to_string);
    if let Some(s) = opt_sock {
        return Ctx {
            sock: s,
            ws: opt_ws,
            token: opt_token.or_else(|| env::var("GIV_TOKEN").ok()),
            human: false,
            repo: None,
        };
    }
    if let Ok(cwd) = env::current_dir() {
        if let Some((_, m)) = git_shim::discover_giv_workspace(&cwd) {
            let sock = PathBuf::from(&m.socket);
            // If socket belongs to a registered human daemon that isn't running, auto-restart it!
            if rpc_call(&sock, &json!({ "op": "stat" })).is_err() {
                let _ = user::try_autostart_by_socket(&sock);
            }
            return Ctx {
                sock,
                ws: opt_ws.or(Some(m.workspace)),
                token: opt_token.or(m.token),
                human: m.human,
                repo: Some(PathBuf::from(m.repo)),
            };
        }
    }
    if let Ok(s) = env::var("GIV_CONTROL") {
        return Ctx {
            sock: PathBuf::from(s),
            ws: opt_ws.or_else(|| env::var("GIV_WORKSPACE").ok()),
            token: opt_token.or_else(|| env::var("GIV_TOKEN").ok()),
            human: false,
            repo: None,
        };
    }
    die("not inside a giv workspace and --control / $GIV_CONTROL not set");
}

pub(crate) fn rpc_call_ctx(ctx: &Ctx, mut req: Value) -> std::io::Result<Value> {
    if let Some(ref tok) = ctx.token {
        if let Some(obj) = req.as_object_mut() {
            obj.entry("token".to_string())
                .or_insert_with(|| Value::String(tok.clone()));
        }
    }
    rpc_call(&ctx.sock, &req)
}

pub fn run(args: &[String]) {
    let cmd = args.first().map(String::as_str).unwrap_or("--help");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };

    match cmd {
        "-h" | "--help" | "help" => println!("{USAGE}"),
        "git-shim" => git_shim::run_git_shim(rest),

        // Human daily commands & managed daemon UX
        "open" => user::cmd_open(rest),
        "ws" => user::cmd_ws(rest),
        "branch" => user::cmd_branch(rest),
        "switch" => user::cmd_switch(rest),
        "add" | "stage" => user::cmd_stage(rest),
        "reset" => user::cmd_reset(rest),
        "unstage" => user::cmd_unstage(rest),
        "restore" => user::cmd_restore(rest),
        "stash" => user::cmd_stash(rest),
        "merge" => user::cmd_merge(rest),
        "rebase" => user::cmd_rebase(rest),
        "cherry-pick" => user::cmd_cherry_pick(rest),
        "clean" => user::cmd_clean(rest),
        "resolve" => user::cmd_resolve(rest),
        "blame" => user::cmd_blame(rest),
        "describe" => user::cmd_describe(rest),
        "sparse" => user::cmd_sparse(rest),
        "history" => user::cmd_history(rest),
        "rewind" => user::cmd_rewind(rest),
        "push" => user::cmd_push(rest),
        "pull" => user::cmd_pull(rest),

        // Daemon: subcommands (ensure|status|stop) vs raw daemon server flags (--repo ...)
        "daemon" => match rest.first().map(String::as_str) {
            Some("ensure" | "status" | "stop") => user::cmd_daemon_manage(rest[0].as_str(), &rest[1..]),
            _ => ops::cmd_daemon_serve(rest),
        },

        // Core workspace, VCS, and plumbing commands
        "init" => ops::cmd_init(rest),
        "check-git" => ops::cmd_check_git(rest),
        "import-git" => ops::cmd_import_git(rest),
        "export-git" => ops::cmd_export_git(rest),
        "sync-remote" => ops::cmd_sync_remote(rest),
        "materialize" => ops::cmd_materialize(rest),
        "exec" => ops::cmd_exec(rest),
        "compact" => ops::cmd_compact(rest),
        "ctl" => ops::cmd_ctl(rest),
        "status" => ops::cmd_status(rest),
        "diff" => ops::cmd_diff(rest),
        "snap" => ops::cmd_snap(rest),
        "commit" => ops::cmd_commit(rest),
        "sync" => ops::cmd_sync(rest),
        "land" => ops::cmd_land(rest),
        "stack" => ops::cmd_stack(rest),
        "revert" => ops::cmd_revert(rest),
        "changes" => ops::cmd_changes(rest),
        "log" => ops::cmd_log(rest),
        "index-history" => ops::cmd_index_history(rest),
        "obs" => ops::cmd_obs(rest),
        "op-log" => ops::cmd_op_log(rest),
        "undo" => ops::cmd_undo(rest),
        "stat" => ops::cmd_stat(rest),
        other => die(format!("unknown subcommand `{other}`\n{USAGE}")),
    }
}
