"""Directory-fsync failures after ordinary index replacement or removal.

Run with GIV=/absolute/path/to/giv python3 tests/index_fsync.py.
Only a private disposable daemon is traced and interrupted.
"""

import argparse
import errno
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from reliability import GIV, run
from transactions import Repo, mounted


if not __debug__:
    raise RuntimeError("run without -O so assertions are enabled")


class FaultNotHit(RuntimeError):
    pass


def inject_directory_fsync(daemon, target, action, trace):
    strace = shutil.which("strace")
    if not strace:
        raise RuntimeError("strace is required for directory fsync injection")
    command = [
        strace,
        "-f",
        "-qq",
        "-y",
        "-P",
        str(target),
        "-e",
        "trace=fsync",
        "-e",
        "inject=fsync:error=EIO:when=1",
        "-o",
        str(trace),
        "-p",
        str(daemon.pid),
    ]
    child = subprocess.Popen(
        command,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    try:
        deadline = time.monotonic() + 10
        status = Path(f"/proc/{daemon.pid}/status")
        while "TracerPid:\t0" in status.read_text():
            assert child.poll() is None, child.stderr.read().decode(errors="replace")
            assert time.monotonic() < deadline, command
            time.sleep(0.02)
        result = action()
    finally:
        if child.poll() is None:
            child.kill()
        _, tracer_error = child.communicate(timeout=10)
    raw = trace.read_text()
    injected = raw.count("INJECTED")
    if injected == 0:
        raise FaultNotHit(
            f"directory fsync fault was not hit: {command}\n"
            + tracer_error.decode(errors="replace")
            + "\n"
            + raw
        )
    assert str(target) in raw, raw
    return result, command, raw, injected


def staged(root, name="w"):
    path = root / "state/ws" / name / "staged.json"
    return json.loads(path.read_text()) if path.exists() else {}


def porcelain(ws, repo):
    return run(ws, repo.shim, "status", "--porcelain=v1").stdout.decode().splitlines()


def assert_fenced(ws, repo):
    denied = run(ws, repo.shim, "add", "unrelated", check=False)
    assert denied.returncode and b"restart givd" in denied.stderr, denied
    assert not (repo.state / ws.name / "pending.json").exists()
    assert not (repo.state / ws.name / "prepared.json").exists()


def assert_existing_fd_fenced(held):
    accepted = False
    try:
        assert os.pwrite(held.fileno(), b"cached", 0) == len(b"cached")
        accepted = True
    except OSError as error:
        assert error.errno == errno.EROFS, error
    try:
        os.fsync(held.fileno())
    except OSError as error:
        assert error.errno == errno.EROFS, error
    else:
        assert not accepted, "accepted writeback then fsync succeeded after index recovery fence"


def replacement_faults(root, artifacts):
    repo = Repo(root)
    state = repo.state / "w"
    trace = root / "replacement.strace"
    with mounted(root) as daemon:
        ws = repo.create("w", "topic")
        (ws / "f").write_text("one\n")
        (ws / "unrelated").write_text("keep\n")
        held = (ws / "unrelated").open("r+b", buffering=0)
        result, command, raw, hits = inject_directory_fsync(
            daemon,
            state,
            lambda: run(ws, repo.shim, "add", "f", check=False),
            trace,
        )
        assert result.returncode and b"restart givd" in result.stderr, result
        assert b"cannot sync directory" in result.stderr, result
        assert b"visible but not confirmed durable" in result.stderr, result
        assert hits >= 1
        assert set(staged(root)) == {"f"}
        assert porcelain(ws, repo) == ["M  f", "?? unrelated"]
        assert_fenced(ws, repo)
        try:
            assert_existing_fd_fenced(held)
        finally:
            try:
                held.close()
            except OSError as error:
                assert error.errno == errno.EROFS, error
        assert (ws / "f").read_text() == "one\n"
        if artifacts:
            (artifacts / "replacement-first.strace").write_text(raw)
            (artifacts / "replacement-first.json").write_text(
                json.dumps(
                    {
                        "command": command,
                        "returncode": result.returncode,
                        "stderr": result.stderr.decode(),
                        "injected": hits,
                    },
                    indent=2,
                )
            )

    with mounted(root) as daemon:
        ws = repo.mount / "w"
        assert set(staged(root)) == {"f"}
        assert porcelain(ws, repo) == ["M  f", "?? unrelated"]
        assert (ws / "unrelated").read_text() == "keep\n"
        (ws / "f").write_text("two\n")
        trace2 = root / "replacement-second.strace"
        result2, command2, raw2, hits2 = inject_directory_fsync(
            daemon,
            state,
            lambda: run(ws, repo.shim, "add", "f", check=False),
            trace2,
        )
        assert result2.returncode and b"restart givd" in result2.stderr, result2
        assert b"visible but not confirmed durable" in result2.stderr, result2
        assert hits2 >= 1
        assert set(staged(root)) == {"f"}
        assert porcelain(ws, repo) == ["M  f", "?? unrelated"]
        assert_fenced(ws, repo)
        if artifacts:
            (artifacts / "replacement-second.strace").write_text(raw2)
            (artifacts / "replacement-second.json").write_text(
                json.dumps(
                    {
                        "command": command2,
                        "returncode": result2.returncode,
                        "stderr": result2.stderr.decode(),
                        "injected": hits2,
                    },
                    indent=2,
                )
            )

    with mounted(root) as daemon:
        ws = repo.mount / "w"
        assert set(staged(root)) == {"f"}
        assert porcelain(ws, repo) == ["M  f", "?? unrelated"]
        diff = run(ws, repo.shim, "diff", "--cached").stdout
        assert b"+two" in diff and b"+one" not in diff, diff
        assert (ws / "unrelated").read_text() == "keep\n"
        run(ws, repo.shim, "add", "unrelated")
        run(ws, repo.shim, "commit", "-m", "recovered")
        assert run(ws, repo.shim, "show", "HEAD:f").stdout == b"two\n"
        assert run(ws, repo.shim, "show", "HEAD:unrelated").stdout == b"keep\n"
        assert not staged(root)
        assert not (repo.state / "w" / "pending.json").exists()
        # A fresh daemon must accept another write after the recovery commit.
        (ws / "f").write_text("three\n")
        run(ws, repo.shim, "add", "f")
    with mounted(root):
        ws = repo.mount / "w"
        assert b"+three" in run(ws, repo.shim, "diff", "--cached").stdout
        assert run(ws, repo.shim, "rev-parse", "HEAD").returncode == 0
    print("PASS replacement and repeated durability failure", flush=True)


def removal_faults(root, artifacts, rm_cached):
    repo = Repo(root)
    state = repo.state / "w"
    name = "rm-cached" if rm_cached else "unstage"
    trace = root / f"{name}.strace"
    with mounted(root) as daemon:
        ws = repo.create("w", "topic")
        (ws / "unrelated").write_text("keep\n")
        if rm_cached:
            (ws / "new").write_text("private\n")
            run(ws, repo.shim, "add", "new")
            command = ("rm", "--cached", "-f", "new")
            expected = ["?? new", "?? unrelated"]
        else:
            (ws / "f").write_text("modified\n")
            run(ws, repo.shim, "add", "f")
            command = ("reset",)
            expected = [" M f", "?? unrelated"]
        assert staged(root)
        result, argv, raw, hits = inject_directory_fsync(
            daemon,
            state,
            lambda: run(ws, repo.shim, *command, check=False),
            trace,
        )
        assert result.returncode and b"restart givd" in result.stderr, result
        assert b"cannot sync directory" in result.stderr, result
        assert b"visible but not confirmed durable" in result.stderr, result
        assert hits >= 1
        assert not (state / "staged.json").exists()
        assert staged(root) == {}
        assert porcelain(ws, repo) == expected
        assert (ws / ("new" if rm_cached else "f")).exists()
        assert_fenced(ws, repo)
        if artifacts:
            (artifacts / f"{name}.strace").write_text(raw)
            (artifacts / f"{name}.json").write_text(
                json.dumps(
                    {
                        "command": argv,
                        "returncode": result.returncode,
                        "stderr": result.stderr.decode(),
                        "injected": hits,
                    },
                    indent=2,
                )
            )

    with mounted(root):
        ws = repo.mount / "w"
        assert not (state / "staged.json").exists()
        assert porcelain(ws, repo) == expected
        assert (ws / ("new" if rm_cached else "f")).exists()
        path = "new" if rm_cached else "f"
        (ws / path).write_text("after restart\n")
        run(ws, repo.shim, "add", path)
        assert path in staged(root)
    print(f"PASS {name} unlink and restart", flush=True)


def replacement_failure_control(root):
    repo = Repo(root)
    state = repo.state / "w"
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / "f").write_text("one\n")
        (ws / "unrelated").write_text("keep\n")
        run(ws, repo.shim, "add", "f")
        index = state / "staged.json"
        saved = state / "staged.saved"
        index.rename(saved)
        index.mkdir()
        try:
            (ws / "f").write_text("two\n")
            denied = run(ws, repo.shim, "add", "f", check=False)
            assert denied.returncode, denied
            assert b"visible but not confirmed durable" not in denied.stderr, denied
            assert b"restart givd" not in denied.stderr, denied
            cached = run(ws, repo.shim, "diff", "--cached").stdout
            assert b"+one" in cached and b"+two" not in cached, cached
            assert porcelain(ws, repo) == ["MM f", "?? unrelated"]
            assert not (state / "pending.json").exists()
            assert not (state / "prepared.json").exists()
        finally:
            index.rmdir()
            saved.rename(index)
        # A pre-replacement failure did not fence this daemon; retry succeeds.
        run(ws, repo.shim, "add", "f")
        cached = run(ws, repo.shim, "diff", "--cached").stdout
        assert b"+two" in cached and b"+one" not in cached, cached
        assert porcelain(ws, repo) == ["M  f", "?? unrelated"]
    print("PASS pre-replacement index failure remains retryable", flush=True)


