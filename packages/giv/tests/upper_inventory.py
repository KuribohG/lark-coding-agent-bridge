"""Detect lost persisted upper files after restart without replaying user unlink."""
from contextlib import ExitStack
import ctypes
import json
import os
from pathlib import Path
import struct
import tempfile

from index_fsync import inject_directory_fsync
from reliability import run
from transactions import Repo, mounted

if not __debug__:
    raise RuntimeError("run without -O")


def deleted_directory_fds(root):
    repo = Repo(root)
    libc = ctypes.CDLL(None, use_errno=True)
    with mounted(root):
        ws = repo.create("w", "topic")
        for parent in (root, ws):
            for action in ("rmdir", "overwrite"):
                path = parent / action
                path.mkdir(mode=0o751)
                fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
                try:
                    original = os.fstat(fd)
                    if action == "rmdir":
                        path.rmdir()
                        path.mkdir()
                    else:
                        replacement = parent / "replacement"
                        replacement.mkdir()
                        replacement.rename(path)
                    (path / "new").write_bytes(b"new")
                    # A cached fstat alone can hide ESTALE. Force FUSE_GETATTR
                    # with AT_EMPTY_PATH | AT_STATX_FORCE_SYNC and BASIC_STATS.
                    current = os.fstat(fd)
                    assert (current.st_ino, current.st_mode, current.st_nlink) == (
                        original.st_ino, original.st_mode, 0)
                    buf = ctypes.create_string_buffer(256)
                    rc = libc.statx(fd, b"", 0x1000 | 0x2000, 0x7ff, buf)
                    assert rc == 0, (path, ctypes.get_errno())
                    assert struct.unpack_from("=I", buf, 16)[0] == 0  # stx_nlink
                    assert struct.unpack_from("=H", buf, 28)[0] == original.st_mode
                    assert struct.unpack_from("=Q", buf, 32)[0] == original.st_ino
                    assert os.listdir(fd) == []
                    os.fsync(fd)
                    assert os.listdir(path) == ["new"]
                    assert path.stat().st_ino != original.st_ino
                finally:
                    os.close(fd)
    print("PASS native and FUSE deleted directory fstat, forced statx, readdir and fsync")


def lower_rename_fence(root, overwrite):
    repo = Repo(root)
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / "f").write_text("local edit")
        if overwrite:
            (ws / "after").write_text("old target")
    state = repo.state / "w"
    with mounted(root) as daemon:
        def rename():
            try:
                (ws / "f").rename(ws / "after")
            except OSError as error:
                return error
            raise AssertionError("unconfirmed rename returned success")

        with ExitStack() as files:
            if overwrite:
                source = files.enter_context((ws / "f").open("rb"))
                target = files.enter_context((ws / "after").open("rb"))
            error, command, trace, hits = inject_directory_fsync(
                daemon, state / "upper", rename, root / "lower.strace")
            print(json.dumps({"lower_rename": command, "hits": hits}), trace, flush=True)
            assert error.errno == 5 and hits >= 1, error
            assert (state / "upper/after").read_text() == "local edit"
            assert not (state / "upper/f").exists()
            assert json.loads((state / "upper-inventory.jsonl").read_bytes().splitlines()[-1])["op"] == "moving"
            if overwrite:
                assert source.read() == b"local edit" and target.read() == b"old target"
    for attempt in range(2):
        with mounted(root):
            names = sorted(os.listdir(ws))
            assert names == ["after"], (attempt, names)
            assert not (ws / "f").exists()
            assert (ws / "after").read_text() == "local edit"
            assert (state / "white.log").read_bytes() == b"f\n"
    print(f"PASS lower-backed rename overwrite={overwrite} and two restarts after directory EIO")


