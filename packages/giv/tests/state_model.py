"""Check GIV against an independent finite HEAD/index/worktree model.

Short runs enumerate every action from each distinct state through --depth;
long runs use --seeds/--steps. A failure prints a JSON trace accepted by
--replay. --backend native cross-checks the same predictions with Git 2.45+.
The model covers literal paths, files, directories, staging and commits. It
does not model stash, conflicts, intent-to-add, branches racing or I/O faults.
"""

from __future__ import annotations

import argparse
import copy
import errno
import hashlib
import itertools
import json
import os
from pathlib import Path
import random
import shlex
import shutil
import subprocess
import tempfile
import time
from collections import deque
from dataclasses import asdict, dataclass, field

if not __debug__:
    raise RuntimeError("run without -O so assertions are enabled")


@dataclass(frozen=True)
class Blob:
    text: str
    mode: str = "100644"

    def oid(self):
        data = self.text.encode()
        return hashlib.sha1(
            b"blob " + str(len(data)).encode() + b"\0" + data
        ).hexdigest()


INITIAL = {"f": Blob("base\n"), "p/q": Blob("child\n"), "other": Blob("keep\n")}


def under(path, selection):
    return selection == "." or path == selection or path.startswith(selection + "/")


def collides(a, b):
    return under(a, b) or under(b, a)


def valid_tree(tree):
    return all(not collides(a, b) for a, b in itertools.combinations(tree, 2))


@dataclass(frozen=True)
class Action:
    op: str
    paths: tuple[str, ...] = ()
    text: str = "edit\n"