def rename_stage_fault(root, artifacts):
    repo = Repo(root)
    state = repo.state / "w"
    trace = root / "rename.strace"
    with mounted(root) as daemon:
        ws = repo.create("w", "topic")
        (ws / "f").write_text("moved\n")
        (ws / "unrelated").write_text("keep\n")
        result, command, raw, hits = inject_directory_fsync(
            daemon,
            state,
            lambda: run(ws, repo.shim, "mv", "f", "renamed", check=False),
            trace,
        )
        assert result.returncode and b"restart givd" in result.stderr, result
        assert b"cannot sync directory" in result.stderr, result
        assert b"visible but not confirmed durable" in result.stderr, result
        assert hits >= 1
        assert not (ws / "f").exists()
        assert (ws / "renamed").read_text() == "moved\n"
        saved = staged(root)
        assert set(saved) == {"f", "renamed"}, saved
        assert saved["f"]["op"] == "delete"
        assert saved["renamed"]["op"] == "set"
        assert porcelain(ws, repo) == ["D  f", "AM renamed", "?? unrelated"]
        assert_fenced(ws, repo)
        if artifacts:
            (artifacts / "rename.strace").write_text(raw)
            (artifacts / "rename.json").write_text(
                json.dumps(
                    {
                        "command": command,
                        "returncode": result.returncode,
                        "stderr": result.stderr.decode(),
                        "injected": hits,
                    },
                    indent=2,
                )
            )

    with mounted(root):
        ws = repo.mount / "w"
        assert not (ws / "f").exists()
        assert (ws / "renamed").read_text() == "moved\n"
        assert (ws / "unrelated").read_text() == "keep\n"
        assert set(staged(root)) == {"f", "renamed"}
        assert porcelain(ws, repo) == ["D  f", "AM renamed", "?? unrelated"]
        run(ws, repo.shim, "add", "renamed")
        run(ws, repo.shim, "commit", "-m", "renamed")
        assert run(ws, repo.shim, "show", "HEAD:renamed").stdout == b"moved\n"
        assert not (repo.state / "w" / "pending.json").exists()
    print("PASS rename-stage visible index fence and restart", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact-dir", type=Path)
    args = parser.parse_args()
    if args.artifact_dir:
        args.artifact_dir.mkdir(parents=True, exist_ok=True)
    if not GIV.is_file() or not os.access(GIV, os.X_OK):
        parser.error(f"GIV is not executable: {GIV}")

    temp = Path(tempfile.mkdtemp(prefix="giv-index-fsync-"))
    try:
        for count, run_case in enumerate(
            (
                lambda root: replacement_failure_control(root),
                lambda root: replacement_faults(root, args.artifact_dir),
                lambda root: removal_faults(root, args.artifact_dir, False),
                lambda root: removal_faults(root, args.artifact_dir, True),
                lambda root: rename_stage_fault(root, args.artifact_dir),
            ),
            start=1,
        ):
            case = temp / f"case-{count}"
            case.mkdir()
            run_case(case)
    finally:
        shutil.rmtree(temp)


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise
