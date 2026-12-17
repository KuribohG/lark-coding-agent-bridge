"""Repeated failures of the same recovery intent, plus a missed-cut regression.

Short: GIV=/path/to/giv python3 tests/chaos_recovery.py --rounds 1 --repeats 2
Long:  GIV=/path/to/giv python3 tests/chaos_recovery.py --rounds 5 --repeats 4
Use GIV_WRITEBACK=0/1. Missing dependencies, missed faults and timeouts fail.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
import os
from pathlib import Path
import tempfile
from unittest.mock import patch

import chaos
import replay_io
from transactions import GIT, GIV, Repo, mounted, run


class CompletedClients(ThreadPoolExecutor):
    def submit(self, fn, *args, **kwargs):
        future = super().submit(fn, *args, **kwargs)
        # Force the scheduler outcome in which the actual mutation finishes
        # before the test observes pending. It must not count as a crash hit.
        future.result(timeout=35)
        return future


def missed_cut(repo):
    with mounted(repo.root) as daemon:
        case = chaos.prepare(repo, "miss", "commit", "plain", 1)
        with patch.object(chaos, "ThreadPoolExecutor", CompletedClients):
            try:
                chaos.interrupt(repo, daemon, [case], "cut")
            except chaos.FaultNotHit as error:
                print(f"Expected missed cut: {error}", flush=True)
            else:
                raise AssertionError("chaos accepted a cut after publication completed")
    w, _, _, after, head = case
    assert not (repo.state / w.name / "pending.json").exists()
    with mounted(repo.root):
        chaos.check(chaos.state(w, repo.shim), after, "missed cut completed state")
        assert repo.git(w, "rev-parse", "HEAD^") == head
        assert repo.git(w, "rev-parse", "HEAD") == repo.git(w, "rev-parse", w.name)


@contextmanager
def temporary_repo(storage_dir):
    with ExitStack() as stack:
        root = Path(
            stack.enter_context(tempfile.TemporaryDirectory(prefix="giv-fault-"))
        )
        if storage_dir:
            data = Path(
                stack.enter_context(
                    tempfile.TemporaryDirectory(prefix="giv-backing-", dir=storage_dir)
                )
            )
            for part in ("repo", "state", "seed"):
                (data / part).mkdir()
                (root / part).symlink_to(data / part, target_is_directory=True)
        yield Repo(root)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--repeats", type=int, default=2)
    parser.add_argument("--storage-dir", type=Path)
    args = parser.parse_args()
    if args.rounds < 1 or args.repeats < 2:
        parser.error("rounds must be positive and repeats must be at least two")
    storage = args.storage_dir.resolve() if args.storage_dir else None
    print(
        f"giv={GIV} writeback={os.getenv('GIV_WRITEBACK', 'default')} "
        f"rounds={args.rounds} repeats={args.repeats} storage={storage}",
        flush=True,
    )
    for command in ((GIT, "--version"), ("strace", "--version")):
        print(run(Path.cwd(), *command).stdout.decode().splitlines()[0], flush=True)
    with temporary_repo(storage) as repo:
        missed_cut(repo)
    hits = 0
    for step in range(args.rounds):
        for action in ("reset", "commit", "snapshot"):
            print(f"round={step + 1}/{args.rounds} action={action}", flush=True)
            with temporary_repo(storage) as repo:
                hits += replay_io.exercise(
                    repo, action, repeats=args.repeats, kill=True
                )
    expected = args.rounds * 5 * args.repeats * 2
    assert hits == expected, (hits, expected)
    print(
        f"Repeated recovery passed cases={args.rounds * 3} injected={hits} missed_cut_rejected=1",
        flush=True,
    )


if __name__ == "__main__":
    main()
