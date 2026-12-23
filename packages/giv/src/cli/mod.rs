//! `giv` CLI entrypoint, shared argument helpers, and workspace context auto-discovery.

mod daemon_control;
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
    giv ws clone <src> <dst> [--branch <b>] [--readonly] [--agent|--human] [--exclude-ignored] [--json]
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
    giv rewind [<snap_id> | @~<N>] [-- <path...>]
    giv push [--to-git <path> | --remote <url>] [--ref <src>] [--as <dst>]
    giv pull [--from-git <path>] [--ref <src>]

  workspace & agent commands (auto-discover daemon via .giv-ws, or --control <sock> --ws <name>):
    giv status [--ignored] [--json]
    giv diff [<revA|snapA|@~N> [<revB|snapB|@~M>]] [--staged] [--name-only|--name-status|--stat|--shortstat|--numstat] [-- <path...>]
    giv snap [--label <label>] [--no-tree]
    giv snap show|list [--repo <giv-repo>|--control <sock>] [<snap_id>]
    giv commit [-m <msg>] [--auto-merge] [--snapshot <id>] [--author <author>] [--amend [--no-edit]] [-a|--all] [--new] [--parent <chg_id>] [--ignore-submodules] [<path...>]
    giv sync [<target>] [--mode reset|keep|merge]
    giv share push|pull --store <shared-giv-repo> --branch <branch> [--auto-merge]
    giv land [--stack] <change_id...> [--target <ref>] [--dry-run]
    giv stack [show [<chg_id>] | sync <chg_id> [--onto <rev>] | reparent <chg_id> <parent_id|none>]
    giv revert <rev> [-n|--no-commit] [--target <ref>]
    giv changes [--status open|landed]
    giv change [show <chg_id> [--json] | diff <chg_id> [r1..r2 | r2] [--full|--stat|--shortstat|--name-only|--name-status|--numstat|--json] [-- <path...>]]
    giv log [-n <N>] [<rev>]
    giv index-history [<rev>] [-n <N>]
    giv obs record|query [--repo <giv-repo>|--control <sock>] [--inputs <p1,p2,...>] ...
    giv op-log [-n <N>]
    giv undo [--workspace] [<op_id>]
    giv stat

  repository & daemon plumbing:
    giv init [--from-git <git-repo> [--ref <ref>] [--copy] [--skip-admission]] <giv-repo>
    giv check-git <git-repo> [--ref <ref>]
    giv import-git --repo <giv-repo> --from-git <git-repo> [--ref <ref>] [--as <giv-ref>] [--copy] [--tags]
    giv export-git --repo <giv-repo> --to-git <git-repo> [--ref <giv-ref>] [--as <git-ref>]
    giv sync-remote --repo <giv-repo> --remote <url> [--ref <giv-ref>] [--remote-ref <git-ref>]
    giv materialize --repo <giv-repo> (--snapshot <sid> | --rev <rev>) [--threads <n>] <dest>
    giv exec [--repo <giv-repo>|--control <sock>] (--snapshot <sid>|--rev <rev>) [--mode auto|fuse|materialize] [--trace-reads] [--sandbox off|env|strict] [--sandbox-net deny|allow] ... -- <cmd...>
    giv tap run|list [--repo <giv-repo>] [--snapshot <sid>|--rev <rev>] [--config <path>] [--filter <re>] [--stage <s>] [-j <N>] [--shard i/k] [--sandbox off|env|strict] [--sandbox-net deny|allow] [--verify-determinism] [--no-cache] [--json]
    giv tap affected --from <revA> [--to <revB>] [--repo <giv-repo>] [--config <path>] [--json]
    giv tap suspects --targets <t1,t2,...> (--heads <h0,h1,...> | --good <rev> --bad <rev>) [--repo <giv-repo>] [--config <path>] [--json]
    giv tap bisect --good <rev> --bad <rev> --target <name> [--repo <giv-repo>] [--config <path>] [--no-prune] [--json]
    giv tap watch [--ref <ref>] [--interval-secs <N>] [--once] [--auto-bisect|--no-auto-bisect] [--auto-revert] [--json]
    giv compact --control <socket> [--gc] [--grace-secs <secs>] [--compact-meta] [--keep-snapshots <n>] [--prune-snapshots-older-than <secs>]
    giv compact --repo <giv-repo> [--state <givd-state-dir> | --no-workspaces] [--gc] [--grace-secs <secs>] [--compact-meta] [--keep-snapshots <n>] [--prune-snapshots-older-than <secs>]
    giv daemon --repo <giv-repo> --state <dir> --control <socket> [--worker-control <socket>] [--threads <n>] [--readonly] ... <mountpoint>
    giv ctl --control <socket> <op> [key=value ...]
    giv git-shim [git args...]";