@dataclass
class State:
    head: dict[str, Blob] = field(default_factory=lambda: dict(INITIAL))
    index: dict[str, Blob] = field(default_factory=lambda: dict(INITIAL))
    work: dict[str, Blob] = field(default_factory=lambda: dict(INITIAL))
    dirs: set[str] = field(default_factory=lambda: {"p"})
    commits: int = 0
    prune_empty: bool = False

    def key(self):
        # History-independent commands: equal H/I/W and directories have equal
        # successors. Count is checked at runtime but irrelevant to exploration.
        return (
            (self.prune_empty,)
            + tuple(
                tuple(sorted(t.items())) for t in (self.head, self.index, self.work)
            )
            + (tuple(sorted(self.dirs)),)
        )

    def validate(self):
        assert all(valid_tree(t) for t in (self.head, self.index, self.work))
        assert not set(self.work) & self.dirs
        assert all(not under(d, p) for d in self.dirs for p in self.work)

    def step(self, action: Action, mutant=None):
        out = copy.deepcopy(self)
        op, paths = action.op, action.paths
        path = paths[0] if paths else "."
        if op in ("write", "symlink"):
            if path in out.dirs or any(under(path, p) and path != p for p in out.work):
                return self, False
            mode = out.work.get(path, Blob("")).mode
            out.work[path] = Blob(
                action.text,
                "120000"
                if op == "symlink"
                else (mode if mode != "120000" else "100644"),
            )
            out.dirs.update(str(p) for p in Path(path).parents if str(p) != ".")
        elif op == "chmod":
            if path not in out.work or out.work[path].mode == "120000":
                return self, False
            out.work[path] = Blob(out.work[path].text, action.text)
        elif op == "unlink":
            if path not in out.work:
                return self, False
            del out.work[path]
        elif op == "mkdir":
            if any(under(path, p) for p in out.work):
                return self, False
            out.dirs.add(path)
            out.dirs.update(str(p) for p in Path(path).parents if str(p) != ".")
        elif op == "rmdir":
            if path not in out.dirs or any(
                n != path and under(n, path) for n in set(out.work) | out.dirs
            ):
                return self, False
            out.dirs.remove(path)
        elif op in ("add", "update"):
            candidates = set(out.index) | (set(out.work) if op == "add" else set())
            # Mutant mirrors the old validation mistake: a staged deletion in
            # status was allowed to satisfy a pathspec after leaving the index.
            validation = candidates | (out.dirs if op == "add" else set())
            validation |= set(out.head) if mutant == "deleted-pathspec" else set()
            if any(
                p != "." and not any(under(n, p) for n in validation) for p in paths
            ):
                return self, False
            selected = {
                n for n in candidates if not paths or any(under(n, p) for p in paths)
            }
            for n in selected:
                out.index.pop(n, None)
            for n in selected & out.work.keys():
                # A selected file replaces a conflicting file/directory index
                # entry even if that entry lies outside the literal selection.
                out.index = {p: b for p, b in out.index.items() if not collides(n, p)}
                out.index[n] = out.work[n]
        elif op == "unstage":
            names = {
                n
                for n in set(out.head) | set(out.index)
                if not paths or any(under(n, p) for p in paths)
            }
            for n in names:
                out.index.pop(n, None)
            for n in names & out.head.keys():
                out.index = {p: b for p, b in out.index.items() if not collides(n, p)}
                out.index[n] = out.head[n]
        elif op == "commit":
            tree = dict(out.index)
            if paths:
                candidates = set(out.head) | set(out.index)
                if any(not any(under(n, p) for n in candidates) for p in paths):
                    return self, False
                selected = {n for n in candidates if any(under(n, p) for p in paths)}
                if selected & out.dirs:
                    return self, False
                tree = {n: b for n, b in out.head.items() if n not in selected}
                for n in selected:
                    out.index.pop(n, None)
                for n in selected & out.work.keys():
                    tree = {p: b for p, b in tree.items() if not collides(n, p)}
                    tree[n] = out.work[n]
                    out.index = {
                        p: b for p, b in out.index.items() if not collides(n, p)
                    }
                    out.index[n] = out.work[n]
            if tree == out.head:
                return self, False
            if out.prune_empty:
                # Native Git commits keep these physical empty directories. GIV
                # may drop old tracked parents absent from the new tree. Only
                # ancestors of deleted HEAD leaves are eligible; unrelated
                # empty directories and every remaining local child survive.
                parents = {
                    str(parent)
                    for name in out.head.keys() - tree.keys()
                    for parent in Path(name).parents
                    if str(parent) != "."
                }
                for directory in sorted(
                    parents, key=lambda p: p.count("/"), reverse=True
                ):
                    children = set(tree) | set(out.work) | (out.dirs - {directory})
                    if not any(under(name, directory) for name in children):
                        out.dirs.discard(directory)
            out.head = tree
            out.commits += 1
        elif op == "restart":
            pass
        else:
            raise ValueError(action)
        out.validate()
        return out, True

    def successors(self, action):
        state, accepted = self.step(action)
        if not (accepted and self.prune_empty and action.op == "commit"):
            return [(state, accepted)]
        optional = sorted(self.dirs - state.dirs)
        outcomes = []
        # The contract permits retaining or pruning only these empty tracked
        # parents. Generate allowed states before observing the implementation.
        for mask in itertools.product((False, True), repeat=len(optional)):
            candidate = copy.deepcopy(state)
            candidate.dirs.update(p for p, keep in zip(optional, mask) if keep)
            names = set(candidate.work) | candidate.dirs
            if all(
                str(parent) in candidate.dirs
                for name in names
                for parent in Path(name).parents
                if str(parent) != "."
            ):
                candidate.validate()
                outcomes.append((candidate, True))
        return outcomes


