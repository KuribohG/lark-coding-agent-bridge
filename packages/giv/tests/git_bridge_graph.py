"""Git import/export regressions through the real CLI, daemon and FUSE workspace.

GIV=/path/to/giv python3 tests/git_bridge_graph.py [--mount-parent DIR]
The mount parent must support FUSE. All repositories and sockets are temporary.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
from contextlib import contextmanager


GIV = Path(os.environ["GIV"]).resolve()
GIT = shutil.which("git")
CONTROL = "./daemon.sock"


def run(*args, check=True):
    result = subprocess.run(args, text=True, capture_output=True, timeout=30)
    if check and result.returncode:
        raise AssertionError((args, result.returncode, result.stdout, result.stderr))
    return result


def ctl(*args, check=True):
    return run(GIV, "ctl", "--control", CONTROL, *args, check=check)


@contextmanager
def daemon(mount):
    process = subprocess.Popen([GIV, "daemon", "--repo", "giv", "--state", "state",
                                "--control", CONTROL, "--threads", "4", mount])
    try:
        deadline = time.monotonic() + 20
        while not (Path(CONTROL).is_socket() and ctl("stat", check=False).returncode == 0):
            if process.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(f"giv daemon startup failed: {process.returncode}")
            try:
                process.wait(0.1)
            except subprocess.TimeoutExpired:
                pass
        yield
    finally:
        if process.poll() is None:
            ctl("shutdown", check=False)
            try:
                process.wait(15)
            except subprocess.TimeoutExpired:
                process.terminate()
                process.wait(15)
        if os.path.ismount(mount):
            run("fusermount3", "-u", mount)
        assert not os.path.ismount(mount)
        assert process.returncode == 0, process.returncode


def tag_failure(mount):
    Path("git").symlink_to(GIV)

    def attempt(tag, invoke):
        run(GIT, "-C", "source", "tag", tag)
        broken = Path("source/.git/refs/tags/broken")
        broken.write_text("7" * 40 + "\n")
        result = invoke()
        assert result.returncode != 0 and "tag import failed" in result.stderr, result
        assert "Fetched" not in result.stdout, result
        broken.unlink()
        retry = invoke()
        assert retry.returncode == 0, retry
        print(f"{tag} reported tag failure and succeeded on retry")
        return retry.stdout

    attempt("offline", lambda: run(GIV, "import-git", "--repo", "giv", "--from-git", "source",
                                   "--tags", "--as", "refs/heads/retry", check=False))
    with daemon(mount):
        result = attempt("daemon", lambda: ctl("import_git", "git_path=source", "dst_ref=refs/heads/retry",
                                               "import_tags=true", check=False))
        assert json.loads(result)["imported_tags"] == 1, result
        ctl("ws_create", "name=w", "base=main", "human=true")
        result = attempt("shim", lambda: run("./git", "-C", mount / "w", "fetch", "origin", "main", check=False))
        assert "Fetched" in result and "1 tag" in result, result


def exported_stack(mount):
    run(GIT, "clone", "-q", "--no-local", "source", "upstream")
    Path("upstream/base").unlink()
    Path("upstream/remote").write_text("remote\n")
    run(GIT, "-C", "upstream", "add", "-A")
    run(GIT, "-C", "upstream", "commit", "-qm", "remote edits")
    run(GIT, "clone", "-q", "--bare", "--no-local", "upstream", "mirror")

    def resolve(spec):
        return json.loads(ctl("resolve_rev", f"rev={spec}").stdout)["oid"]

    with daemon(mount):
        ctl("ws_create", "name=parent", "base=main")
        (mount / "parent/local").write_text("local\n")
        commit = json.loads(run(GIV, "commit", "--control", CONTROL, "--ws", "parent", "-m", "parent").stdout)
        change = commit["change_id"]
        ctl("ws_create", "name=child", "base=" + commit["commit_oid"])
        (mount / "child/child").write_text("child\n")
        child = json.loads(run(GIV, "commit", "--control", CONTROL, "--ws", "child",
                               "--parent", change, "-m", "child").stdout)["change_id"]
        land = json.loads(run(GIV, "land", "--control", CONTROL, change).stdout)
        old = resolve(change)
        assert old == resolve("main") == commit["commit_oid"]
        report = json.loads(ctl("export_git", "git_path=mirror").stdout)["export"]
        assert report["rebased_on_remote"], report
        new = report["to_oid"]
        assert new != old and new == resolve("main")
        assert new == run(GIT, "--git-dir=mirror", "rev-parse", "main").stdout.strip()
        run(GIT, "--git-dir=mirror", "fsck", "--full", "--strict")

    with daemon(mount):
        resolved = resolve(change)
        print(f"landed {old}, exported {new}, resolved {resolved}")
        assert resolve(f'@{land["main_rev"]}') == old
        synced = json.loads(ctl("stack_sync", "change=" + change).stdout)
        print(f"stack sync {synced}")
        assert resolved == new
        assert not synced["conflicts"]
        assert [(r["id"], r["onto"]) for r in synced["rebased"]] == [(child, new)]
        assert (mount / "child/remote").read_text() == "remote\n"
        assert (mount / "child/local").read_text() == "local\n"
        assert (mount / "child/child").read_text() == "child\n"
        assert not (mount / "child/base").exists()


def fixture(test, mount_parent):
    with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory(dir=mount_parent) as mount:
        cwd = Path.cwd()
        try:
            os.chdir(root)
            run(GIT, "init", "-q", "-b", "main", "source")
            Path("source/base").write_text("base\n")
            run(GIT, "-C", "source", "add", ".")
            run(GIT, "-C", "source", "commit", "-qm", "initial")
            run(GIV, "init", "--from-git", "source", "giv")
            test(Path(mount))
        finally:
            os.chdir(cwd)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mount-parent", type=Path, default=Path(tempfile.gettempdir()))
    parent = parser.parse_args().mount_parent.resolve()
    os.environ.update(GIT_AUTHOR_NAME="Graph", GIT_AUTHOR_EMAIL="graph@example.invalid",
                      GIT_COMMITTER_NAME="Graph", GIT_COMMITTER_EMAIL="graph@example.invalid",
                      GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIV_REAL_GIT=GIT)
    fixture(tag_failure, parent)
    fixture(exported_stack, parent)