pub(crate) fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("giv: {msg}");
    exit(1);
}

pub(crate) fn get_opt<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let args = before_paths(args);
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
    before_paths(args).iter().any(|a| a == flag)
}

pub(super) fn before_paths(args: &[String]) -> &[String] {
    &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())]
}

const GLOBAL_VALUE_FLAGS: &[&str] = &["--control", "--ws", "--workspace", "--token"];
const HOISTABLE_GLOBAL_FLAGS: &[&str] = &["--control", "--ws", "--workspace", "--token", "--repo", "--state"];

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
        if value_flags.contains(&a) || GLOBAL_VALUE_FLAGS.contains(&a) {
            i += 2;
            continue;
        }
        if value_flags.iter().any(|f| a.starts_with(&format!("{f}=")))
            || GLOBAL_VALUE_FLAGS.iter().any(|f| a.starts_with(&format!("{f}=")))
            || a.starts_with('-')
        {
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
    let opt_ws = get_opt(args, "--ws")
        .or_else(|| get_opt(args, "--workspace"))
        .map(str::to_string);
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

/// Extracts leading global options (e.g. `giv --control <sock> --ws <name> commit ...`) and
/// reinserts them right before `--` (or at the end of subcommand args) so global flags work
/// identically whether placed before or after the subcommand.
// Normalize option-looking values once, before help, workspace discovery and
// command-specific parsers see the argv. Short options can have different arity.
fn takes_value(cmd: &str, arg: &str) -> bool {
    if HOISTABLE_GLOBAL_FLAGS.contains(&arg) {
        return !(cmd == "undo" && arg == "--workspace");
    }
    let flags: &[&str] = match cmd {
        "open" => &["--ref", "--branch", "--mount"],
        "ws" => &["--branch", "--rev", "--base"],
        "switch" => &["-c", "--create", "-C"],
        "restore" => &["-s", "--source"],
        "rebase" => &["--onto", "--author"],
        "stash" => &["-m", "--message"],
        "merge" => &["--author", "-m", "--message"],
        "cherry-pick" => &["--author"],
        "blame" => &["--rev", "-L"],
        "describe" => &["--abbrev"],
        "push" | "export-git" => &["--ref", "--as", "--remote", "--to-git"],
        "pull" | "init" | "import-git" | "check-git" => &["--from-git", "--ref", "--as"],
        "sync-remote" => &["--remote", "--ref", "--remote-ref"],
        "materialize" => &["--snapshot", "--rev", "--threads"],
        "compact" => &["--grace-secs", "--prune-snapshots-older-than", "--keep-snapshots"],
        "daemon" => &[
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
        "snap" => &["--label"],
        "exec" => &[
            "--daemon-socket",
            "--mode",
            "--threads",
            "--inputs",
            "--inputs-file",
            "--sandbox",
            "--sandbox-net",
            "--snapshot",
            "--rev",
            "--extra-fingerprint",
            "--cwd",
            "--timeout-secs",
            "--cache-target",
            "--sandbox-pass-env",
            "--sandbox-ro",
            "--sandbox-rw",
        ],
        "tap" => &[
            "--snapshot",
            "--rev",
            "--daemon-socket",
            "--mode",
            "--jobs",
            "-j",
            "--shard",
            "--threads",
            "--sandbox",
            "--sandbox-net",
            "--config",
            "--build-dir",
            "--stage",
            "--filter",
            "--good",
            "--bad",
            "--target",
            "--targets",
            "--heads",
            "--from",
            "--base",
            "--to",
            "--interval-secs",
            "--ref",
            "--state-file",
        ],
        "share" => &["--store", "--branch"],
        "commit" => COMMIT_VALUE_FLAGS,
        "sync" => &["--mode"],
        "land" => &["--target"],
        "stack" => &["--onto"],
        "revert" => &["--target", "--author", "-m", "--message"],
        "changes" => &["--status"],
        "obs" => &[
            "--inputs",
            "--tree",
            "--snapshot",
            "--rev",
            "--target",
            "--status",
            "--duration-ms",
            "--change",
        ],
        "log" | "index-history" | "history" | "op-log" => &["-n"],
        _ => &[],
    };
    flags.contains(&arg)
}

const COMMIT_VALUE_FLAGS: &[&str] = &["-m", "--message", "--author", "--parent", "--snapshot"];

fn normalize_cli_args(args: &[String]) -> (String, Vec<String>) {
    if args.is_empty() {
        return ("--help".into(), Vec::new());
    }
    if args[0] == "git-shim" {
        return ("git-shim".into(), args[1..].to_vec());
    }
    let mut hoisted: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if HOISTABLE_GLOBAL_FLAGS.contains(&a) {
            if let Some(val) = args.get(i + 1) {
                if val.starts_with('-') {
                    hoisted.push(format!("{a}={val}"));
                } else {
                    hoisted.push(args[i].clone());
                    hoisted.push(val.clone());
                }
                i += 2;
                continue;
            }
            break;
        }
        if HOISTABLE_GLOBAL_FLAGS.iter().any(|f| a.starts_with(&format!("{f}="))) {
            hoisted.push(args[i].clone());
            i += 1;
            continue;
        }
        break;
    }
    if i >= args.len() {
        return ("--help".into(), Vec::new());
    }
    let cmd = args[i].clone();
    let tail = &args[i + 1..];
    let mut rest = Vec::with_capacity(tail.len() + hoisted.len());
    let mut it = tail.iter().peekable();
    while let Some(arg) = it.next() {
        if arg == "--" {
            rest.extend(hoisted);
            rest.push(arg.clone());
            rest.extend(it.cloned());
            return (cmd, rest);
        }
        if takes_value(&cmd, arg) && it.peek().is_some_and(|value| value.starts_with('-')) {
            if it.peek().is_some_and(|value| *value == "--") {
                die(format!(
                    "missing value for {arg} before -- (use {arg}=-- for a literal value)"
                ));
            }
            rest.push(format!("{arg}={}", it.next().unwrap()));
        } else {
            rest.push(arg.clone());
        }
    }
    rest.extend(hoisted);
    (cmd, rest)
}

fn wants_help(args: &[String]) -> bool {
    for a in args {
        if a == "--" {
            break;
        }
        if a == "-h" || a == "--help" {
            return true;
        }
    }
    false
}

fn subcommand_help(cmd: &str) -> Option<String> {
    let canonical = match cmd {
        "stage" => "add",
        "unstage" => "reset",
        other => other,
    };
    let needle = format!("giv {canonical}");
    let matched: Vec<&str> = USAGE
        .lines()
        .filter(|line| {
            let t = line.trim_start();
            t.starts_with(&needle)
                && t.as_bytes()
                    .get(needle.len())
                    .is_none_or(|b| matches!(b, b' ' | b'|'))
        })
        .collect();
    if matched.is_empty() {
        return None;
    }
    let mut out = String::from("usage:\n");
    for line in matched {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("\nglobal options (accepted before or after subcommand):\n");
    out.push_str("  --control <socket>   daemon admin/worker Unix socket (default: auto-discover via .giv-ws or $GIV_CONTROL)\n");
    out.push_str("  --ws|--workspace <n> target workspace name (default: auto-discover via .giv-ws or $GIV_WORKSPACE)\n");
    out.push_str("  --token <tok>        workspace capability token (or $GIV_TOKEN)\n");
    if canonical == "compact" {
        out.push_str("\nOffline GC and snapshot pruning require the writable daemon's --state directory.\n");
        out.push_str("Use --no-workspaces only for a repository without persistent workspaces.\n");
    }
    if canonical == "ctl" {
        out.push_str("\ncommon ctl ops:\n");
        out.push_str("  stat, ws_list, ws_create name=<n> [base=<rev>] [human=true|false], ws_remove name=<n>\n");
        out.push_str("  export_git git_path=<path> [src_ref=<ref>|commit=<rev>] [dst_ref=<ref>] [objects_only=true]\n");
        out.push_str("  compact [gc=true] [grace_secs=<n>] [compact_meta=true], shutdown\n");
    }
    Some(out)
}

pub fn run(args: &[String]) {
    let (cmd_owned, rest_owned) = normalize_cli_args(args);
    let cmd = cmd_owned.as_str();
    let rest: &[String] = &rest_owned;

    if cmd == "help" {
        if let Some(sub) = rest.first() {
            if let Some(h) = subcommand_help(sub) {
                print!("{h}");
                return;
            }
        }
        println!("{USAGE}");
        return;
    }
    if matches!(cmd, "-h" | "--help") {
        println!("{USAGE}");
        return;
    }
    if cmd != "git-shim" && wants_help(rest) {
        if let Some(h) = subcommand_help(cmd) {
            print!("{h}");
            return;
        }
    }

    match cmd {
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
        "share" => ops::cmd_share(rest),
        "materialize" => ops::cmd_materialize(rest),
        "exec" => ops::cmd_exec(rest),
        "tap" => ops::cmd_tap(rest),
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
        "change" => ops::cmd_change(rest),
        "log" => ops::cmd_log(rest),
        "index-history" => ops::cmd_index_history(rest),
        "obs" => ops::cmd_obs(rest),
        "op-log" => ops::cmd_op_log(rest),
        "undo" => ops::cmd_undo(rest),
        "stat" => ops::cmd_stat(rest),
        other => die(format!("unknown subcommand `{other}`\n{USAGE}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_hoists_global_flags_before_subcommand_and_preserves_double_dash() {
        let args: Vec<String> = [
            "--control",
            "/tmp/a.sock",
            "--workspace=w1",
            "exec",
            "--rev",
            "main",
            "--",
            "echo",
            "--help",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let (cmd, rest) = normalize_cli_args(&args);
        assert_eq!(cmd, "exec");
        assert_eq!(
            rest,
            vec!["--rev", "main", "--control", "/tmp/a.sock", "--workspace=w1", "--", "echo", "--help"]
        );
        assert!(!wants_help(&rest), "--help after -- belongs to child command");
        assert_eq!(get_opt(&rest, "--control"), Some("/tmp/a.sock"));
        assert_eq!(get_opt(&rest, "--workspace"), Some("w1"));
    }

    #[test]
    fn flags_and_values_do_not_leak_into_other_options() {
        let parse = |args: &[&str]| normalize_cli_args(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).1;
        let args = parse(&[
            "--token",
            "--help",
            "commit",
            "-m",
            "--amend",
            "--author",
            "--ws",
            "--",
            "-A",
            "--control=x",
        ]);
        assert_eq!(get_opt(&args, "-m"), Some("--amend"));
        assert_eq!(get_opt(&args, "--token"), Some("--help"));
        assert_eq!(get_opt(&args, "--author"), Some("--ws"));
        assert_eq!(get_opt(&args, "--ws"), None);
        assert_eq!(get_opt(&args, "--control"), None);
        assert!(!wants_help(&args) && !has_flag(&args, "--amend") && !has_flag(&args, "-A"));
        assert_eq!(positional(&args, &["-m", "--author"]), ["-A", "--control=x"]);
        assert!(has_flag(&parse(&["switch", "-m", "--detach"]), "--detach"));
        assert!(has_flag(&parse(&["revert", "-n", "--target", "main"]), "-n"));
    }

    #[test]
    fn subcommand_help_matches_plumbing_and_aliases() {
        let h = subcommand_help("export-git").expect("export-git help");
        assert!(h.contains("giv export-git --repo"));
        let h2 = subcommand_help("ctl").expect("ctl help");
        assert!(h2.contains("dst_ref=<ref>"));
        assert!(subcommand_help("stage").is_some());
    }
}
