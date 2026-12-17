"""Seeded fault injection on a disposable Linux FUSE mount. See README.md."""

import argparse
from concurrent.futures import ThreadPoolExecutor, wait
from contextlib import ExitStack
import os
from pathlib import Path
import random
import resource
import shutil
import subprocess
import tempfile
import time

from overlay_checks import compact
from transactions import GIT, Repo, mounted, run
from transition_checks import block_file


COMMANDS = {
    "push": ("stash", "push", "-u"),
    "pop": ("stash", "pop", "--index"),
    "restore": ("restore", "."),
    "commit": ("commit", "-m", "publish"),
    "reset": ("reset", "--hard", "HEAD"),
}


class FaultNotHit(AssertionError):
    """The requested interruption did not leave any transaction to recover."""


def state(root, exe):
    def query(*args):
        return run(root, exe, *args).stdout

    def files(directory):
        for p in directory.iterdir():
            if p.name in (".git", ".giv", ".giv-ws"):
                continue
            if p.is_symlink():
                content = ("link", os.readlink(p))
            elif p.is_dir():
                yield from files(p)
                continue
            else:
                content = (bool(p.stat().st_mode & 0o111), p.read_bytes())
            yield str(p.relative_to(root)), content

    return {
        "files": dict(files(root)),
        "index": query("ls-files", "-s", "-z"),
        "tree": query("ls-tree", "-r", "HEAD"),
        "stashes": len(query("stash", "list").splitlines()),
    }


def check(actual, expected, where):
    for key in expected:
        if actual[key] != expected[key]:
            got, want = actual[key], expected[key]
            if key == "files":
                name = next(
                    p
                    for p in sorted(got.keys() | want.keys())
                    if got.get(p) != want.get(p)
                )
                raise AssertionError((where, name, got.get(name), want.get(name)))
            if isinstance(got, bytes):
                sep = b"\0" if key == "index" else b"\n"
                got, want = set(got.split(sep)), set(want.split(sep))
                got, want = sorted(got - want), sorted(want - got)
            raise AssertionError((where, key, str(got)[:220], str(want)[:220]))


def prepare(repo, name, action, shape, count):
    ws = repo.create(name, name)
    seed = (repo.root / "seed").resolve()
    ref = seed.parent / name
    shutil.copytree(seed, ref)
    for root, exe in ((ref, GIT), (ws, repo.shim)):
        f = root / "f"
        if shape == "collapse":
            f.unlink()
            f.mkdir()
            (f / "nested").write_text(name)
            run(root, exe, "add", "-A")
            run(root, exe, "commit", "-m", "setup")
            (f / "nested").unlink()
            f.rmdir()
        if shape == "expand":
            f.unlink()
            f.mkdir()
            (f / "nested").write_text(name)
        else:
            f.write_text(name)
        for i in range(count):
            p = root / f"p{i:03}"
            if i % 5 == 0:
                p.symlink_to(f"{name}-stage-{i}")
            else:
                p.write_text(f"{name}-stage-{i}")
                if i % 5 == 1:
                    p.chmod(0o755)
        if shape == "expand":
            # A child-only pathspec must also evict its file ancestor.
            run(root, exe, "add", "--", "f/nested", "p*")
        else:
            run(root, exe, "add", "-A")
        for i in range(count):
            p = root / f"p{i:03}"
            p.unlink()
            if i % 5 == 2:
                p.symlink_to(f"{name}-work-{i}")
            else:
                p.write_text(f"{name}-work-{i}")
        (root / "extra").write_text(f"{name}-only-copy")
        if action == "pop":
            run(root, exe, "stash", "push", "-u")
    before = state(ref, GIT)
    check(state(ws, repo.shim), before, (name, action, "setup"))
    run(ref, GIT, *COMMANDS[action])
    after = state(ref, GIT)
    assert before != after
    return ws, action, before, after, repo.git(ws, "rev-parse", "HEAD")


