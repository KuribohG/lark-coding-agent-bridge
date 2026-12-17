"""A copy-up cannot become authoritative before its bytes and mode are durable."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import ctypes
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

from namespace_contract import Barrier
from transactions import Repo, mounted, GIV

if not __debug__:
    raise RuntimeError("run without -O")


def directory(ws, parts, create=False):
    fd = os.open(ws, os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in parts:
            if create:
                os.mkdir(part, dir_fd=fd)
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY, dir_fd=fd)
            os.close(fd)
            fd = child
        return fd
    except BaseException:
        os.close(fd)
        raise


def read(fd, name):
    f = os.open(name, os.O_RDONLY, dir_fd=fd)
    try:
        return os.read(f, 100), os.fstat(f).st_mode & 0o777
    finally:
        os.close(f)


def rename(fd):
    libc = ctypes.CDLL(None, use_errno=True)
    rc = libc.renameat(fd, b"f", fd, b"moved")
    return rc, ctypes.get_errno()


def check(root, library, long_path, action):
    repo = Repo(root)
    parts = [str(n) + "d" * 248 for n in range(16)] if long_path else ["dir"]
    rel = "/".join(parts + ["f"])
    with mounted(root):
        ws = repo.create("w", "topic")
        fd = directory(ws, parts, True)
        try:
            f = os.open("f", os.O_CREAT | os.O_WRONLY, 0o755, dir_fd=fd)
            os.write(f, b"durable copied bytes\n")
            os.close(f)
        finally:
            os.close(fd)
        repo.git(ws, "add", rel)
        repo.git(ws, "commit", "-m", "lower data")
    barrier = Barrier(root, library, str(repo.state / "w/upper") + "/", "fsync", action)
    # /proc/fd readlink itself can exceed the kernel path limit. Match the
    # complete temporary file bytes, never an index/whiteout/directory fsync.
    barrier.env.update(GIV_BARRIER_SUFFIX="", GIV_BARRIER_REGULAR="1",
                       GIV_BARRIER_BYTES="durable copied bytes\n", GIV_BARRIER_ARM=str(root / "armed"))
    with mounted(root, barrier.env), ThreadPoolExecutor(1) as pool:
        fd = directory(repo.mount / "w", parts)
        try:
            (root / "armed").touch()
            future = pool.submit(rename, fd)
            try:
                barrier.wait(future)
            finally:
                barrier.release()
            assert future.result(timeout=15)[0] == -1
            if action == "eio":
                assert read(fd, "f") == (b"durable copied bytes\n", 0o755)
        finally:
            os.close(fd)
    with mounted(root):
        fd = directory(repo.mount / "w", parts)
        try:
            assert read(fd, "f") == (b"durable copied bytes\n", 0o755)
            assert not os.path.exists(f"/proc/self/fd/{fd}/moved")
            assert rename(fd)[0] == 0
            assert read(fd, "moved") == (b"durable copied bytes\n", 0o755)
        finally:
            os.close(fd)
    with mounted(root):
        fd = directory(repo.mount / "w", parts)
        try:
            assert read(fd, "moved") == (b"durable copied bytes\n", 0o755)
        finally:
            os.close(fd)
    return dict(long_path=long_path, relative_bytes=len(rel), action=action, fsync_hits=barrier.hits(), restarts=2)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact-dir", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="gc-") as scratch:
        root = Path(scratch)
        source = Path(__file__).with_name("syscall_barrier.c")
        library = root / "barrier.so"
        command = ["cc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(library), "-ldl"]
        subprocess.run(command, check=True)
        cases = []
        for long_path in (False, True):
            for action in ("eio", "crash"):
                directory_path = root / f"{long_path}-{action}"
                directory_path.mkdir()
                result = check(directory_path, library, long_path, action)
                cases.append(result)
                print(json.dumps(result), flush=True)
        record = dict(cases=cases, binary_sha256=hashlib.sha256(GIV.read_bytes()).hexdigest(), command=command,
                      source_sha256=hashlib.sha256(source.read_bytes()).hexdigest(),
                      library_sha256=hashlib.sha256(library.read_bytes()).hexdigest())
        if args.artifact_dir:
            args.artifact_dir.mkdir(parents=True, exist_ok=True)
            (args.artifact_dir / "copyup-durability.json").write_text(json.dumps(record, indent=2))
        print(json.dumps(record), flush=True)


if __name__ == "__main__":
    main()
