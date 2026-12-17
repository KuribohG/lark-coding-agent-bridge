"""Fail Linux fsync during workspace recovery, after the edits are visible."""

import json
import os
from pathlib import Path
import signal
import tempfile

from overlay_checks import compact, interrupt
from transactions import GIV, Repo, mounted, run


def fail_sync(repo, path, syscall, fault="EIO"):
    # Limit the fault to this child and this one backing path. A daemon
    # that misses the fault must not stay mounted after the test times out.
    if fault not in ("EIO", "SIGKILL"):
        raise ValueError(fault)
    target = path.resolve()
    injection = "error=EIO" if fault == "EIO" else "signal=SIGKILL"
    try:
        result = run(
            repo.root,
            "strace",
            "--kill-on-exit",
            "-f",
            "-qq",
            "-yy",
            "-P",
            target,
            "-e",
            "trace=" + syscall,
            "-e",
            f"inject={syscall}:{injection}:when=1",
            GIV,
            "daemon",
            "--repo",
            repo.root / "repo",
            "--state",
            repo.root / "state",
            "--control",
            repo.root / "ctl",
            repo.mount,
            check=False,
        )
        print(
            f"fault={fault} syscall={syscall} target={target} exit={result.returncode}\n"
            + result.stderr.decode(errors="replace"),
            flush=True,
        )
        calls = [
            line
            for line in result.stderr.splitlines()
            if (syscall + "(").encode() in line
            and ("<" + str(target) + ">").encode() in line
        ]
        if fault == "EIO":
            assert result.returncode and any(
                b"EIO" in line and b"INJECTED" in line for line in calls
            ), result
        else:
            # strace cannot print INJECTED when SIGKILL prevents syscall exit.
            assert (
                result.returncode == -signal.SIGKILL
                and b"+++ killed by SIGKILL +++" in result.stderr
                and any(line.endswith(b"= ?") for line in calls)
            ), result
        assert not repo.mount.is_mount()
    finally:
        if repo.mount.is_mount():
            run(repo.root, "fusermount3", "-uz", repo.mount)


def exercise(repo, action, *, repeats=1, kill=False):
    assert repeats > 0
    with mounted(repo.root):
        w = repo.create("retry", "topic")
        state = repo.state / w.name
        folder = w / "folder"
        folder.mkdir()
        file = folder / "tracked"
        file.write_text("original")
        repo.git(w, "add", "-A")
        repo.git(w, "commit", "-m", "setup")
        head = repo.git(w, "rev-parse", "HEAD")
        file.write_text("captured")
        extra = folder / "extra"
        extra.write_text("later")
        backing = state / "upper/folder"
        if action == "snapshot":
            sid = json.loads(run(w, GIV, "snap").stdout)["snapshot"]["id"]
            repo.git(w, "restore", "folder/tracked")
            extra.unlink()
            cmd = (GIV, "commit", "--snapshot", sid, "-m", "snapshot")
        else:
            repo.git(w, "add", "folder/tracked")
            cmd = (
                (repo.shim, "reset", "--hard")
                if action == "reset"
                else (repo.shim, "commit", "-m", "selected")
            )
        if os.geteuid() != 0:
            folder.chmod(0o555)
            try:
                denied = run(w, *cmd, check=False)
                assert (
                    denied.returncode and b"cannot edit directory" in denied.stderr
                ), denied
                assert repo.git(w, "rev-parse", "topic") == head
                assert not (state / "pending.json").exists()
                assert not (state / "prepared.json").exists()
            finally:
                folder.chmod(0o755)
        interrupt(repo, w, "meta.json", *cmd)
        published = repo.git(w, "rev-parse", "topic")
        assert (published == head) == (action == "reset")

    pending = state / "pending.json"
    meta = state / "meta.json"
    before = pending.read_bytes(), meta.read_bytes()
    faults = [(backing, "fsync")]
    if action == "snapshot":
        faults += [(backing / "tracked", "fsync"), (state / "white.log", "fdatasync")]
    else:
        # A new scan cannot discover this unlink from the remaining files.
        assert not (backing / "tracked").exists()
    hits = 0
    for path, syscall in faults:
        for fault in ("EIO", "SIGKILL") if kill else ("EIO",):
            for attempt in range(repeats):
                print(
                    f"recovery action={action} fault={fault} attempt={attempt + 1}/{repeats}",
                    flush=True,
                )
                compact(repo)
                fail_sync(repo, path, syscall, fault)
                hits += 1
                assert before == (pending.read_bytes(), meta.read_bytes())
    with mounted(repo.root):
        assert not pending.exists() and not (state / "prepared.json").exists()
        tip = repo.git(w, "rev-parse", "HEAD")
        assert tip == published
        assert repo.git(w, "rev-parse", "topic") == tip
        if action == "reset":
            assert tip == head
        else:
            assert repo.git(w, "rev-parse", "HEAD^") == head
            assert repo.git(w, "show", "HEAD:folder/tracked") == b"captured"
        assert not repo.git(w, "diff", "--cached")
        assert file.read_text() == ("captured" if action == "commit" else "original")
        if action == "snapshot":
            assert repo.git(w, "show", "HEAD:folder/extra") == b"later"
            assert not extra.exists()
        else:
            assert extra.read_text() == "later"
        (w / "resumed").write_text(action)
        repo.git(w, "add", "resumed")
        repo.git(w, "commit", "-m", "resumed")
        resumed = repo.git(w, "rev-parse", "HEAD")
        assert repo.git(w, "rev-parse", "HEAD^") == published
    with mounted(repo.root):
        assert repo.git(w, "rev-parse", "HEAD") == resumed
        assert repo.git(w, "rev-parse", "topic") == resumed
        assert repo.git(w, "rev-parse", "HEAD^") == published
        assert repo.git(w, "show", "HEAD:resumed") == action.encode()
    print(f"Recovery passed action={action} injected={hits}", flush=True)
    return hits


if __name__ == "__main__":
    for operation in ("reset", "commit", "snapshot"):
        with tempfile.TemporaryDirectory(prefix="giv-replay-") as directory:
            exercise(Repo(Path(directory)), operation)