ALPHABET = (
    Action("write", ("f",)),
    Action("write", ("f",), "later\n"),
    Action("write", ("new",)),
    Action("write", ("p/q",)),
    Action("write", ("p",)),
    Action("write", ("f/child",)),
    Action("unlink", ("f",)),
    Action("unlink", ("p/q",)),
    Action("mkdir", ("f",)),
    Action("rmdir", ("p",)),
    Action("add"),
    Action("add", ("f",)),
    Action("add", ("p",)),
    Action("add", ("f/child",)),
    Action("add", ("new", "f")),
    Action("update", ("f",)),
    Action("unstage", ("f",)),
    Action("commit"),
    Action("commit", ("f",)),
    Action("commit", ("f/child",)),
    Action("chmod", ("f",), "100755"),
    Action("symlink", ("f",), "target"),
)

CASES = {
    "deleted-last-child": [
        Action("unlink", ("p/q",)),
        Action("add"),
        Action("commit"),
    ],
    "unrelated-empty-directory": [
        Action("mkdir", ("local",)),
        Action("unlink", ("p/q",)),
        Action("add", ("p/q",)),
        Action("commit"),
    ],
    "untracked-sibling-file": [
        Action("write", ("p/local",), "keep\n"),
        Action("unlink", ("p/q",)),
        Action("add", ("p/q",)),
        Action("commit"),
    ],
    "untracked-sibling-directory": [
        Action("mkdir", ("p/local",)),
        Action("unlink", ("p/q",)),
        Action("add", ("p/q",)),
        Action("commit"),
    ],
    "directory-to-file": [
        Action("unlink", ("p/q",)),
        Action("rmdir", ("p",)),
        Action("write", ("p",)),
        Action("add", ("p",)),
        Action("commit"),
    ],
    "partial-child-commit": [
        Action("unlink", ("f",)),
        Action("write", ("f/child",)),
        Action("add", ("f/child",)),
        Action("commit", ("f/child",)),
    ],
    "executable-index-separation": [
        Action("chmod", ("f",), "100755"),
        Action("add", ("f",)),
        Action("chmod", ("f",), "100644"),
        Action("commit"),
    ],
    "symlink-index-separation": [
        Action("symlink", ("f",), "staged-target"),
        Action("add", ("f",)),
        Action("symlink", ("f",), "later-target"),
        Action("commit"),
    ],
    "empty-directory-add": [
        Action("unlink", ("f",)),
        Action("add", ("f",)),
        Action("mkdir", ("f",)),
        Action("add", ("f",)),
    ],
    "empty-parent-add": [
        Action("unlink", ("p/q",)),
        Action("add"),
        Action("add", ("p",)),
    ],
    "staged-deletion-pathspec": [
        Action("unlink", ("f",)),
        Action("add", ("f",)),
        Action("add", ("f",)),
    ],
    "recreated-deletion-update": [
        Action("unlink", ("f",)),
        Action("add"),
        Action("write", ("f",)),
        Action("update", ("f",)),
    ],
    "index-worktree-separation": [
        Action("write", ("f",), "staged\n"),
        Action("add", ("f",)),
        Action("write", ("f",), "later\n"),
        Action("commit"),
    ],
    "parent-partial-selection": [
        Action("write", ("p/q",)),
        Action("write", ("new",)),
        Action("add", ("p",)),
        Action("commit"),
    ],
    "file-to-directory": [
        Action("unlink", ("f",)),
        Action("write", ("f/child",)),
        Action("add", ("f",)),
        Action("commit"),
    ],
    "directory-commit-rejected": [
        Action("unlink", ("f",)),
        Action("mkdir", ("f",)),
        Action("commit", ("f",)),
    ],
    "multiple-path-validation": [
        Action("write", ("new",)),
        Action("add", ("new", "missing")),
    ],
    "partial-commit-preserves-index": [
        Action("write", ("f",)),
        Action("write", ("p/q",)),
        Action("add"),
        Action("write", ("f",), "later\n"),
        Action("commit", ("f",)),
    ],
}