def repeated_rename_fence(root):
    root.mkdir()
    repo = Repo(root)
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / "before").write_text("keep through recovery")
    source, target = "before", "after"
    for attempt in range(2):
        with mounted(root) as daemon:
            def rename():
                try:
                    (ws / source).rename(ws / target)
                except OSError as error:
                    return error
                raise AssertionError("unconfirmed rename returned success")
            error, command, trace, hits = inject_directory_fsync(
                daemon, repo.state / "w/upper", rename, root / f"rename-{attempt}.strace")
            assert error.errno == 5, error
            assert hits >= 1
            assert (repo.state / "w/upper" / target).read_text() == "keep through recovery"
            blocked = run(ws, repo.shim, "add", target, check=False)
            assert blocked.returncode and b"restart givd" in blocked.stderr, blocked
            print(json.dumps({"attempt": attempt + 1, "injected": hits, "command": command}), flush=True)
            print(trace, flush=True)
        with mounted(root):
            assert (ws / target).read_text() == "keep through recovery"
            assert not (ws / source).exists()
        source, target = target, source
    with mounted(root):
        repo.git(ws, "add", source)
        repo.git(ws, "commit", "-m", "after repeated rename recovery")


def main():
    for overwrite in (False, True):
        with tempfile.TemporaryDirectory(prefix="gil-") as directory:
            lower_rename_fence(Path(directory), overwrite)
    with tempfile.TemporaryDirectory(prefix="gid-") as directory:
        deleted_directory_fds(Path(directory))
    with tempfile.TemporaryDirectory(prefix="gi-") as directory:
        root = Path(directory)
        repo = Repo(root)
        with mounted(root):
            ws = repo.create("w", "topic")
            (ws / "parent").mkdir()
            (ws / "parent/edit").write_text("uncommitted\n")
            with (ws / "parent/edit").open("rb") as file:
                os.fsync(file.fileno())
            (ws / "link").symlink_to("parent/edit")
        state = repo.state / "w"
        journal = state / "upper-inventory.jsonl"
        before = journal.read_bytes()
        (state / "upper/parent").rename(root / "saved-parent")
        repo.reject_start(b"lost persistent upper file")
        assert journal.read_bytes() == before
        (root / "saved-parent").rename(state / "upper/parent")
        with mounted(root):
            assert (ws / "parent/edit").read_text() == "uncommitted\n"
            assert (ws / "link").is_symlink()
            (ws / "parent").rename(ws / "moved")
        with mounted(root):
            assert (ws / "moved/edit").read_text() == "uncommitted\n"
            (ws / "moved/edit").unlink()
            (ws / "link").unlink()
        with mounted(root):
            assert not (ws / "moved/edit").exists()
            (ws / "moved/next").write_text("new generation")
            repo.git(ws, "add", "moved/next")
            repo.git(ws, "commit", "-m", "new generation")
            # Post-commit contents can be represented only by the lower tree.
            assert repo.git(ws, "show", "HEAD:moved/next") == b"new generation"
        with mounted(root):
            assert (ws / "moved/next").read_text() == "new generation"
            (ws / "f").write_text("legacy edit")
        # One-way upgrade from an old workspace that has no inventory.
        meta_path = state / "meta.json"
        meta = json.loads(meta_path.read_text())
        meta.pop("upper_inventory")
        meta_path.write_text(json.dumps(meta))
        journal.unlink()
        with mounted(root):
            assert (ws / "f").read_text() == "legacy edit"
        assert json.loads(meta_path.read_text())["upper_inventory"] is True
        original = journal.read_bytes()
        journal.write_bytes(original + b'{"op":"tra')
        with mounted(root):
            assert (ws / "f").read_text() == "legacy edit"
        assert journal.read_bytes().endswith(b"\n")
        original = journal.read_bytes()
        journal.write_bytes(original + b'invalid-complete-record\n')
        repo.reject_start(b"invalid upper inventory")
        assert journal.read_bytes() == original + b'invalid-complete-record\n'
        journal.write_bytes(original)
        journal.rename(root / "saved-inventory")
        repo.reject_start(b"cannot read upper inventory")
        (root / "saved-inventory").rename(journal)
        (state / "upper/f").rename(root / "saved-edit")
        repo.reject_start(b"lost persistent upper file")
        (root / "saved-edit").rename(state / "upper/f")
        with mounted(root):
            assert (ws / "f").read_text() == "legacy edit"
            repo.git(ws, "add", "f")
            repo.git(ws, "commit", "-m", "after repair")
    with tempfile.TemporaryDirectory(prefix="gir-") as directory:
        repeated_rename_fence(Path(directory) / "case")
    print("PASS lost-parent, rename/unlink, commit cleanup, legacy upgrade, torn/corrupt/missing inventory and resumed write")


if __name__ == "__main__":
    main()