def interrupt(repo, daemon, cases, fault):
    # Faults affect only the child daemon and records in this temporary repo.
    with ExitStack() as stack:
        if fault == "install":
            stack.enter_context(block_file(repo.state / cases[0][0].name / "meta.json"))
        elif fault == "short":
            journal = repo.root / "repo/meta/events.jsonl"
            _, hard = resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE)
            resource.prlimit(
                daemon.pid, resource.RLIMIT_FSIZE, (journal.stat().st_size + 73, hard)
            )

        # Start every client before disconnecting the mount. Otherwise a
        # delayed client can fail its chdir before it ever contacts givd.
        clients = [
            stack.enter_context(
                subprocess.Popen(
                    [repo.shim, *COMMANDS[action]],
                    cwd=w,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.PIPE,
                )
            )
            for w, action, *_ in cases
        ]
        with ThreadPoolExecutor(max_workers=len(cases)) as pool:
            replies = [
                pool.submit(client.communicate, timeout=30) for client in clients
            ]
            if fault == "cut":
                pending = [repo.state / w.name / "pending.json" for w, *_ in cases]
                deadline = time.monotonic() + 20
                while not any(path.exists() for path in pending):
                    if all(reply.done() for reply in replies):
                        break
                    assert time.monotonic() < deadline
                    wait(replies, timeout=0.0005)
            else:
                wait(replies, timeout=35)
            assert daemon.poll() is None
            daemon.kill()
            daemon.wait(timeout=10)
            errors = [reply.result()[1] for reply in replies]
            outcomes = [client.returncode for client in clients]
    if fault == "cut" and not any(path.exists() for path in pending):
        raise FaultNotHit(f"cut fault missed: no pending transaction; exit={outcomes}")
    if fault == "install":
        assert (
            outcomes[0] and (repo.state / cases[0][0].name / "pending.json").exists()
        ), errors[0]
    if fault == "short":
        assert any(b"File too large" in error for error in errors), errors
    return outcomes


def exercise(repo, seed, step, count):
    rng = random.Random(seed + step)
    fault = ("cut", "install", "short")[step % 3]
    actions = list(COMMANDS)
    if fault == "short":
        actions = ["commit", "push", "pop"]
    rng.shuffle(actions)
    shapes = ["expand", "collapse", "plain"]
    rng.shuffle(shapes)
    print(
        f"seed={seed} step={step} fault={fault} actions={actions} shapes={shapes}",
        flush=True,
    )
    with mounted(repo.root) as daemon:
        cases = [
            prepare(repo, f"w{i}", action, shapes[i % len(shapes)], count)
            for i, action in enumerate(actions)
        ]
        outcomes = interrupt(repo, daemon, cases, fault)
    pending = {
        w.name for w, *_ in cases if (repo.state / w.name / "pending.json").exists()
    }
    print("pending", sorted(pending), "exit", outcomes, flush=True)
    # A stopped repository can be compacted before any workspace reopens.
    if fault == "install" or step % 2:
        compact(repo)
    with mounted(repo.root):
        for (w, action, before, after, head), code in zip(cases, outcomes):
            actual = state(w, repo.shim)
            # A missing response can mean either side of publication. Only
            # retry a fully untouched operation, never a partially applied one.
            tip = repo.git(w, "rev-parse", "HEAD")
            assert repo.git(w, "rev-parse", w.name) == tip
            if code and w.name not in pending and actual == before:
                assert tip == head
                repo.git(w, *COMMANDS[action])
                actual = state(w, repo.shim)
            check(actual, after, (w.name, action, "recover"))
            base = "HEAD^" if action == "commit" else "HEAD"
            assert repo.git(w, "rev-parse", base) == head
            for marker in ("pending.json", "prepared.json"):
                assert not (repo.state / w.name / marker).exists()
            if action == "push":
                repo.git(w, "stash", "pop", "--index")
                check(state(w, repo.shim), before, (w.name, action, "roundtrip"))
            (w / "resumed").write_text(w.name)
            repo.git(w, "add", "resumed")
            repo.git(w, "commit", "-m", "resumed")
    with mounted(repo.root):
        for w, *_ in cases:
            assert repo.git(w, "show", "HEAD:resumed") == w.name.encode()
    return len(pending)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seed", type=int, default=17)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--files", type=int, default=16)
    parser.add_argument(
        "--storage-dir",
        type=Path,
        help="parent for temporary repositories and state, keeping the FUSE mount local",
    )
    args = parser.parse_args()
    if args.rounds < 1 or args.files < 1:
        parser.error("rounds and files must be positive")
    recovered = 0
    for step in range(args.rounds):
        with ExitStack() as stack:
            root = Path(
                stack.enter_context(tempfile.TemporaryDirectory(prefix="giv-chaos-"))
            )
            if args.storage_dir:
                data = Path(
                    stack.enter_context(
                        tempfile.TemporaryDirectory(
                            prefix="giv-backing-", dir=args.storage_dir.resolve()
                        )
                    )
                )
                for part in ("repo", "state", "seed"):
                    (data / part).mkdir()
                    (root / part).symlink_to(data / part, target_is_directory=True)
            recovered += exercise(Repo(root), args.seed, step, args.files)
    print(f"Chaos passed rounds={args.rounds} pending={recovered}", flush=True)