def enumerate_short(depth, prune_empty=False):
    initial = State(prune_empty=prune_empty)
    queue = deque([(initial, ())])
    seen = {initial.key()}
    traces = set()
    edges = []
    while queue:
        state, prefix = queue.popleft()
        if len(prefix) >= depth:
            continue
        for action in ALPHABET:
            trace = prefix + (action,)
            if trace not in traces:
                edges.append(trace)
                traces.add(trace)
            for after, accepted in state.successors(action):
                if accepted and after.key() not in seen:
                    seen.add(after.key())
                    queue.append((after, trace))
    return edges, len(seen)


def counterexample(mutant, depth, prune_empty=False):
    # Lockstep product, rather than pruning by only the correct model, keeps
    # mutant state changes that have not produced a visible discrepancy yet.
    initial = State(prune_empty=prune_empty)
    queue = deque([(initial, initial, ())])
    seen = {(initial.key(), initial.key())}
    while queue:
        expected, actual, trace = queue.popleft()
        if len(trace) == depth:
            continue
        for action in ALPHABET:
            e, ok = expected.step(action)
            a, bad_ok = actual.step(action, mutant)
            prefix = trace + (action,)
            if ok != bad_ok or e.key() != a.key():
                return prefix
            key = e.key(), a.key()
            if key not in seen:
                seen.add(key)
                queue.append((e, a, prefix))
    raise AssertionError("mutant survived")


class Native:
    def __init__(
        self, root, git, branch="main", initialize=True, restart=None, prune_empty=False
    ):
        self.root, self.git, self.branch = root, git, branch
        self.restart = restart
        self.prune_empty = prune_empty
        self.last_result = None
        if initialize:
            self.query("init", "-q", "-b", branch)
            for name, blob in INITIAL.items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(blob.text)
            self.query("add", "-A")
            self.query("commit", "-qm", "initial")

    def run(self, *args):
        env = dict(
            os.environ,
            GIT_CONFIG_NOSYSTEM="1",
            GIT_CONFIG_GLOBAL="/dev/null",
            GIT_AUTHOR_NAME="Model",
            GIT_AUTHOR_EMAIL="model@example.test",
            GIT_COMMITTER_NAME="Model",
            GIT_COMMITTER_EMAIL="model@example.test",
        )
        self.last_result = subprocess.run(
            [self.git, *args], cwd=self.root, env=env, capture_output=True, timeout=30
        )
        return self.last_result

    def query(self, *args):
        result = self.run(*args)
        assert result.returncode == 0, (
            args,
            result.returncode,
            result.stderr.decode(errors="replace"),
        )
        return result.stdout

    def step(self, action):
        path = self.root / action.paths[0] if action.paths else self.root
        self.last_result = None
        # Reject traversal through a symlink before touching a test path. This
        # is filesystem setup validation, independent of the model's decision.
        if any(
            parent.is_symlink()
            for parent in path.parents
            if parent != self.root and self.root in parent.parents
        ):
            return False
        try:
            if action.op == "write":
                path.parent.mkdir(parents=True, exist_ok=True)
                if path.is_symlink():
                    path.unlink()
                path.write_text(action.text)
            elif action.op == "symlink":
                path.parent.mkdir(parents=True, exist_ok=True)
                if path.is_symlink() or path.is_file():
                    path.unlink()
                path.symlink_to(action.text)
            elif action.op == "chmod":
                if path.is_symlink() or not path.is_file():
                    return False
                path.chmod(int(action.text, 8) & 0o777)
            elif action.op == "unlink":
                path.unlink()
            elif action.op == "mkdir":
                path.mkdir(parents=True, exist_ok=True)
            elif action.op == "rmdir":
                path.rmdir()
            elif action.op == "restart":
                if self.restart:
                    self.restart()
            else:
                args = {
                    "add": ["add", "-A"],
                    "update": ["add", "-u"],
                    "unstage": ["reset", "-q", "HEAD"],
                    "commit": ["commit", "-m", "model"],
                }[action.op]
                if action.paths:
                    args += ["--", *action.paths]
                result = self.run(*args)
                assert result.returncode >= 0, (
                    "command killed",
                    args,
                    result.returncode,
                )
                return result.returncode == 0
        except OSError as error:
            if error.errno not in (
                errno.ENOENT,
                errno.ENOTDIR,
                errno.EISDIR,
                errno.EEXIST,
                errno.ENOTEMPTY,
            ):
                raise
            return False
        return True

    def observe(self):
        work, dirs = {}, set()
        for path in self.root.rglob("*"):
            name = str(path.relative_to(self.root))
            if ".git" in Path(name).parts:
                continue
            if path.is_symlink():
                work[name] = Blob(os.readlink(path), "120000")
            elif path.is_file():
                work[name] = Blob(
                    path.read_text(),
                    "100755" if path.stat().st_mode & 0o111 else "100644",
                )
            elif path.is_dir():
                dirs.add(name)
            else:
                raise AssertionError(("unexpected file type", name))
        index = set()
        for line in self.query("ls-files", "-s", "-z").split(b"\0"):
            if line:
                fields, name = line.decode().split("\t")
                mode, oid, stage = fields.split()
                assert stage == "0", ("index stage", name, stage)
                index.add((name, mode, oid))
        head = set()
        for line in self.query("ls-tree", "-rz", "HEAD").split(b"\0"):
            if line:
                fields, name = line.decode().split("\t")
                mode, kind, oid = fields.split()
                assert kind == "blob", ("tree entry", name, kind)
                head.add((name, mode, oid))
        return {
            "work": work,
            "directories": dirs,
            "index": index,
            "head": head,
            "commit count": int(self.query("rev-list", "--count", "HEAD")),
            "head oid": self.query("rev-parse", "HEAD"),
            "branch oid": self.query("rev-parse", self.branch),
            "branch attachment": self.query("symbolic-ref", "--short", "HEAD")
            .strip()
            .decode(),
        }

    def compare(self, state, observation=None):
        actual = self.observe() if observation is None else observation
        expected = {
            "work": state.work,
            "directories": state.dirs,
            "index": {(p, b.mode, b.oid()) for p, b in state.index.items()},
            "head": {(p, b.mode, b.oid()) for p, b in state.head.items()},
            "commit count": state.commits + 1,
            "branch attachment": self.branch,
        }
        for name, value in expected.items():
            assert actual[name] == value, (name, actual[name], value)
        assert actual["head oid"] == actual["branch oid"], (
            "branch tip",
            actual["head oid"],
            actual["branch oid"],
        )


