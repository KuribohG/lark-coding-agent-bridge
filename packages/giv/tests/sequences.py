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
    for seed in args.seeds:
        with tempfile.TemporaryDirectory(prefix="giv-seq-") as temp:
            exercise(Repo(Path(temp)), seed, args.steps)
