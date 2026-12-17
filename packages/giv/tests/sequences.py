"""Compare seeded editing sequences with Git, including abrupt daemon restarts."""

import argparse
from collections import deque
import os
from pathlib import Path
import random
import tempfile

from transactions import GIT, Repo, mounted, run

NAMES = ("f", "a", "nested/b", "link", "white space")
EDITS = ("write",) * 5 + ("exec", "delete", "delete", "symlink")
COMMANDS = (
    ("add", "--", "{path}"),
    ("add", "--", "{path}"),
    ("add", "-A"),
    ("add", "-u"),
    ("restore", "--", "{path}"),
    ("restore", "-SW", "--", "{path}"),
    ("restore", "--staged", "--", "{path}"),
    ("restore", "--source=HEAD", "--", "{path}"),
    ("commit", "-m", "{value}"),
    ("checkout", "--", "{path}"),
    ("reset", "HEAD", "--", "{path}"),
)


def edit(path, action, value):
    path.parent.mkdir(exist_ok=True)
    path.unlink(missing_ok=True)
    if action == "symlink":
        path.symlink_to("target-" + value)
    elif action != "delete":
        path.write_text(value + "\n")
        path.chmod(0o755 if action == "exec" else 0o644)


def files(root):
    result = {}
    for name in NAMES:
        path = root / name
        if path.is_symlink():
            result[name] = ("link", os.readlink(path))
        elif path.exists():
            result[name] = (bool(path.stat().st_mode & 0o111), path.read_bytes())
    return result


def compare(ref, ws, shim):
    expected, actual = files(ref), files(ws)
    assert expected == actual, ("worktree", expected, actual)
    for cmd in [("ls-files", "-s"), ("ls-tree", "-r", "HEAD")]:
        expected = sorted(run(ref, GIT, *cmd).stdout.splitlines())
        actual = sorted(run(ws, shim, *cmd).stdout.splitlines())
        assert expected == actual, (cmd, expected, actual)


def stash_parity(repo):
    # Compare after each half of a round trip. A successful pop can otherwise
    # hide an incorrect index or lost untracked file during push.
    cases = (
        ("f", "delete", "delete"),
        ("f", "delete", "write"),
        ("f", "write", "delete"),
        ("f", "write", "write"),
        ("link", "write", "delete"),
        ("link", "write", "write"),
    )
    with mounted(repo.root):
        for flag in ("", "-u", "--keep-index"):
            for restore in ("", "--index"):
                for i, (path, staged, working) in enumerate(cases):
                    name = f"stash-{i}{flag}{restore}"
                    ref = repo.root / name
                    run(repo.root, GIT, "clone", "-q", repo.root / "seed", ref)
                    ws = repo.create(name, name)
                    pair = ((ref, GIT), (ws, repo.shim))
                    for root, git in pair:
                        edit(root / path, staged, "staged")
                        run(root, git, "add", "-A")
                        edit(root / path, working, "working")
                        edit(root / "a", "write", "untracked")
                    for action, opt in (("push", flag), ("pop", restore)):
                        cmd = ["stash", action] + ([opt] if opt else [])
                        git, giv = [
                            run(root, exe, *cmd, check=False) for root, exe in pair
                        ]
                        assert bool(git.returncode) == bool(giv.returncode), (
                            name,
                            cmd,
                            git.stderr,
                            giv.stderr,
                        )
                        # Git 2.43 checks out the empty tree after resetting
                        # HEAD. Git 2.56 skips that checkout. Normalize only
                        # the older reference when the last file was deleted.
                        if (
                            action == "push"
                            and flag == "--keep-index"
                            and staged == "delete"
                            and not run(ref, GIT, "ls-files").stdout
                        ):
                            run(ref, GIT, "reset", "--hard", "-q")
                        try:
                            compare(ref, ws, repo.shim)
                        except AssertionError as err:
                            raise AssertionError((name, cmd, err)) from err
                        assert len(
                            run(ref, GIT, "stash", "list").stdout.splitlines()
                        ) == len(repo.git(ws, "stash", "list").splitlines()), (
                            name,
                            cmd,
                        )
                        if git.returncode:
                            break
    print("Git stash parity passed", flush=True)


def exercise(repo, seed, steps):
    rng = random.Random(seed)
    name = f"seq-{seed}"
    ref = repo.root / name
    run(repo.root, GIT, "clone", "-q", repo.root / "seed", ref)
    history = deque(maxlen=12)
    actions = EDITS + COMMANDS
    ws = repo.mount / name
    try:
        for start in range(0, steps, 32):
            with mounted(repo.root):
                if start == 0:
                    repo.create(name, name)
                compare(ref, ws, repo.shim)
                for step in range(start, min(start + 32, steps)):
                    action = rng.choice(actions)
                    path = rng.choice(NAMES)
                    value = f"s{seed}-{step}"
                    history.append((step, action, path))
                    if isinstance(action, str):
                        for root in (ref, ws):
                            edit(root / path, action, value)
                    else:
                        cmd = [arg.format(path=path, value=value) for arg in action]
                        git = run(ref, GIT, *cmd, check=False)
                        giv = run(ws, repo.shim, *cmd, check=False)
                        assert bool(git.returncode) == bool(giv.returncode), (
                            cmd,
                            git.returncode,
                            git.stderr,
                            giv.returncode,
                            giv.stderr,
                        )
                    compare(ref, ws, repo.shim)
        with mounted(repo.root):
            compare(ref, ws, repo.shim)
    except Exception:
        print(f"seed={seed} recent actions={list(history)}", flush=True)
        raise
    print(f"Git parity passed for seed={seed} steps={steps}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--steps", type=int, default=160)
    parser.add_argument("--seeds", type=int, nargs="+", default=[17, 31])
    args = parser.parse_args()
    if args.steps < 1:
        parser.error("--steps must be positive")
    with tempfile.TemporaryDirectory(prefix="giv-stash-") as temp:
        stash_parity(Repo(Path(temp)))
    for seed in args.seeds:
        with tempfile.TemporaryDirectory(prefix="giv-seq-") as temp:
            exercise(Repo(Path(temp)), seed, args.steps)