class GivSession:
    def __init__(self, root, git):
        # Reuse only the existing disposable process/mount fixture. Neither it
        # nor any daemon metadata supplies the model's expected state.
        from durability import mounted
        from reliability import GIV, run

        self.root, self.giv, self.run, self.mounted = root, GIV, run, mounted
        seed = root / "seed"
        seed.mkdir()
        Native(seed, git)
        (root / "mount").mkdir()
        self.shim = root / "git"
        self.shim.symlink_to(GIV)
        run(root, GIV, "init", "--from-git", seed, "--copy", root / "repo")
        self.context = None
        self.restarts = 0
        self.counter = 0

    def start(self):
        self.context = self.mounted(self.root)
        self.context.__enter__()

    def stop(self):
        if self.context:
            context, self.context = self.context, None
            context.__exit__(None, None, None)

    def restart(self):
        self.stop()
        self.start()
        self.restarts += 1

    def create(self):
        name = f"model-{self.counter}"
        self.counter += 1
        self.run(
            self.root,
            self.giv,
            "ctl",
            "--control",
            self.root / "ctl",
            "ws_create",
            "name=" + name,
            "branch=" + name,
            "human=true",
        )
        return Native(
            self.root / "mount" / name,
            self.shim,
            name,
            initialize=False,
            restart=self.restart,
            prune_empty=True,
        )


