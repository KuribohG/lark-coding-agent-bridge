//! Exercise the real TAP CLI and its exit status without requiring a FUSE mount.
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "giv-tap-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let fixture = Self(dir);
        let init = fixture.giv().args(["init", "repo"]).output().unwrap();
        assert!(init.status.success(), "{init:?}");
        fixture
    }

    fn giv(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_giv"));
        cmd.current_dir(&self.0).env("TMPDIR", &self.0);
        cmd
    }

    fn tap(&self, config: &Value) -> Command {
        fs::write(self.0.join("config.json"), config.to_string()).unwrap();
        let mut cmd = self.giv();
        cmd.args([
            "tap",
            "run",
            "--repo",
            "repo",
            "--mode",
            "materialize",
            "--config",
            "config.json",
            "--json",
        ]);
        cmd
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn report(output: Output, code: i32) -> Value {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ok"], code == 0, "{value}");
    value
}

#[test]
fn blocked_discovery_survives_name_and_shard_selection() {
    let fixture = Fixture::new();
    let config = json!({
        "build": [{"name":"compile", "cmd":["sh", "-c", "exit 7"]}],
        "discover": [{"name":"ctest", "build":"compile", "stage":"presubmit", "preset":"ctest"}],
        "target": [{"name":"unit", "cmd":["true"]}],
    });
    for (args, passed) in [
        (["--filter", "^ctest:foo$"], 0),
        (["--shard", "1/2"], 1),
        (["--shard", "2/2"], 0),
    ] {
        let run = report(fixture.tap(&config).args(args).output().unwrap(), 1);
        assert_eq!(run["builds"][0]["exit_code"], 7);
        assert_eq!(run["failed"], 1);
        assert_eq!(run["passed"], passed);
        assert_eq!(run["total"], passed + 1);
        let blocked = run["targets"].as_array().unwrap().last().unwrap();
        assert_eq!(blocked["name"], "ctest:<discover>");
        assert_eq!(blocked["status"], "build_failed");
        assert_eq!(blocked["attempts"], 0);
    }
    let excluded = report(
        fixture.tap(&config).args(["--stage", "postsubmit"]).output().unwrap(),
        0,
    );
    assert_eq!(excluded["builds"], json!([]));
    assert_eq!(excluded["passed"], 1);
}

#[test]
fn regex_escape_is_not_a_literal_prefix_for_preset_discovery() {
    let fixture = Fixture::new();
    let config = json!({
        "build": [{"name":"compile", "cmd":["false"]}],
        "discover": [{"name":"suite", "build":"compile", "preset":"ctest"}],
    });
    let run = report(
        fixture
            .tap(&config)
            .args(["--filter", r"^\wuite:smoke$"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(run["failed"], 1);
    let excluded = report(
        fixture
            .tap(&config)
            .args(["--filter", "^other:smoke$"])
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(excluded["builds"], json!([]));
    assert_eq!(excluded["total"], 0);
}

#[test]
fn successful_empty_selection_is_distinct_from_a_failed_discovery() {
    let fixture = Fixture::new();
    let mut config = json!({
        "build": [{"name":"compile", "cmd":["true"]}],
        "discover": [{"name":"suite", "build":"compile", "cmd":["echo", "[]"]}],
    });
    let filter = ["--filter", "^suite:smoke$"];
    let run = report(fixture.tap(&config).args(filter).output().unwrap(), 0);
    assert_eq!(run["builds"][0]["status"], "pass");
    assert_eq!(run["total"], 0);
    config["discover"][0]["cmd"] = json!(["false"]);
    let failed = fixture.tap(&config).args(filter).output().unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("discover `suite` failed"));
}

#[test]
fn a_failed_build_cannot_be_reported_as_success_on_an_empty_shard() {
    let fixture = Fixture::new();
    let config = json!({
        "build": [{"name":"compile", "cmd":["false"]}],
        "target": [{"name":"unit", "build":"compile", "cmd":["true"]}],
    });
    let run = report(fixture.tap(&config).args(["--shard", "2/2"]).output().unwrap(), 1);
    assert_eq!(run["builds"][0]["status"], "fail");
    assert_eq!(run["total"], 0);
}

// Stand in for the external daemon's workspace RPCs. Commands, reports, traces and
// both on-disk discovery caches still go through the actual CLI.
impl Fixture {
    fn with_daemon(&self, cmd: &mut Command, mut reply: impl FnMut(&Value) -> Value + Send) -> Output {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::{UnixListener, UnixStream};

        // Keep the socket address short even when TMPDIR exceeds sockaddr_un.sun_path.
        #[cfg(target_os = "linux")]
        let dir = fs::File::open(&self.0).unwrap();
        #[cfg(target_os = "linux")]
        let path = PathBuf::from(format!("/proc/self/fd/{}/ctl", std::os::fd::AsRawFd::as_raw_fd(&dir)));
        #[cfg(not(target_os = "linux"))]
        let path = self.0.join("ctl");
        let listener = UnixListener::bind(&path).unwrap();
        let result = std::thread::scope(|scope| {
            scope.spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut request = String::new();
                    if BufReader::new(&stream).read_line(&mut request).unwrap() == 0 {
                        break;
                    }
                    let response = reply(&serde_json::from_str(&request).unwrap());
                    if !response.is_null() {
                        writeln!(stream, "{response}").unwrap();
                    }
                }
            });
            let output = cmd.args(["--daemon-socket", "ctl"]).output();
            drop(UnixStream::connect(&path).unwrap());
            output.unwrap()
        });
        fs::remove_file(&path).unwrap();
        result
    }

    fn workspace_rpc(&self, req: &Value) -> Value {
        let root = self.0.join("mount");
        let path = root.join(req["name"].as_str().unwrap_or_default());
        match req["op"].as_str().unwrap() {
            "stat" => json!({"ok": true, "mount":root}),
            "ws_create" => {
                fs::create_dir_all(&path).unwrap();
                json!({"ok":true, "path":path})
            }
            "ws_sync" => json!({"ok":path.exists()}),
            "ws_remove" => {
                fs::remove_dir_all(&path).unwrap();
                json!({"ok":true})
            }
            op => panic!("unexpected RPC {op}"),
        }
    }
}

fn check_discovery_change(f: &Fixture, raw: &str, change: impl FnOnce(), drop_index: bool) {
    let runs = f.0.join("runs");
    let config = json!({
        "build":[{"name":"compile", "inputs":["."], "cmd":["true"]}],
        "discover":[{
            "name":"suite", "build":"compile", "extra_fingerprints":[raw], "trace_reads":false,
            "cmd":["sh","-c", r#"
                echo run >> "$2"
                if test -e "$1/B" || { test -f "$1" && { test -x "$1" || grep -q B "$1"; }; }; then
                    echo '[{"name":"A","cmd":["true"]},{"name":"B","cmd":["true"]}]'
                else
                    echo '[{"name":"A","cmd":["true"]}]'
                fi"#, "discover", raw, runs],
        }],
    });
    let run = |variable: &str| {
        let mut cmd = f.tap(&config);
        cmd.env("TAP_INPUT", f.0.join(variable));
        report(f.with_daemon(&mut cmd, |req| f.workspace_rpc(req)), 0)
    };
    let first = run("old");
    assert_eq!(first["total"], 1);
    assert!(first["builds"][0]["build_digest"].is_string());
    assert!(f.0.join("repo/meta/tap-discover").exists());
    if drop_index {
        fs::remove_file(f.0.join("repo/meta/tap-index.json")).unwrap();
    }
    change();
    let second = run("new");
    assert_eq!(first["builds"][0]["build_digest"], second["builds"][0]["build_digest"]);
    assert_eq!(second["targets"][1]["name"], "suite:B", "{second}");
    let third = run("new");
    assert_eq!(third["targets"][1]["name"], "suite:B");
    assert_eq!(fs::read_to_string(runs).unwrap(), "run\nrun\n");
}

#[test]
fn discovery_does_not_publish_results_for_changed_inputs() {
    for kind in ["mutated", "hidden", "watch", "default-watch"] {
        for drop_index in [false, true] {
            let f = Fixture::new();
            let dep = f.0.join("dep");
            fs::create_dir(&dep).unwrap();
            let runs = f.0.join("runs");
            let config = json!({
                "defaults":{"watch_env": if kind == "default-watch" { vec!["ENABLE_B"] } else { vec![] }},
                "build":[{"name":"compile", "inputs":["."], "cmd":["true"]}],
                "discover":[{
                    "name":"suite", "build":"compile", "extra_fingerprints":[dep], "trace_reads":false,
                    "watch_env": if kind == "watch" { vec!["ENABLE_B"] } else { vec![] },
                    "cmd":["sh","-c", r#"
                        echo run >> "$2"
                        if test -e "$1/B" || test -e "$1/.git/HEAD" || test "${ENABLE_B+set}" = set; then
                            echo '[{"name":"A","cmd":["true"]},{"name":"B","cmd":["sh","-c","exit 9"]}]'
                        else
                            echo '[{"name":"A","cmd":["true"]}]'
                            if test "$3" = mutated; then touch "$1/B"; fi
                        fi"#, "discover", dep, runs, kind],
                }],
            });
            let run = |warm: bool| {
                let mut cmd = f.tap(&config);
                cmd.env_remove("ENABLE_B");
                if warm {
                    cmd.args(["--filter", "^suite:B$"]);
                    if kind.ends_with("watch") {
                        cmd.env("ENABLE_B", "");
                    }
                }
                let result = f.with_daemon(&mut cmd, |req| f.workspace_rpc(req));
                report(result, if warm { 1 } else { 0 })
            };
            assert_eq!(run(false)["targets"][0]["name"], "suite:A");
            if kind == "hidden" {
                fs::create_dir(dep.join(".git")).unwrap();
                fs::write(dep.join(".git/HEAD"), "x").unwrap();
            }
            if drop_index {
                let index = f.0.join("repo/meta/tap-index.json");
                if index.exists() {
                    fs::remove_file(index).unwrap();
                }
            }
            for _ in 0..2 {
                let warm = run(true);
                assert_eq!(warm["targets"][0]["name"], "suite:B");
                assert_eq!(warm["targets"][0]["exit_code"], 9);
            }
            assert_eq!(fs::read_to_string(runs).unwrap(), "run\nrun\n", "{kind}");
        }
    }
}

#[test]
fn missing_discovery_input_becomes_a_file() {
    let f = Fixture::new();
    let path = f.0.join("manifest");
    check_discovery_change(&f, path.to_str().unwrap(), || fs::write(&path, "B").unwrap(), false);
}

#[test]
fn discovery_input_in_build_dir_changes_content() {
    let f = Fixture::new();
    let build = f.0.join("repo/tap-build");
    fs::create_dir_all(&build).unwrap();
    fs::write(build.join("manifest"), "A").unwrap();
    check_discovery_change(
        &f,
        "$GIV_TAP_BUILD_DIR/manifest",
        || fs::write(build.join("manifest"), "B").unwrap(),
        false,
    );
}

#[test]
fn discovery_input_is_reexpanded_on_each_lookup() {
    let f = Fixture::new();
    fs::write(f.0.join("old"), "A").unwrap();
    fs::write(f.0.join("new"), "B").unwrap();
    // Force lookup through meta/tap-discover rather than the aggregated index.
    check_discovery_change(&f, "${HOST_ENV:TAP_INPUT}", || {}, true);
}

#[test]
fn directory_discovery_input_gains_a_child() {
    let f = Fixture::new();
    let dir = f.0.join("repo/cases");
    fs::create_dir(&dir).unwrap();
    check_discovery_change(
        &f,
        "${GIV_REPO}/cases",
        || fs::create_dir(dir.join("B")).unwrap(),
        false,
    );
}

#[test]
fn discovery_tracks_executable_bit_in_both_caches() {
    use std::os::unix::fs::PermissionsExt;
    for drop_index in [false, true] {
        let f = Fixture::new();
        let input = f.0.join("script");
        fs::write(&input, "A").unwrap();
        fs::set_permissions(&input, fs::Permissions::from_mode(0o644)).unwrap();
        check_discovery_change(
            &f,
            input.to_str().unwrap(),
            || fs::set_permissions(&input, fs::Permissions::from_mode(0o755)).unwrap(),
            drop_index,
        );
    }
}

#[test]
fn discovery_tracks_dangling_file_and_directory_symlinks_in_both_caches() {
    use std::os::unix::fs::symlink;
    for drop_index in [false, true] {
        for directory in [false, true] {
            let f = Fixture::new();
            let input = f.0.join("external");
            let link = f.0.join("link");
            symlink("external", &link).unwrap();
            if directory {
                fs::create_dir(&input).unwrap();
            }
            check_discovery_change(
                &f,
                link.to_str().unwrap(),
                || {
                    if directory {
                        fs::write(input.join("B"), "").unwrap();
                    } else {
                        fs::write(&input, "B").unwrap();
                    }
                },
                drop_index,
            );
        }
    }
}

impl Fixture {
    fn auxiliary_dirs(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("giv-tap-aux-"))
            .collect()
    }

    fn assert_aux_clean(&self) {
        let root = self.0.join("mount");
        if root.exists() {
            for entry in fs::read_dir(root).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(!name.to_string_lossy().starts_with("tapaux-"), "leaked {name:?}");
            }
        }
        assert_eq!(self.auxiliary_dirs(), Vec::<PathBuf>::new());
    }
}

#[test]
fn auxiliary_spawn_failure_cleans_daemon_and_materialized_workspaces() {
    let f = Fixture::new();
    let config = json!({"defaults":{"fingerprint_cmd":[f.0.join("does-not-exist")]}});
    for _ in 0..3 {
        let run = f.with_daemon(&mut f.tap(&config), |req| f.workspace_rpc(req));
        assert!(!run.status.success());
        assert!(String::from_utf8_lossy(&run.stderr).contains("os error 2"));
        f.assert_aux_clean();
        let local = f.tap(&config).output().unwrap();
        assert!(!local.status.success());
        f.assert_aux_clean();
    }
}

#[test]
fn auxiliary_create_with_missing_path_or_lost_reply_does_not_leak() {
    let f = Fixture::new();
    let config = json!({"defaults":{"fingerprint_cmd":["true"]}});
    for response in [json!({"ok":true}), Value::Null] {
        for _ in 0..2 {
            let mut created = false;
            let run = f.with_daemon(&mut f.tap(&config), |req| {
                let answer = f.workspace_rpc(req);
                if req["op"] == "ws_create" {
                    created = true;
                    return response.clone();
                }
                answer
            });
            assert!(created && !run.status.success());
            f.assert_aux_clean();
        }
    }
}

#[test]
fn auxiliary_sandbox_failure_disables_tracing_but_keeps_incremental_build_workspace() {
    let f = Fixture::new();
    let config = json!({
        "build":[{"name":"compile","cmd":["true"],"sandbox":"env"}],
        "target":[{"name":"unit","build":"compile","cmd":["true"]}],
    });
    for _ in 0..3 {
        let mut trace = Vec::new();
        let run = f.with_daemon(&mut f.tap(&config), |req| {
            if req["op"] == "ws_trace" {
                let enabled = req["enable"].as_bool().unwrap();
                trace.push(enabled);
                if enabled {
                    // Force sandbox::apply to fail while preparing its private TMPDIR.
                    fs::write(f.auxiliary_dirs()[0].join("sandbox-tmp"), "").unwrap();
                }
                return json!({"ok":true});
            }
            f.workspace_rpc(req)
        });
        assert!(!run.status.success());
        assert_eq!(trace, [true, false]);
        f.assert_aux_clean();
        let mut workspaces = fs::read_dir(f.0.join("mount")).unwrap();
        assert!(workspaces
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("tap-build-"));
        assert!(workspaces.next().is_none());
    }
}

#[test]
fn auxiliary_rejected_create_does_not_remove_an_unowned_workspace() {
    let f = Fixture::new();
    let config = json!({"defaults":{"fingerprint_cmd":["true"]}});
    let run = f.with_daemon(&mut f.tap(&config), |req| {
        assert_eq!(req["op"], "ws_create");
        json!({"ok":false, "error":"name already taken"})
    });
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("name already taken"));
    f.assert_aux_clean();
}

#[test]
fn auxiliary_empty_command_is_rejected_before_allocating_scratch() {
    let f = Fixture::new();
    let config = json!({
        "build":[{"name":"compile","cmd":[]}],
        "target":[{"name":"unit","build":"compile","cmd":["true"]}],
    });
    let run = f.with_daemon(&mut f.tap(&config), |_| panic!("unexpected workspace RPC"));
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("empty TAP auxiliary command"));
    f.assert_aux_clean();
}
