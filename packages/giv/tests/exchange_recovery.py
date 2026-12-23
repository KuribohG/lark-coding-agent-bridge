"""Exercise the journaled exchange fallback and repeated recovery failures."""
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
from transactions import Repo, mounted, run, GIV

if not __debug__:
    raise RuntimeError("run without -O")


def exchange(a, b):
    libc = ctypes.CDLL(None, use_errno=True)
    rc = libc.renameat2(-100, os.fsencode(a), -100, os.fsencode(b), 2)
    return rc, ctypes.get_errno()


def seed(root, kind):
    repo = Repo(root)
    with mounted(root):
        ws = repo.create("w", "topic")
        if kind == "directories":
            for name in ("a", "b"):
                (ws / name).mkdir()
                (ws / name / "file").write_text(name)
        elif kind == "symlink":
            (ws / "a").symlink_to("source-link")
            (ws / "b").write_text("b")
        else:
            (ws / "a").write_text("a")
            (ws / "a").chmod(0o755)
            (ws / "b").write_text("b")
        (ws / "unrelated").write_text("keep")
    return repo


def verify(ws, kind, swapped):
    a, b = ("b", "a") if swapped else ("a", "b")
    if kind == "directories":
        assert (ws / a / "file").read_text() == "a"
        assert (ws / b / "file").read_text() == "b"
    elif kind == "symlink":
        assert os.readlink(ws / a) == "source-link"
        assert (ws / b).read_text() == "b"
    else:
        assert (ws / a).read_text() == "a"
        assert (ws / a).stat().st_mode & 0o111
        assert (ws / b).read_text() == "b"
    assert (ws / "unrelated").read_text() == "keep"


def cut_case(root, library, cut, action):
    repo = seed(root, "files")
    state = repo.state / "w"
    target, syscall = {"journal": (state / "exchange.json", "rename"),
                       "first": (state / "exchange-data", "rename"),
                       "second": (state / "upper/a", "rename"),
                       "third": (state / "upper/b", "rename"),
                       "retire": (state / "exchange.json", "unlink"),
                       "sync1": (state / "upper", "fsync"),
                       "sync2": (state / "upper", "fsync"),
                       "sync3": (state / "upper", "fsync")}[cut]
    barrier = Barrier(root, library, target, syscall, action)
    barrier.env["GIV_BARRIER_NO_EXCHANGE"] = "1"
    if cut.startswith("sync"):
        barrier.env["GIV_BARRIER_ARM"] = str(root / "armed")
        barrier.env["GIV_BARRIER_SKIP"] = str(2 * int(cut[-1]))
    with mounted(root, barrier.env), ThreadPoolExecutor(1) as pool:
        ws = repo.mount / "w"
        (root / "armed").touch()
        future = pool.submit(exchange, ws / "a", ws / "b")
        try:
            barrier.wait(future)
        finally:
            barrier.release()
        assert future.result(timeout=15)[0] == -1
        if action == "eio":
            rejected = run(ws, repo.shim, "add", "a", check=False)
            assert rejected.returncode, rejected
    observed = tuple(path.read_text() if path.exists() else None
                     for path in (state / "upper/a", state / "upper/b", state / "exchange-data"))
    expected = {"journal": ("a", "b", None), "first": ("a", "b", None),
                "second": (None, "b", "a"), "sync1": (None, "b", "a"),
                "third": ("b", None, "a"), "sync2": ("b", None, "a"),
                "retire": ("b", "a", None), "sync3": ("b", "a", None)}[cut]
    assert observed == expected, (cut, observed, expected)
    hits = [barrier.hits()]
    if cut != "journal":
        # Recover twice under the same failure. A durable journal may never be
        # dropped merely because a previous recovery changed one of the names.
        for attempt in range(2):
            retry = root / f"retry-{attempt}"
            retry.mkdir()
            fault = Barrier(retry, library, target, syscall, "eio")
            fault.release()
            failed = subprocess.run([GIV, "daemon", "--repo", root / "repo", "--state", root / "state",
                                     "--control", root / "ctl", repo.mount], env=fault.env, cwd=root,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=15)
            assert failed.returncode, failed
            hits.append(fault.hits())
            assert (state / "exchange.json").is_file()
    for attempt in range(2):
        with mounted(root):
            ws = repo.mount / "w"
            verify(ws, "files", cut != "journal")
            (ws / f"after-{attempt}").write_text("writable")
            repo.git(ws, "add", f"after-{attempt}")
            repo.git(ws, "commit", "-m", "restart")
        assert not (state / "exchange-data").exists()
        assert not (state / "exchange.json").exists()
    return dict(cut=cut, action=action, hits=hits, successful_restarts=2)