class TraceFailure(AssertionError):
    def __init__(self, trace, error, result=None):
        self.trace = trace
        self.cause = str(error)
        self.output = (
            None
            if result is None
            else {
                "exit": result.returncode,
                "stdout": result.stdout.decode(errors="replace"),
                "stderr": result.stderr.decode(errors="replace"),
            }
        )
        super().__init__(self.cause)


def replay(trace, backend):
    state = State(prune_empty=backend.prune_empty)
    backend.compare(state)
    for step, action in enumerate(trace):
        result = None
        try:
            predictions = state.successors(action)
            accepted = backend.step(action)
            result = backend.last_result
            candidates = [s for s, ok in predictions if ok == accepted]
            assert candidates, ("acceptance", [ok for _, ok in predictions], accepted)
            observation = backend.observe()
            mismatch = None
            for candidate in candidates:
                try:
                    backend.compare(candidate, observation)
                except AssertionError as error:
                    mismatch = mismatch or error
                else:
                    # Select an independently predicted allowed outcome. No
                    # observed bytes/paths are copied into the expected state.
                    state = candidate
                    break
            else:
                raise mismatch
        except (AssertionError, OSError, subprocess.TimeoutExpired) as error:
            # Every earlier step was checked, hence this is the shortest failing
            # prefix of this trace, not a globally minimal failing subsequence.
            raise TraceFailure(trace[: step + 1], error, result) from error
    return state


def positive(raw):
    value = int(raw)
    if value <= 0:
        raise argparse.ArgumentTypeError("must be positive")
    return value


