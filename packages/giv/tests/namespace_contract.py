"""Deterministic branch-attachment and clean/open-fd regressions on real FUSE.

No sleeps decide correctness: exact syscall barriers establish the interleaving,
every cut must hit once, and each child has a bounded lifetime.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor, TimeoutError
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from reliability import GIT, GIV, run
from transactions import Repo, mounted

if not __debug__:
    raise RuntimeError("run without -O")


class Barrier:
    def __init__(self, root, library, target, kind="rename", action="hold"):
        self.root = root / "barrier"
        self.root.mkdir()
        self.env = dict(os.environ, LD_PRELOAD=str(library),
                        GIV_BARRIER_DIR=str(self.root), GIV_BARRIER_TARGET=str(target),
                        GIV_BARRIER_KIND=kind, GIV_BARRIER_ACTION=action)

    def wait(self, future):
        deadline = time.monotonic() + 10
        while not (self.root / "hit").exists():
            assert not future.done(), future.result() if future.done() else None
            assert time.monotonic() < deadline, "fault not hit"
            time.sleep(.01)

    def release(self):
        (self.root / "release").touch()

    def hits(self):
        count = (self.root / "hit").read_text().count("hit\n")
        assert count == 1, count
        return count


def attachment(root, library, operation):
    repo = Repo(root)
    with mounted(root):
        src = repo.create("source", "main")
        repo.rpc("ref_create", "name=refs/heads/topic", "rev=main")
    target = repo.state / ("source/pending.json" if operation == "switch" else "new/meta.json")
    if operation in ("create", "clone"):
        target = root / "state/.giv-scratch-v1"
    barrier = Barrier(root, library, target)
    if operation in ("create", "clone"):
        barrier.env["GIV_BARRIER_SUFFIX"] = "/meta.json"
    with mounted(root, barrier.env), ThreadPoolExecutor(2) as pool:
        if operation == "create":
            command = (*repo.ctl, "ws_create", "name=new", "branch=topic", "human=true")
            cwd = root
        elif operation == "clone":
            command = (*repo.ctl, "ws_clone", "src=source", "name=new", "branch=topic")
            cwd = root
        else:
            command = (repo.shim, "switch", "topic")
            cwd = src
        request = pool.submit(run, cwd, *command, check=False)
        try:
            barrier.wait(request)
            deletion = pool.submit(run, root, *repo.ctl, "ref_del", "name=refs/heads/topic", check=False)
            try:
                result = deletion.result(timeout=.2)
            except TimeoutError:
                pass
            else:
                assert result.returncode, "deletion passed while attachment was paused"
        finally:
            barrier.release()
        assert request.result(timeout=15).returncode == 0
        rejected = deletion.result(timeout=15)
        assert rejected.returncode and b"used by workspace" in rejected.stderr, rejected
        assert "refs/heads/topic" in repo.rpc("refs")["refs"]
        ws = src if operation == "switch" else repo.mount / "new"
        assert repo.git(ws, "symbolic-ref", "HEAD") == b"refs/heads/topic"
        before = (repo.state / ws.name / "meta.json").read_bytes()
        missing = run(root, *repo.ctl, "ws_sync", "name=" + ws.name,
                      "target=main", "target_ref=missing", check=False)
        assert missing.returncode and b"missing branch" in missing.stderr, missing
        assert (repo.state / ws.name / "meta.json").read_bytes() == before
    with mounted(root):
        (ws / "after").write_text("writable")
        repo.git(ws, "add", "after")
        repo.git(ws, "commit", "-m", "after restart")
    return {"operation": operation, "barrier_hits": barrier.hits()}


def open_after_clean(root):
    repo = Repo(root)
    with mounted(root):
        ws = repo.create("w", "topic")
        for cwd, executable in ((root / "seed", GIT), (ws, repo.shim)):
            path = cwd / "junk"
            path.write_bytes(b"old!")
            fd = os.open(path, os.O_RDWR)
            try:
                run(cwd, executable, "clean", "-f")
                assert not path.exists()
                assert os.pread(fd, 4, 0) == b"old!"
                assert os.pwrite(fd, b"kept", 0) == 4
                os.fsync(fd)
                assert os.pread(fd, 4, 0) == b"kept"
                path.write_bytes(b"new!")
                assert os.pread(fd, 4, 0) == b"kept"
                assert path.read_bytes() == b"new!"
            finally:
                os.close(fd)
    return {"operation": "clean-open-fd-native-parity", "checked": 2}


def clean_cut(root, library, action):
    repo = Repo(root)
    barrier = Barrier(root, library, repo.state / "w/upper/c", "rename-source", action)
    with mounted(root, barrier.env), ThreadPoolExecutor(2) as pool:
        ws = repo.create("w", "topic")
        (ws / "f").write_text("staged")
        repo.git(ws, "add", "f")
        before = repo.git(ws, "ls-files", "-s")
        head = repo.git(ws, "rev-parse", "HEAD")
        for name in "abcd":
            (ws / name).write_text(name)
        # Populate inode records so clean preserves the same open-file contract
        # as ordinary unlink. The fault targets exactly the third name.
        fds = [os.open(ws / name, os.O_RDONLY) for name in "abcd"]
        request = pool.submit(run, ws, repo.shim, "clean", "-f", check=False)
        try:
            barrier.wait(request)
            # A FUSE writer cannot enter the selected namespace while clean
            # owns the workspace gate. It must survive after the gate is released.
            writer = pool.submit((ws / "fresh").write_text, "later") if action == "eio" else None
        finally:
            barrier.release()
        assert request.result(timeout=15).returncode != 0
        for fd in fds:
            try:
                os.close(fd)
            except OSError:
                assert action == "crash"
        if writer:
            assert writer.result(timeout=15) == 5
            assert not (ws / "a").exists() and not (ws / "b").exists()
            assert (ws / "c").read_text() == "c" and (ws / "d").read_text() == "d"
            assert (ws / "fresh").read_text() == "later"
    with mounted(root):
        assert repo.git(ws, "ls-files", "-s") == before
        assert repo.git(ws, "rev-parse", "HEAD") == head
        assert not (repo.state / "w/pending.json").exists()
        assert not (ws / "a").exists() and not (ws / "b").exists()
        assert (ws / "c").read_text() == "c" and (ws / "d").read_text() == "d"
        (ws / "a").write_text("new data")
    with mounted(root):
        assert (ws / "a").read_text() == "new data"
        repo.git(ws, "clean", "-f")
        assert not (ws / "a").exists() and not (ws / "c").exists()
        assert repo.git(ws, "ls-files", "-s") == before
    return {"operation": "clean-" + action, "barrier_hits": barrier.hits()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact-dir", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="gn-") as directory:
        root = Path(directory)
        library = root / "barrier.so"
        source = Path(__file__).with_name("syscall_barrier.c")
        command = ["cc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror",
                   "-o", str(library), str(source), "-ldl"]
        subprocess.run(command, check=True)
        results = []
        cases = [(name, lambda r, name=name: attachment(r, library, name)) for name in ("create", "switch", "clone")]
        cases += [("open", open_after_clean)]
        cases += [(name, lambda r, name=name: clean_cut(r, library, name)) for name in ("eio", "crash")]
        for name, case in cases:
            directory = root / name
            directory.mkdir()
            result = case(directory)
            results.append(result)
            print(json.dumps(result), flush=True)
        record = {"command": command, "source_sha256": hashlib.sha256(source.read_bytes()).hexdigest(),
                  "library_sha256": hashlib.sha256(library.read_bytes()).hexdigest(), "cases": results,
                  "binary_sha256": hashlib.sha256(GIV.read_bytes()).hexdigest()}
        if args.artifact_dir:
            args.artifact_dir.mkdir(parents=True, exist_ok=True)
            (args.artifact_dir / "namespace.json").write_text(json.dumps(record, indent=2))
        print(json.dumps(record), flush=True)


if __name__ == "__main__":
    main()
