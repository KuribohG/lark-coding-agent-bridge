"""Linux mount tests for interrupted writes, competing publishers and restart.

Run with GIV=/absolute/path/to/giv python3 tests/durability.py --rounds 10.
Only the disposable child daemon receives a file size limit.
"""

import argparse
import concurrent.futures
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import resource
import shutil
import signal
import subprocess
import tempfile
import threading
import time

from reliability import GIT, GIV, run


def competing_writer(root, repo):
    # A failed opener must not recover the live writer's partial record or
    # replace the config. Emulate the writer without racing any real writes.
    config = repo / "config.json"
    journal = repo / "meta/events.jsonl"
    with (repo / "objects/.writer.lock").open("r+b") as lock, journal.open("ab") as f:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        start = f.tell()
        f.write(b'{"kind":"in flight')
        f.flush()
        before = config.read_bytes(), journal.read_bytes()
        for args in [
            ("init", "--from-git", root / "seed", "--ref", "main", repo),
            ("import-git", "--repo", repo, "--from-git", root / "seed"),
        ]:
            denied = run(root, GIV, *args, check=False)
            assert denied.returncode and b"locked" in denied.stderr, denied
            assert (config.read_bytes(), journal.read_bytes()) == before, args
        f.truncate(start)


@contextmanager
def mounted(root, env=None):
    mount, ctl = root / "mount", root / "ctl"
    # SIGXFSZ would terminate the child instead of returning EFBIG on a
    # short append. Inherit the ignored disposition for this child only.
    previous = signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
    try:
        daemon = subprocess.Popen(
            [
                GIV,
                "daemon",
                "--repo",
                root / "repo",
                "--state",
                root / "state",
                "--control",
                ctl,
                "--threads",
                "8",
                mount,
            ],
            restore_signals=False,
            env=env,
        )
    finally:
        signal.signal(signal.SIGXFSZ, previous)
    try:
        deadline = time.monotonic() + 20
        while not (mount.is_mount() and ctl.is_socket()):
            assert daemon.poll() is None and time.monotonic() < deadline
            time.sleep(0.02)
        yield daemon
    finally:
        if daemon.poll() is None:
            daemon.kill()
        daemon.wait(timeout=10)
        run(root, "fusermount3", "-uz", mount, check=False)
        assert not mount.is_mount()


def short_append(root, daemon, ctl):
    journal = root / "repo/meta/events.jsonl"
    run(root, *ctl, "ref_create", "name=refs/heads/before", "rev=main")
    before = journal.read_bytes()
    args = (*ctl, "ref_rename", "old=refs/heads/before", "new=refs/heads/after")
    limits = resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE)
    try:
        # Only a prefix of the first JSON line fits. Check that the next
        # operation can retry the rename on the same process and file.
        resource.prlimit(
            daemon.pid, resource.RLIMIT_FSIZE, (len(before) + 17, limits[1])
        )
        result = run(root, *args, check=False)
        assert result.returncode and b"File too large" in result.stderr, result
        assert journal.read_bytes() == before
    finally:
        resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE, limits)
    renamed = json.loads(run(root, *args).stdout)
    return renamed["oid"]


def race(root, ctl, number, writers):
    branch = f"race-{number}"
    shim = root / "git"
    nodes = []
    for i in range(writers):
        name = f"node-{number}-{i}"
        run(
            root,
            *ctl,
            "ws_create",
            "name=" + name,
            "base=main",
            "branch=" + branch,
            "human=true",
        )
        w = root / "mount" / name
        (w / "file").write_text("staged " + name)
        run(w, shim, "add", "file")
        (w / "file").write_text("later " + name)
        nodes.append(w)
    start = threading.Barrier(writers, timeout=15)

    def commit(w):
        start.wait()
        return run(w, shim, "commit", "-m", w.name, check=False)

    with concurrent.futures.ThreadPoolExecutor(writers) as pool:
        results = list(pool.map(commit, nodes))
    accepted = [w for w, result in zip(nodes, results) if result.returncode == 0]
    assert len(accepted) == 1, [(r.returncode, r.stderr[:120]) for r in results]
    return branch, [w.name for w in nodes], accepted[0].name


def check(root, outcome, renamed):
    branch, names, winner_name = outcome
    nodes = [root / "mount" / name for name in names]
    winner = root / "mount" / winner_name
    shim = root / "git"

    def git(w, *args):
        return run(w, shim, *args).stdout.strip()

    assert git(winner, "rev-parse", "after").decode() == renamed
    assert run(winner, shim, "rev-parse", "--verify", "before", check=False).returncode
    tip = git(winner, "rev-parse", branch)
    assert git(winner, "rev-parse", "HEAD") == tip
    assert git(winner, "show", "HEAD:file") == ("staged " + winner.name).encode()
    for w in nodes:
        assert (w / "file").read_text() == "later " + w.name
        staged = git(w, "diff", "--cached")
        if w == winner:
            assert not staged
        else:
            assert git(w, "rev-parse", "HEAD") == git(w, "rev-parse", "main")
            assert ("+staged " + w.name).encode() in staged, staged
    return tip


def main(rounds, writers):
    with tempfile.TemporaryDirectory(prefix="giv-dur-") as scratch:
        root = Path(scratch)
        repo, seed = root / "repo", root / "seed"
        (root / "mount").mkdir()
        (root / "git").symlink_to(GIV)
        ctl = (GIV, "ctl", "--control", root / "ctl")
        run(root, GIT, "init", "-q", "-b", "main", seed)
        (seed / "file").write_text("initial\n")
        run(seed, GIT, "add", "file")
        run(seed, GIT, "commit", "-qm", "initial")
        run(root, GIV, "init", "--copy", "--from-git", seed, "--ref", "main", repo)
        competing_writer(root, repo)
        outcomes = []
        for i in range(rounds):
            with mounted(root) as daemon:
                if i == 0:
                    renamed = short_append(root, daemon, ctl)
                else:
                    check(root, outcomes[-1], renamed)
                outcomes.append(race(root, ctl, i, writers))
                # Kill immediately after all commit responses, without shutdown.
        with mounted(root):
            check(root, outcomes[-1], renamed)
        run(root, GIV, "compact", "--repo", repo, "--compact-meta")
        with mounted(root) as daemon:
            tips = [check(root, outcome, renamed) for outcome in outcomes]
            run(root, *ctl, "shutdown")
            assert daemon.wait(timeout=15) == 0

        # Only the stopped repo and state pair should be needed to re-open
        # a --copy repository at another path, including every losing index.
        restored = root / "restore"
        restored.mkdir()
        (restored / "mount").mkdir()
        (restored / "git").symlink_to(GIV)
        for name in ("repo", "state"):
            shutil.copytree(root / name, restored / name, symlinks=True)
            (root / name).rename(root / ("original-" + name))
        seed.rename(root / "original-seed")
        with mounted(restored):
            assert [check(restored, outcome, renamed) for outcome in outcomes] == tips
        print(
            f"Durability passed with {rounds} rounds, {writers} writers and writeback={os.getenv('GIV_WRITEBACK', 'default')}"
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--writers", type=int, default=4)
    args = parser.parse_args()
    if args.rounds < 1 or args.writers < 2:
        parser.error("use at least one round and two writers")
    main(args.rounds, args.writers)