def read_trace(path):
    data = json.loads(path.read_text())
    if isinstance(data, dict):
        data = data["trace"]
    if not isinstance(data, list) or not data:
        raise ValueError("a nonempty action list is required")
    trace = []
    for entry in data:
        action = Action(
            entry["op"], tuple(entry.get("paths", ())), entry.get("text", "edit\n")
        )
        if action.op not in {
            "write",
            "symlink",
            "chmod",
            "unlink",
            "mkdir",
            "rmdir",
            "add",
            "update",
            "unstage",
            "commit",
            "restart",
        }:
            raise ValueError("unknown action")
        for name in action.paths:
            if (
                not name
                or Path(name).is_absolute()
                or any(p in ("..", ".git", ".giv", ".giv-ws") for p in Path(name).parts)
            ):
                raise ValueError("path must be inside the disposable workspace")
        if action.op in {"write", "symlink", "chmod", "unlink", "mkdir", "rmdir"} and (
            len(action.paths) != 1 or action.paths[0] == "."
        ):
            raise ValueError("file actions require one relative path")
        if action.op == "chmod" and action.text not in ("100644", "100755"):
            raise ValueError("chmod must select a Git regular-file mode")
        trace.append(action)
    return trace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", choices=("giv", "native"), default="giv")
    parser.add_argument("--git", default=shutil.which("git"))
    parser.add_argument("--depth", type=positive, default=2)
    parser.add_argument("--steps", type=positive, default=64)
    parser.add_argument("--seeds", type=int, nargs="+", default=[17, 31])
    parser.add_argument("--restart-every", type=positive, default=16)
    parser.add_argument("--replay", type=Path)
    parser.add_argument("--failure-file", type=Path)
    args = parser.parse_args()
    if not args.git:
        parser.error("Git is required")
    git = shutil.which(args.git)
    if not git:
        parser.error("Git executable was not found")
    args.git = str(Path(git).resolve())
    git_version = subprocess.check_output([args.git, "--version"], text=True).strip()
    if args.backend == "native":
        version = tuple(int(v) for v in git_version.split()[-1].split(".")[:2])
        if version < (2, 45):
            parser.error(
                "native cross-check needs Git 2.45+ (add -u pathspec contract)"
            )
    edges, states = enumerate_short(args.depth, args.backend == "giv")
    mutation = counterexample("deleted-pathspec", 4)
    with Path(__file__).open("rb") as source:
        source_sha256 = hashlib.file_digest(source, "sha256").hexdigest()
    binary_sha256 = None
    if args.backend == "giv":
        if not os.environ.get("GIV"):
            parser.error("set GIV to the candidate binary's absolute path")
        with Path(os.environ["GIV"]).open("rb") as binary:
            binary_sha256 = hashlib.file_digest(binary, "sha256").hexdigest()
    print(
        json.dumps(
            {
                "backend": args.backend,
                "git": git_version,
                "giv": os.environ.get("GIV"),
                "binary_sha256": binary_sha256,
                "source_sha256": source_sha256,
                "writeback": os.environ.get("GIV_WRITEBACK", "default"),
                "depth": args.depth,
                "steps": args.steps,
                "seeds": args.seeds,
                "model_states": states,
                "model_edges": len(edges),
                "mutant_shortest_trace": [asdict(a) for a in mutation],
            }
        ),
        flush=True,
    )
    cases = (
        [("replay", read_trace(args.replay))]
        if args.replay
        else [(name, trace + [Action("restart")]) for name, trace in CASES.items()]
        + [(f"edge-{i}", trace) for i, trace in enumerate(edges)]
    )
    if not args.replay:
        for seed in args.seeds:
            rng = random.Random(seed)
            trace = []
            for step in range(args.steps):
                trace.append(rng.choice(ALPHABET))
                if (step + 1) % args.restart_every == 0:
                    trace.append(Action("restart"))
            if trace[-1].op != "restart":
                trace.append(Action("restart"))
            cases.append((f"seed-{seed}", trace))
    start = time.monotonic()
    count = steps = restarts = 0
    with tempfile.TemporaryDirectory(prefix="giv-model-") as temp:
        root = Path(temp)
        session = GivSession(root, args.git) if args.backend == "giv" else None
        try:
            if session:
                session.start()
            for name, trace in cases:
                if session:
                    backend = session.create()
                else:
                    directory = root / f"case-{count}"
                    directory.mkdir()
                    backend = Native(directory, args.git)
                try:
                    replay(trace, backend)
                except TraceFailure as failure:
                    environment = {
                        key: os.environ[key]
                        for key in (
                            "GIV",
                            "GIV_WRITEBACK",
                            "GIT_EXEC_PATH",
                            "GIT_TEMPLATE_DIR",
                            "GIV_REAL_GIT",
                            "TMPDIR",
                        )
                        if key in os.environ
                    }
                    command = [
                        "env",
                        *(f"{key}={value}" for key, value in environment.items()),
                        "python3",
                        str(Path(__file__).resolve()),
                        "--backend",
                        args.backend,
                        "--git",
                        args.git,
                        "--replay",
                        "TRACE.json",
                    ]
                    record = {
                        "case": name,
                        "backend": args.backend,
                        "trace": [asdict(a) for a in failure.trace],
                        "cause": failure.cause,
                        "command_result": failure.output,
                        "git": args.git,
                        "git_version": git_version,
                        "environment": environment,
                        "source_sha256": source_sha256,
                        "binary_sha256": binary_sha256,
                        "restart_every": args.restart_every,
                        "replay": shlex.join(command),
                    }
                    print(json.dumps(record), flush=True)
                    if args.failure_file:
                        args.failure_file.write_text(
                            json.dumps(record, indent=2) + "\n"
                        )
                    raise
                count += 1
                steps += len(trace)
                print(
                    json.dumps({"case": name, "steps": len(trace), "passed": True}),
                    flush=True,
                )
            if session:
                restarts = session.restarts
        finally:
            if session:
                session.stop()
    assert count and steps
    print(
        json.dumps(
            {
                "passed_cases": count,
                "checked_steps": steps,
                "actual_restarts": restarts,
                "seconds": round(time.monotonic() - start, 3),
            }
        ),
        flush=True,
    )


if __name__ == "__main__":
    main()