def lower_exchange_cut(root, library, after):
    repo = Repo(root)
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / "f").write_bytes(b"edit")
        (ws / "b").write_bytes(b"target")
    state = repo.state / "w"
    # Both names survive either layout. Stop before the exchange or after it
    # has reached the backing tree but before its parent sync completes.
    target = state / ("upper" if after else "upper/b")
    fault = Barrier(root, library, target, "fsync" if after else "rename", "crash")
    fault.env["GIV_BARRIER_ARM"] = str(root / "armed")
    with mounted(root, fault.env), ThreadPoolExecutor(1) as pool:
        (root / "armed").touch()
        future = pool.submit(exchange, ws / "f", ws / "b")
        try:
            fault.wait(future)
        finally:
            fault.release()
        assert future.result(timeout=15)[0] == -1
    assert fault.hits() == 1
    journal = state / "upper-inventory.jsonl"
    original = journal.read_bytes()
    assert json.loads(original.splitlines()[-1])["op"] == "moving"
    log = state / "white.log"
    assert log.read_bytes() == b"f\n"
    if after:
        # The append had not been synced. Simulate loss of the final record.
        log.write_bytes(b"")
    retry = root / "retry"
    retry.mkdir()
    failure = Barrier(retry, library, log, "rename", "eio")
    failure.release()
    failed = subprocess.run([GIV, "daemon", "--repo", root / "repo", "--state", root / "state",
                             "--control", root / "ctl", repo.mount], env=failure.env, cwd=root,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=15)
    assert failed.returncode and failure.hits() == 1, failed
    assert journal.read_bytes() == original
    for _ in range(2):
        with mounted(root):
            assert (ws / "f").read_bytes() == (b"target" if after else b"edit")
            assert (ws / "b").read_bytes() == (b"edit" if after else b"target")
            assert log.read_bytes() == (b"f\n" if after else b"")
    return dict(case="lower-exchange", after=after, failed_recovery=1, successful_restarts=2)


def corrupt_case(root, library):
    repo = seed(root, "files")
    state = repo.state / "w"
    barrier = Barrier(root, library, state / "upper/a", "rename", "crash")
    barrier.env["GIV_BARRIER_NO_EXCHANGE"] = "1"
    with mounted(root, barrier.env), ThreadPoolExecutor(1) as pool:
        future = pool.submit(exchange, repo.mount / "w/a", repo.mount / "w/b")
        try:
            barrier.wait(future)
        finally:
            barrier.release()
        assert future.result(timeout=15)[0] == -1
    journal = state / "exchange.json"
    original = journal.read_bytes()
    saved = root / "saved-inode"
    (state / "exchange-data").rename(saved)
    repo.reject_start(b"exchange data differs from journal")
    assert journal.read_bytes() == original and saved.read_text() == "a"
    saved.rename(state / "exchange-data")
    invalid = json.loads(original)
    invalid["from"] = list(b"../unrelated")
    journal.write_text(json.dumps(invalid))
    repo.reject_start(b"invalid exchange journal")
    assert (state / "exchange-data").read_text() == "a"
    assert (state / "upper/b").read_text() == "b"
    journal.write_bytes(original)
    with mounted(root):
        verify(repo.mount / "w", "files", True)
    return dict(case="missing-data-and-invalid-journal", hits=barrier.hits(), recovery=True)


def ordinary(root, library, kind):
    repo = seed(root, kind)
    counter = root / "fallback-hits"
    env = dict(os.environ, LD_PRELOAD=str(library), GIV_BARRIER_NO_EXCHANGE="1", GIV_NO_EXCHANGE_HITS=str(counter))
    with mounted(root, env):
        ws = repo.mount / "w"
        fds = [os.open(ws / name, os.O_RDWR) for name in ("a", "b")] if kind == "files" else []
        try:
            assert exchange(ws / "a", ws / "b")[0] == 0
            verify(ws, kind, True)
            if fds:
                assert [os.pread(fd, 1, 0) for fd in fds] == [b"a", b"b"]
                os.pwrite(fds[0], b"A", 0)
                os.fsync(fds[0])
                assert (ws / "b").read_bytes() == b"A"
                os.pwrite(fds[0], b"a", 0)
                os.fsync(fds[0])
        finally:
            for fd in fds:
                os.close(fd)
    with mounted(root):
        verify(repo.mount / "w", kind, True)
    assert counter.read_text() == "hit\n"
    return dict(kind=kind, fallback_hits=1, restart=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact-dir", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="ge-") as directory:
        root = Path(directory)
        library = root / "barrier.so"
        source = Path(__file__).with_name("syscall_barrier.c")
        command = ["cc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(library), "-ldl"]
        subprocess.run(command, check=True)
        results = []
        for cut in ("journal", "first", "second", "third", "retire", "sync1", "sync2", "sync3"):
            for action in ("crash", "eio"):
                case = root / f"{cut}-{action}"
                case.mkdir()
                result = cut_case(case, library, cut, action)
                results.append(result)
                print(json.dumps(result), flush=True)
        for after in (False, True):
            case = root / f"lower-{after}"
            case.mkdir()
            result = lower_exchange_cut(case, library, after)
            results.append(result)
            print(json.dumps(result), flush=True)
        case = root / "corrupt"
        case.mkdir()
        results.append(corrupt_case(case, library))
        for kind in ("files", "directories", "symlink"):
            case = root / kind
            case.mkdir()
            result = ordinary(case, library, kind)
            results.append(result)
            print(json.dumps(result), flush=True)
        record = dict(cases=results, binary_sha256=hashlib.sha256(GIV.read_bytes()).hexdigest(), command=command,
                      source_sha256=hashlib.sha256(source.read_bytes()).hexdigest(),
                      library_sha256=hashlib.sha256(library.read_bytes()).hexdigest())
        if args.artifact_dir:
            args.artifact_dir.mkdir(parents=True, exist_ok=True)
            (args.artifact_dir / "exchange-recovery.json").write_text(json.dumps(record, indent=2))
        print(json.dumps(record), flush=True)


if __name__ == "__main__":
    main()
