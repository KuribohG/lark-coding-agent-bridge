"""Live FUSE directory-recovery and open-handle lifecycle checks.

Run with GIV=/absolute/path/to/giv for each GIV_WRITEBACK setting. All state,
mounts and control sockets live in a disposable local directory.
"""

from contextlib import contextmanager
import errno
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time

from reliability import GIT, GIV, run


@contextmanager
def mounted(root):
    mount, ctl = root / "mount", root / "ctl"
    mount.mkdir(exist_ok=True)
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
        ]
    )
    try:
        deadline = time.monotonic() + 20
        while not (mount.is_mount() and ctl.is_socket()):
            assert daemon.poll() is None and time.monotonic() < deadline
            time.sleep(0.02)
        yield daemon, ctl, mount
    finally:
        if daemon.poll() is None:
            run(root, GIV, "ctl", "--control", ctl, "shutdown", check=False)
        try:
            daemon.wait(timeout=10)
        except subprocess.TimeoutExpired:
            daemon.kill()
            daemon.wait(timeout=10)
        run(root, "fusermount3", "-uz", mount, check=False)
        assert not mount.is_mount()


def setup(root):
    seed = root / "seed"
    run(root, GIT, "init", "-q", "-b", "main", seed)
    (seed / "ordinary").write_text("contents\n")
    run(seed, GIT, "add", "ordinary")
    run(seed, GIT, "commit", "-qm", "seed")
    run(
        root,
        GIV,
        "init",
        "--copy",
        "--from-git",
        seed,
        "--ref",
        "main",
        root / "repo",
    )
    (root / "git").symlink_to(GIV)


def workspace(root, ctl, mount, name):
    run(
        root,
        GIV,
        "ctl",
        "--control",
        ctl,
        "ws_create",
        "name=" + name,
        "base=main",
    )
    return mount / name


def initial_upper_loss(root, ctl, mount):
    w = workspace(root, ctl, mount, "initial-upper")
    marker = (w / ".giv-ws").read_bytes()
    upper = root / "state/ws/initial-upper/upper"
    assert upper.is_dir()
    upper.rmdir()
    # The first operation after startup must safely recreate an empty upper.
    run(w, GIV, "status")
    assert upper.is_dir()
    (w / "first").write_text("recreated\n")
    assert (upper / "first").read_text() == "recreated\n"
    assert (w / ".giv-ws").read_bytes() == marker


def directory_rebuild(root, ctl, mount):
    w = workspace(root, ctl, mount, "directories")
    upper = root / "state/ws/directories/upper"

    (w / "kept/deep").mkdir(parents=True)
    shutil.rmtree(upper / "kept")
    (w / "kept/deep/created").write_text("nested\n")
    assert (upper / "kept/deep/created").read_text() == "nested\n"

    # An upper-only directory tree whose leaf was never a file may be rebuilt.
    (w / "move/sub").mkdir(parents=True)
    shutil.rmtree(upper / "move")
    os.rename(w / "move", w / "moved")
    assert not (w / "move").exists()
    assert (upper / "moved/sub").is_dir()

    (w / "prune/sub").mkdir(parents=True)
    shutil.rmtree(upper / "prune")
    os.rmdir(w / "prune/sub")
    assert (upper / "prune").is_dir()
    assert not (upper / "prune/sub").exists()
    run(w, GIV, "status")


def lost_edits(root, ctl, mount):
    w = workspace(root, ctl, mount, "lost-edits")
    upper = root / "state/ws/lost-edits/upper"
    (w / "parent").mkdir()
    (w / "parent/edit").write_text("unsaved\n")
    shutil.rmtree(upper / "parent")

    status = run(w, GIV, "status", check=False)
    assert status.returncode and b"upper" in status.stderr, status

    try:
        (w / "parent/new").write_text("must not appear")
        raise AssertionError("recreated a directory containing a lost file")
    except OSError as error:
        assert error.errno == errno.EIO, error
    assert not (upper / "parent").exists()

    try:
        os.rename(w / "ordinary", w / "parent/edit")
        raise AssertionError("moved a lower file into a lost upper directory")
    except OSError as error:
        assert error.errno in (errno.ENOENT, errno.EIO), error
    assert (w / "ordinary").read_text() == "contents\n"

    before = run(w, root / "git", "rev-parse", "HEAD").stdout
    commit = run(w, GIV, "commit", "-m", "must fail", check=False)
    assert commit.returncode and b"upper" in commit.stderr, commit
    assert run(w, root / "git", "rev-parse", "HEAD").stdout == before


def open_handle_lost_parent(root, ctl, mount):
    w = workspace(root, ctl, mount, "open-sync")
    upper = root / "state/ws/open-sync/upper"
    (w / "parent").mkdir()
    (w / "parent/file").write_text("orig")
    fd = os.open(w / "parent/file", os.O_RDWR)
    try:
        assert os.pread(fd, 4, 0) == b"orig"
        shutil.rmtree(upper / "parent")
        write_error = None
        try:
            assert os.pwrite(fd, b"NEW!", 0) == 4
        except OSError as error:
            write_error = error
        sync_error = None
        try:
            os.fsync(fd)
        except OSError as error:
            sync_error = error
        if write_error is None:
            assert sync_error is not None and sync_error.errno in (
                errno.EIO,
                errno.ENOENT,
            ), sync_error
        else:
            assert write_error.errno == errno.EIO, write_error
    finally:
        try:
            os.close(fd)
        except OSError:
            pass
    assert not (upper / "parent").exists()

    w = workspace(root, ctl, mount, "open-close")
    upper = root / "state/ws/open-close/upper"
    (w / "parent").mkdir()
    (w / "parent/file").write_text("orig")
    fd = os.open(w / "parent/file", os.O_RDWR)
    assert os.pread(fd, 4, 0) == b"orig"
    shutil.rmtree(upper / "parent")
    write_error = None
    try:
        os.pwrite(fd, b"NEW!", 0)
    except OSError as error:
        write_error = error
    close_error = None
    try:
        os.close(fd)
    except OSError as error:
        close_error = error
    if write_error is None:
        assert close_error is not None and close_error.errno in (
            errno.EIO,
            errno.ENOENT,
        ), close_error
    else:
        assert write_error.errno == errno.EIO, write_error


