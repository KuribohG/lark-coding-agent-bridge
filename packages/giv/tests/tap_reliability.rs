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