def intentional_orphans(root, ctl, mount):
    w = workspace(root, ctl, mount, "orphan")
    (w / "unlinked").write_text("orig")
    fd = os.open(w / "unlinked", os.O_RDWR)
    assert os.pread(fd, 4, 0) == b"orig"
    os.unlink(w / "unlinked")
    assert os.pwrite(fd, b"ORPH", 0) == 4
    os.fsync(fd)
    assert os.pread(fd, 4, 0) == b"ORPH"
    os.close(fd)
    assert not (w / "unlinked").exists()

    (w / "source").write_text("orig")
    fd = os.open(w / "source", os.O_RDWR)
    assert os.pread(fd, 4, 0) == b"orig"
    os.rename(w / "source", w / "renamed")
    assert os.pwrite(fd, b"REN!", 0) == 4
    os.fsync(fd)
    os.close(fd)
    assert (w / "renamed").read_text() == "REN!"

    (w / "target").write_text("old!")
    (w / "replacement").write_text("new!")
    fd = os.open(w / "target", os.O_RDWR)
    assert os.pread(fd, 4, 0) == b"old!"
    os.rename(w / "replacement", w / "target")
    assert os.pwrite(fd, b"KEPT", 0) == 4
    os.fsync(fd)
    assert os.pread(fd, 4, 0) == b"KEPT"
    os.close(fd)
    assert (w / "target").read_text() == "new!"


def concurrent_handle(root, ctl, mount):
    w = workspace(root, ctl, mount, "concurrent")
    names = (w / "left", w / "right")
    names[0].write_bytes(b"a" * 65536)
    fd = os.open(names[0], os.O_RDWR)
    errors = []
    final = []
    start = threading.Event()

    def rename_loop():
        start.wait()
        try:
            src, dst = names
            for _ in range(24):
                os.rename(src, dst)
                src, dst = dst, src
            final.append(src)
        except OSError as error:
            errors.append(error)

    worker = threading.Thread(target=rename_loop)
    worker.start()
    try:
        start.set()
        expected = bytearray(b"a" * 65536)
        for i in range(24):
            chunk = bytes([ord("b") + i % 20]) * 1024
            assert os.pwrite(fd, chunk, i * 1024) == len(chunk)
            expected[i * 1024 : (i + 1) * 1024] = chunk
            if i % 6 == 5:
                os.fsync(fd)
        worker.join(timeout=20)
        assert not worker.is_alive()
        assert not errors, errors
        assert len(final) == 1
        os.fsync(fd)
    finally:
        os.close(fd)
    assert final[0].read_bytes() == expected


def restart_roundtrip(root, ctl, mount):
    w = workspace(root, ctl, mount, "restart")
    upper = root / "state/ws/restart/upper"
    (w / "dir").mkdir()
    shutil.rmtree(upper / "dir")
    (w / "dir/kept").write_text("before restart\n")
    with (w / "closed").open("w") as f:
        f.write("flushed close\n")
    return w.name


def main():
    with tempfile.TemporaryDirectory(prefix="giv-mount-lifecycle-") as scratch:
        root = Path(scratch)
        setup(root)
        with mounted(root) as (daemon, ctl, mount):
            initial_upper_loss(root, ctl, mount)
            directory_rebuild(root, ctl, mount)
            lost_edits(root, ctl, mount)
            open_handle_lost_parent(root, ctl, mount)
            intentional_orphans(root, ctl, mount)
            concurrent_handle(root, ctl, mount)
            restart_roundtrip(root, ctl, mount)
            # These cases intentionally destroyed data. Inventory recovery must
            # reject them, so retire them before testing an unrelated restart.
            for name in ("lost-edits", "open-sync", "open-close"):
                run(root, GIV, "ctl", "--control", ctl, "ws_remove", "name=" + name)
            # close() returned success for the last write. Kill only this
            # disposable daemon before unmounting to verify restart durability.
            daemon.kill()
            daemon.wait(timeout=10)
            run(root, "fusermount3", "-uz", mount, check=False)

        restart = root / "mount/restart"
        with mounted(root) as (_, ctl, mount):
            assert (restart / "dir/kept").read_text() == "before restart\n"
            assert (restart / "closed").read_text() == "flushed close\n"
            (restart / "after").write_text("writable again\n")
            run(restart, GIV, "status")
            assert (root / "state/ws/restart/upper/after").read_text() == (
                "writable again\n"
            )
    print(
        "mount lifecycle passed "
        f"(GIV_WRITEBACK={os.getenv('GIV_WRITEBACK', 'default')})"
    )


if __name__ == "__main__":
    main()
