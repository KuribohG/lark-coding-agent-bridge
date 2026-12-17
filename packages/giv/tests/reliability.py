"""Real Linux FUSE regression tests. Run with GIV=/absolute/path/to/giv."""

import concurrent.futures
import errno
import json
import os
from pathlib import Path
import random
import select
import shutil
import subprocess
import tempfile
import time

import stage_parity
import transition_checks

if not __debug__:
    raise RuntimeError("run without -O so assertions are enabled")

GIV = Path(os.environ["GIV"]).resolve(strict=True)
GIT = shutil.which("git")
os.environ.update(
    GIV_REAL_GIT=GIT,
    GIT_CONFIG_GLOBAL=os.devnull,
    GIT_CONFIG_NOSYSTEM="1",
    GIT_AUTHOR_NAME="QA",
    GIT_COMMITTER_NAME="QA",
    GIT_AUTHOR_EMAIL="qa@example.org",
    GIT_COMMITTER_EMAIL="qa@example.org",
    LC_ALL="C",
    GIT_PAGER="cat",
)


def run(cwd, *cmd, data=None, check=True):
    result = subprocess.run(cmd, cwd=cwd, input=data, capture_output=True, timeout=30)
    if check and result.returncode:
        raise AssertionError((cmd, result.returncode, result.stderr[:500]))
    return result


def share_history(root, seed, shim, local, clash):
    # Two independent stores, daemons, mounts and metadata journals.
    hub, peer, mount = root / "hub", root / "peer", root / "m2"
    mount.mkdir()
    for repo in hub, peer:
        run(root, GIV, "init", "--from-git", seed, "--ref", "main", "--copy", repo)
    control = root / "ctl2"
    ctl = (GIV, "ctl", "--control", control)
    opts = ("--store", hub, "--branch", "main")
    push = (GIV, "share", "push", *opts)
    pull = (GIV, "share", "pull", *opts)
    with subprocess.Popen(
        [
            GIV,
            "daemon",
            "--repo",
            peer,
            "--state",
            root / "state2",
            "--control",
            control,
            "--threads",
            "4",
            mount,
        ]
    ) as daemon:
        try:
            deadline = time.monotonic() + 15
            while not (mount.is_mount() and control.is_socket()):
                assert daemon.poll() is None and time.monotonic() < deadline
                time.sleep(0.02)
            run(
                root,
                *ctl,
                "ws_create",
                "name=node2",
                "base=main",
                "branch=node2",
                "human=true",
            )
            node = mount / "node2"
            for w, name in [(local, "first"), (node, "second"), (clash, "second")]:
                (w / name).write_text(w.name)
                run(w, shim, "add", name)
                run(w, GIV, "commit", "-m", name)
            assert run(
                local,
                GIV,
                "share",
                "push",
                "--store",
                peer,
                "--branch",
                "main",
                check=False,
            ).returncode
            with concurrent.futures.ThreadPoolExecutor(2) as pool:
                results = list(
                    pool.map(lambda w: run(w, *push, "--auto-merge"), [node, local])
                )
            assert sum(json.loads(r.stdout)["merged"] for r in results) == 1
            assert run(clash, *push, check=False).returncode
            assert run(clash, *push, "--auto-merge", check=False).returncode
            for w in node, local:
                retry = json.loads(run(w, *push, "--auto-merge").stdout)
                assert not retry["updated"] and not retry["objects_copied"]
                old = run(w, shim, "rev-parse", "HEAD").stdout
                tip = json.loads(run(w, *pull).stdout)
                assert tip["tip"] == retry["tip"]
                assert run(w, shim, "rev-parse", "HEAD").stdout == old
                run(w, shim, "merge", "--ff-only", tip["ref"])
                assert (w / "first").read_text() == local.name
                assert (w / "second").read_text() == node.name
            dest = root / "export"
            run(root, GIT, "init", "-q", "-b", "main", "--bare", dest)
            run(
                root,
                GIV,
                "export-git",
                "--repo",
                hub,
                "--to-git",
                dest,
                "--ref",
                "refs/heads/main",
            )
            run(dest, GIT, "fsck", "--full")
            assert (
                run(dest, GIT, "rev-parse", "main").stdout.strip().decode()
                == tip["tip"]
            )
            assert (
                len(run(dest, GIT, "show", "-s", "--format=%P", "main").stdout.split())
                == 2
            )

            data = bytearray(random.Random(17).randbytes(5 << 20))
            path = local / "large"
            path.write_bytes(data)
            run(local, GIV, "commit", "-m", "large", "large")
            run(local, *push)
            run(node, *pull)

            def written():
                return json.loads(run(root, *ctl, "stat").stdout)["store"][
                    "written_bytes"
                ]

            before = written()
            patch = random.Random(29).randbytes(4096)
            data[65400:69496] = patch
            with path.open("r+b", buffering=0) as f:
                assert os.pwrite(f.fileno(), patch, 65400) == len(patch)
            run(local, shim, "add", "large")
            run(local, GIV, "commit", "-m", "small overwrite")
            run(local, *push)
            run(node, *pull)
            assert 0 < written() - before < 65536
            run(node, shim, "merge", "--ff-only", tip["ref"])
            with (node / "large").open("rb", buffering=0) as f:
                assert os.pread(f.fileno(), 4900, 65200) == data[65200:70100]
            expected = run(seed, GIT, "hash-object", "--stdin", data=data).stdout
            assert run(node, shim, "rev-parse", "HEAD:large").stdout == expected
            run(
                root,
                GIV,
                "export-git",
                "--repo",
                hub,
                "--to-git",
                dest,
                "--ref",
                "refs/heads/main",
            )
            run(dest, GIT, "fsck", "--full")
            assert run(dest, GIT, "show", "main:large").stdout == data
        finally:
            if daemon.poll() is None:
                run(root, *ctl, "shutdown", check=False)
            try:
                daemon.wait(timeout=10)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
            # is_mount() can return false for a disconnected FUSE endpoint.
            run(root, "fusermount3", "-uz", mount, check=False)


def restore_parity(root, seed, shim, ws):
    # Compare file bytes, index modes and blob IDs independently. Status alone
    # cannot distinguish a lost staged edit from a successful worktree restore.
    def outcome(w, exe, args):
        def git(*cmd):
            run(w, exe, *cmd)

        (w / "ordinary").write_text("second")
        (w / "more").write_text("more")
        (w / "old").unlink()
        git("add", "-A")
        git("commit", "-m", "second")
        (w / "ordinary").write_text("staged")
        (w / "new").write_text("added")
        (w / "drop/a").unlink()
        git("add", "-A")
        (w / "ordinary").write_text("edited")
        (w / "private").write_text("only copy")
        (w / "new").write_text("after")
        (w / "src/main.c").write_text("changed")
        (w / "drop/a").write_text("replacement")
        code = run(w, exe, *args, check=False).returncode
        paths = ("ordinary", "new", "private", "more", "old", "drop/a", "src/main.c")
        contents = [(w / p).read_bytes() if (w / p).exists() else None for p in paths]
        index = run(w, exe, "ls-files", "-s").stdout.splitlines()
        return bool(code), contents, sorted(index)

    for i, args in enumerate((
        ("restore", "."),
        ("checkout", "--", "."),
        ("restore", "private"),
        ("restore", "ordinary", "absent"),
        ("restore", "--source=HEAD", "ordinary"),
        ("restore", "--staged", "ordinary"),
        ("restore", "-SW", "."),
        ("restore", "--staged", "--source=HEAD", "."),
        ("restore", "--source=HEAD", "new"),
        ("restore", "--source=HEAD", "."),
        ("restore", "--source=HEAD^", "."),
        ("restore", "--source=HEAD^", "--staged", "."),
        ("checkout", "HEAD^", "--", "ordinary"),
        ("checkout", "HEAD^", "--", "."),
        ("restore", "--source=HEAD^", "-SW", "."),
        ("restore", "--", "*", "missing"),
        ("restore", "--", "*.c"),
        ("restore", "--", "ordinary", ":!ordinary"),
        ("reset", "HEAD^", "--", "ordinary"),
    )):
        name = f"restore-{i}"
        repo = root / name
        run(root, GIT, "clone", "-q", seed, repo)
        expected = outcome(repo, GIT, args)
        actual = outcome(ws(name, "human=true", f"branch={name}"), shim, args)
        assert actual == expected, (args, actual, expected)


def exercise(root, mount, control, shim, seed):
    def ws(name, *opts):
        run(
            root,
            GIV,
            "ctl",
            "--control",
            control,
            "ws_create",
            f"name={name}",
            "base=main",
            *opts,
        )
        return mount / name

    def git(w, *args):
        return run(w, shim, *args).stdout

    def commit(w, message="test"):
        run(w, GIV, "commit", "-m", message)

    def rejected(w, *cmd):
        result = run(w, *cmd, check=False)
        assert result.returncode, (cmd, result)

    ctl = (GIV, "ctl", "--control", control)
    # FUSE may still serve cached parents after the backing directory is gone.
    repaired = ws("lost-upper")
    upper = root / "state/ws/lost-upper/upper"
    marker = (repaired / ".giv-ws").read_bytes()
    # A name ending in the same suffix as a deleted /proc/self/fd link
    # must not be mistaken for a removed directory, even after repeated reads.
    moved = upper.with_name("upper (deleted)")
    upper.rename(moved)
    try:
        rejected(repaired, GIV, "status")
        rejected(repaired, GIV, "status")
        assert not upper.exists()
        upper.symlink_to(moved, target_is_directory=True)
        rejected(repaired, GIV, "status")
        upper.unlink()
        upper.mkdir()
        rejected(repaired, GIV, "status")
        upper.rmdir()
    finally:
        moved.rename(upper)
    upper.rmdir()
    (repaired / "first").write_text("new")
    assert (upper / "first").read_text() == "new"
    (repaired / "first").unlink()
    (repaired / "old").unlink()
    (repaired / "src/nested/out").mkdir()
    shutil.rmtree(upper)
    (repaired / "src/nested/out/result").write_text("nested")
    assert (upper / "src/nested/out/result").read_text() == "nested"
    (repaired / "src/nested/out/result").unlink()
    (repaired / "sibling").write_text("keep")
    shutil.rmtree(upper / "src")
    (repaired / "src/main.c").write_text("copy up")
    assert (upper / "src/main.c").read_text() == "copy up"
    assert (upper / "sibling").read_text() == "keep"
    assert (repaired / ".giv-ws").read_bytes() == marker
    assert not (repaired / "old").exists()
    commit(repaired)
    assert git(repaired, "show", "HEAD:src/main.c") == b"copy up"

    # Never turn lost file contents into an apparently clean workspace.
    damaged = ws("lost-data")
    lost = root / "state/ws/lost-data/upper"
    (damaged / "ordinary").write_text("unsaved")
    shutil.rmtree(lost)
    for cmd in (("status",), ("snap",), ("commit", "-m", "unsafe")):
        result = run(damaged, GIV, *cmd, check=False)
        assert result.returncode and b"upper" in result.stderr, result
    try:
        (damaged / "new").touch()
        raise AssertionError("recreated a nonempty upper")
    except OSError as error:
        assert error.errno == errno.EIO, error
    assert not lost.exists()
    run(root, *ctl, "ws_remove", "name=lost-data")

    # An indexed file missing from disk must not silently revert to the base
    # in a clone. A failed copy must also release its reserved name.
    w = ws("copy-source", "human=true")
    (w / "ordinary").write_text("unpublished")
    backing = root / "state/ws/copy-source/upper/ordinary"
    saved = backing.with_suffix(".saved")
    backing.rename(saved)
    clone = (*ctl, "ws_clone", "src=copy-source", "name=copy-result")
    try:
        rejected(root, *clone)
        assert not (mount / "copy-result").exists()
        assert not (root / "state/ws/copy-result").exists()
    finally:
        saved.rename(backing)
    (w / "locked").mkdir()
    (w / "locked/data").write_text("nested")
    (w / "locked").chmod(0o555)
    (w / "build").mkdir()
    (w / "build/file").write_text("staged")
    git(w, "add", "-f", "build/file")
    (w / "build/file").write_text("later")
    (w / "build/ignored").write_text("ignored")
    run(root, *clone, "exclude_ignored=true")
    copy = mount / "copy-result"
    assert (copy / "ordinary").read_text() == "unpublished"
    assert (copy / "locked/data").read_text() == "nested"
    assert (copy / "locked").stat().st_mode & 0o777 == 0o555
    assert (copy / "build/file").read_text() == "later"
    assert not (copy / "build/ignored").exists()
    assert b"build/file" in git(copy, "diff", "--cached", "--name-only")
    run(root, *ctl, "ws_remove", "name=copy-result")
    assert not list((root / "state/.giv-scratch-v1").glob(".removed-*"))
    (w / "locked").chmod(0o755)

    share_history(
        root,
        seed,
        shim,
        ws("node1", "human=true", "branch=node1"),
        ws("clash", "human=true", "branch=clash"),
    )
    rejected(
        ws("limited"), GIV, "share", "push", "--store", root / "hub", "--branch", "main"
    )
    w = ws("reuse")
    (w / "ordinary").write_text("keep until removed")
    scratch = root / "state/.giv-scratch-v1"
    saved_scratch = scratch.with_suffix(".saved")
    scratch.rename(saved_scratch)
    try:
        rejected(root, *ctl, "ws_remove", "name=reuse")
        rejected(root, *ctl, "ws_create", "name=reuse", "base=main", "branch=unused")
        assert (w / "ordinary").read_text() == "keep until removed"
        rejected(w, shim, "rev-parse", "--verify", "unused")
    finally:
        saved_scratch.rename(scratch)
    run(root, *ctl, "ws_remove", "name=reuse")
    assert (ws("reuse") / "ordinary").read_text() == "contents\n"

    # A failed whiteout append must leave both names and both payloads intact.
    for modified in (False, True):
        w = ws(f"white-{int(modified)}")
        src, dst = w / "ordinary", w / "destination"
        if modified:
            src.write_text("local")
        dst.write_text("destination")
        log = root / "state/ws" / w.name / "white.log"
        log.mkdir()
        try:
            for op in (
                src.unlink,
                lambda: src.rename(dst),
                lambda: (w / "src").rename(w / "moved"),
            ):
                try:
                    op()
                    raise AssertionError(
                        "operation succeeded with an unwritable white.log"
                    )
                except OSError as e:
                    assert e.errno == errno.EISDIR, e
                assert src.read_text() == ("local" if modified else "contents\n")
                assert dst.read_text() == "destination"
                assert (w / "src/nested/unit.c").read_text() == "nested\n"
                assert not (w / "moved").exists()
        finally:
            log.rmdir()
        (w / "src/new").write_text("private")
        (w / "src").rename(w / "moved")
        assert (w / "moved/new").read_text() == "private"
        assert (w / "moved/nested/unit.c").read_text() == "nested\n"
        assert not (w / "src").exists()

    w = ws("newlines")
    (w / "old\nordinary").write_text("one name")
    commit(w)
    (w / "old\nordinary").unlink()
    w = ws("torn")
    (w / "old").unlink()

    # Previews and unrecognised options must never run the mutating code.
    w = ws("previews", "human=true", "branch=previews")
    original = git(w, "rev-parse", "HEAD")
    (w / "ordinary").write_text("local")
    git(w, "add", "--dry-run", "ordinary")
    assert not git(w, "diff", "--cached")
    git(w, "add", "ordinary")
    staged = git(w, "diff", "--cached")
    for option in ("--dry-run", "--porcelain"):
        git(w, "commit", option, "-m", "preview")
    git(w, "mv", "-n", "old", "moved")
    git(w, "rm", "--dry-run", "old")
    rejected(w, shim, "rm", "old", "missing")
    rejected(w, shim, "commit", "--unsupported", "-m", "invalid")
    rejected(w, shim, "reset", "--unsupported", "HEAD")
    (w / "ordinary").write_text("working")
    rejected(w, shim, "restore", "--unsupported", "ordinary")
    rejected(w, shim, "rm", "--cached", "ordinary")
    assert (w / "ordinary").read_text() == "working"
    assert (w / "old").exists() and not (w / "moved").exists()
    assert git(w, "rev-parse", "HEAD") == original
    assert git(w, "diff", "--cached") == staged

    agent = ws("preview-agent")
    (agent / "ordinary").write_text("local")
    for option in ("--dry-run", "--unsupported"):
        rejected(agent, GIV, "commit", option, "-m", "invalid")
        assert git(agent, "rev-parse", "HEAD") == original

    (w / "private").write_text("only copy")
    rejected(w, shim, "rm", "-f", "private")
    rejected(w, shim, "commit", "-m", "invalid", "--", "private")
    git(w, "stash", "push", "--keep-index")
    assert (w / "private").read_text() == "only copy"
    assert (w / "ordinary").read_text() == "local"
    assert git(w, "diff", "--cached") == staged
    git(w, "reset", "ordinary")
    git(w, "restore", "ordinary")
    git(w, "stash", "pop", "--index")
    assert (w / "ordinary").read_text() == "working"
    assert git(w, "diff", "--cached") == staged
    git(w, "mv", "ordinary", "moved")
    assert b"AM moved" in git(w, "status", "--porcelain")
    git(w, "commit", "-m", "move")
    assert git(w, "show", "HEAD:moved") == b"local"
    assert (w / "moved").read_text() == "working"
    git(w, "add", "-N", "private")
    assert b" A private" in git(w, "status", "--porcelain")
    assert not git(w, "diff", "--cached")
    assert b"private" in git(w, "diff", "--name-only")

    w = ws("removal", "human=true", "branch=removal")
    (w / "docs/local.tmp").write_text("ignored")
    (w / "docs/new").write_text("untracked")
    git(w, "rm", "-r", "docs")
    assert not (w / "docs/note").exists()
    assert (w / "docs/local.tmp").read_text() == "ignored"
    assert (w / "docs/new").read_text() == "untracked"
    (w / "keep").write_text("keep")
    git(w / "docs", "clean", "-f")
    assert not (w / "docs/new").exists()
    assert (w / "keep").read_text() == "keep"
    (w / "discard").write_text("discard")
    git(w, "clean", "-f", "--exclude=keep")
    assert (w / "keep").read_text() == "keep" and not (w / "discard").exists()

    w = ws("path-limits", "human=true", "branch=path-limits")
    (w / "ordinary").write_text("working")
    (w / "private").write_text("keep")
    (w / "-f").write_text("filename")
    before = git(w, "rev-parse", "HEAD")
    for exe, cmd in (
        (GIV, ("clean", "--", "-f")),
        (GIV, ("clean", "-f", "--bad")),
        (GIV, ("clean", "-f", "--", "")),
        (GIV, ("restore", "--", "")),
        (GIV, ("restore", "--bad", "ordinary")),
        (shim, ("clean", "-fd", "--", "")),
        (shim, ("clean", "-fd", "--", "/")),
        (shim, ("add", "--", "")),
        (shim, ("stash", "push", "--", "")),
        (shim, ("commit", "-m", "bad", "--", "")),
    ):
        rejected(w, exe, *cmd)
        assert (w / "ordinary").read_text() == "working"
        assert (w / "private").read_text() == "keep"
        assert (w / "-f").read_text() == "filename"
    assert not git(w, "diff", "--cached")
    assert git(w, "rev-parse", "HEAD") == before
    run(w, GIV, "clean", "-f", "--", "-f")
    assert not (w / "-f").exists()
    (w / "src/protect").write_text("keep")
    (w / "src/inside").write_text("discard")
    git(w / "src", "clean", "-fd", "--", ":!protect")
    assert not (w / "src/inside").exists()
    assert (w / "src/protect").exists() and (w / "private").exists()
    (w / "junk").mkdir()
    (w / "junk/data").write_text("discard")
    git(w, "clean", "-f", "--", "junk")
    assert not (w / "junk").exists()

    run(w, GIT, "init", "-q", "nested")
    (w / "nested/work").write_text("independent")
    (w / "linked").mkdir()
    (w / "linked/.git").write_text("gitdir: ../nested/.git\n")
    (w / "linked/local").write_text("other checkout")
    git(w, "clean", "-fdx")
    assert (w / "nested/.git/HEAD").is_file()
    assert (w / "nested/work").read_text() == "independent"
    assert (w / "linked/local").read_text() == "other checkout"
    assert not (w / "private").exists()
    git(w, "clean", "-ffd", "--", "nested")
    assert not (w / "nested").exists() and (w / "linked/local").exists()

    w = ws("clean-links", "human=true")
    (w / "ordinary").write_bytes(b"saved")
    os.link(w / "ordinary", w / "junk")
    with (w / "ordinary").open("r+b", buffering=0) as survivor:
        git(w, "clean", "-f")
        assert not (w / "junk").exists()
        assert os.pwrite(survivor.fileno(), b"edit!", 0) == 5
        os.fsync(survivor.fileno())
        assert (w / "ordinary").read_bytes() == b"edit!"
        assert (root / "state/ws/clean-links/upper/ordinary").read_bytes() == b"edit!"

    w = ws("clean-sync", "human=true")
    (w / "new").write_text("in index")
    git(w, "add", "new")
    (w / "new").write_text("post-add edit")
    (w / "discard").write_text("untracked")
    run(root, *ctl, "ws_sync", "name=clean-sync", "mode=keep", "clean_untracked=true")
    assert not (w / "discard").exists()
    assert (w / "new").read_text() == "post-add edit"
    assert git(w, "status", "--porcelain") == b"AM new\n"

    if os.geteuid() != 0:
        w = ws("partial-clean", "human=true")
        (w / "before").write_text("removed first")
        blocked = w / "denied"
        blocked.mkdir()
        (blocked / "file").write_text("keep")
        blocked.chmod(0o555)
        try:
            rejected(w, shim, "clean", "-fd")
            assert (w / "before").read_text() == "removed first"
            assert (blocked / "file").read_text() == "keep"
            assert b"denied/file" in git(w, "status", "--porcelain", "-uall")
        finally:
            blocked.chmod(0o755)
        git(w, "clean", "-fd")
        assert not blocked.exists()

    restore_parity(root, seed, shim, ws)
    stage_parity.compare(root, seed, GIT, shim, run, ws)
    w = ws("restore-io", "human=true")
    (w / "ordinary").write_text("staged")
    git(w, "add", "ordinary")
    (w / "ordinary").write_text("last edit")
    (w / "private").write_text("keep")
    rejected(w, shim, "restore", "--", "")
    rejected(w, shim, "checkout", "--", "private")
    assert (w / "private").read_text() == "keep"
    log = root / "state/ws/restore-io/white.log"
    log.mkdir()
    try:
        rejected(w, shim, "restore", "-SW", "ordinary")
        assert (w / "ordinary").read_text() == "last edit"
        assert (log.parent / "upper/ordinary").read_text() == "last edit"
        assert b"+staged" in git(w, "diff", "--cached")
    finally:
        log.rmdir()
    index = log.parent / "staged.json"
    saved = index.with_suffix(".saved")
    index.rename(saved)
    index.mkdir()
    try:
        rejected(w, shim, "restore", "-SW", "ordinary")
        assert (w / "ordinary").read_text() == "last edit"
        assert b"+staged" in git(w, "diff", "--cached")
    finally:
        index.rmdir()
        saved.rename(index)
    git(w, "restore", "ordinary")
    assert (w / "ordinary").read_text() == "staged"

    if os.geteuid() != 0:
        # Reject an unwritable parent before touching the first file. Members
        # must still be able to fix the permissions through the mount.
        w = ws("partial-restore", "human=true")
        (w / "old").write_text("staged")
        git(w, "add", "old")
        (w / "old").write_text("later")
        (w / "src/main.c").write_text("blocked")
        assert (w / "old").read_text() == "later"
        (w / "src").chmod(0o555)
        try:
            rejected(w, shim, "restore", "-SW", "old", "src/main.c")
            assert (w / "old").read_bytes() == b"later"
            assert (w / "src/main.c").read_text() == "blocked"
            assert b"+staged" in git(w, "diff", "--cached")
            assert not (root / "state/ws/partial-restore/pending.json").exists()
        finally:
            (w / "src").chmod(0o755)
        git(w, "restore", "-SW", "old", "src/main.c")
        assert (w / "old").read_bytes() == b"a\nb\nc\n"
        assert (w / "src/main.c").read_bytes() == b"before\n"
        assert not git(w, "diff", "--cached")

    w = ws("restore-links", "human=true")
    (w / "ordinary").write_text("original edit")
    os.link(w / "ordinary", w / "other")
    with (w / "other").open("r+b", buffering=0) as survivor:
        git(w, "restore", "ordinary")
        assert os.pwrite(survivor.fileno(), b"modified", 0) == 8
        os.fsync(survivor.fileno())
    assert (w / "ordinary").read_text() == "contents\n"
    assert (w / "other").read_text() == "modified edit"

    # A failed index replacement must be observable and cannot silently remove
    # the only working copy. Do this on an otherwise clean workspace.
    w = ws("index-io", "human=true", "branch=index-io")
    broken = root / "state/ws/index-io/staged.json"
    broken.mkdir()
    try:
        rejected(w, shim, "rm", "ordinary")
        rejected(w, shim, "mv", "ordinary", "renamed")
        rejected(w, shim, "mv", "-f", "ordinary", "old")
        assert (w / "old").read_bytes() == b"a\nb\nc\n"
        assert (w / "ordinary").read_bytes() == b"contents\n"
        assert not (w / "renamed").exists()
        assert not git(w, "diff", "--cached")
    finally:
        broken.rmdir()

    git(w, "mv", "-f", "ordinary", "old")
    assert (w / "old").read_bytes() == b"contents\n"
    assert not (w / "ordinary").exists()

    left = ws("left", "human=true", "branch=left")
    right = ws("right", "human=true", "branch=right")
    for side, name in ((left, "left"), (right, "right")):
        (side / name).write_text(name)
        git(side, "add", name)
        git(side, "commit", "-m", name)
    rejected(left, shim, "branch", "-d", "right")
    for i, action in enumerate([("merge", "--ff-only"), ("cherry-pick",), ("rebase",)]):
        branch = f"collision{i}"
        w = ws(branch, "human=true", f"branch={branch}")
        (w / "left").write_text("private")
        rejected(w, shim, *action, "left")
        assert (w / "left").read_text() == "private"
        assert git(w, "rev-parse", "HEAD") == git(w, "rev-parse", branch) == original

    transition_checks.exercise(root, shim, run, ws, ctl)

    # Fail the workspace metadata install after the ref has committed. The
    # durable intent must be enough to finish the switch on restart.
    interrupted = ws("interrupted", "human=true", "branch=interrupted")
    metadata = root / "state/ws/interrupted/meta.json"
    backup = metadata.with_suffix(".saved")
    metadata.rename(backup)
    metadata.mkdir()
    try:
        result = run(interrupted, shim, "merge", "--ff-only", "right", check=False)
        assert result.returncode and b"published" in result.stderr, result
        assert git(interrupted, "rev-parse", "interrupted") == git(
            right, "rev-parse", "HEAD"
        )
    finally:
        metadata.rmdir()
        backup.rename(metadata)

    # Another workspace can legally advance the branch before recovery.
    run(root, *ctl, "ws_create", "name=follow", "human=true", "branch=interrupted")
    follow = mount / "follow"
    (follow / "later").write_text("later")
    git(follow, "add", "later")
    git(follow, "commit", "-m", "later")
    assert git(follow, "rev-parse", "HEAD") != git(right, "rev-parse", "HEAD")

    pair = [ws(f"fast{i}", "human=true", "branch=fast") for i in range(2)]
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        results = list(
            pool.map(
                lambda w, tip: run(w, shim, "merge", "--ff-only", tip, check=False),
                pair,
                ("left", "right"),
            )
        )
    assert sum(r.returncode == 0 for r in results) == 1
    loser = pair[next(i for i, r in enumerate(results) if r.returncode)]
    assert git(loser, "rev-parse", "HEAD") == original
    assert not (loser / "left").exists() and not (loser / "right").exists()

    assert set(git(agent, "log", "--format=%s", "left", "right").splitlines()) == {
        b"seed",
        b"left",
        b"right",
    }
    git(left, "merge", "-m", "join", "right")
    assert git(agent, "log", "--reverse", "-1", "--format=%s", "left") == b"join\n"
    assert git(agent, "log", "--format=%s", "left", "--", "right") == b"right\n"
    assert not git(agent, "show", "--name-only", "--format=", "left")

    # Racing publications must leave the loser on its own base with both
    # its original staged blob and its subsequent unstaged edit intact.
    writers = [ws(f"writer{i}", "human=true", "branch=topic") for i in range(2)]
    base = git(writers[0], "rev-parse", "HEAD")
    for i, w in enumerate(writers):
        path = w / ("ordinary", "docs/note")[i]
        path.write_bytes(b"staged\n")
        run(w, GIV, "add", path.name if i == 0 else "docs/note")
        path.write_bytes(b"unstaged\n")
    before = [git(w, "diff", "--cached") for w in writers]
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        results = list(
            pool.map(
                lambda w: run(w, GIV, "commit", "-a", "-m", "race", check=False),
                writers,
            )
        )
    assert sum(r.returncode == 0 for r in results) == 1, results
    loser = next(i for i, r in enumerate(results) if r.returncode)
    w = writers[loser]
    assert git(w, "rev-parse", "HEAD") == base
    assert git(w, "diff", "--cached") == before[loser]
    assert b"unstaged" in git(w, "diff")
    assert git(w, "rev-parse", "topic") == git(writers[1 - loser], "rev-parse", "HEAD")
    assert run(w, GIV, "commit", "-m", "stale", check=False).returncode
    assert git(w, "diff", "--cached") == before[loser]
    run(w, GIV, "sync", "--mode", "keep")
    assert git(w, "rev-parse", "HEAD") == git(w, "rev-parse", "topic")
    assert git(w, "diff", "--cached") == before[loser]
    commit(w, "retry")
    for i, name in enumerate(("ordinary", "docs/note")):
        assert git(w, "show", "topic:" + name) == (
            b"staged\n" if i == loser else b"unstaged\n"
        )
    assert b"unstaged" in git(w, "diff")

    # Capture once, then keep editing while other writers publish to the branch.
    writers = [ws(f"parallel{i}", "human=true", "branch=parallel") for i in range(6)]
    w = ws("captured", "branch=parallel")
    conflict = ws("collision-auto", "human=true", "branch=parallel")
    (w / "ordinary").write_text("captured")
    (w / "temporary").write_text("included")
    sid = json.loads(run(w, GIV, "snap").stdout)["snapshot"]["id"]
    publish = (GIV, "commit", "--auto-merge", "-m", "publish")
    rejected(conflict, *publish, "--snapshot", sid)
    (w / "ordinary").write_text("later")
    (w / "temporary").unlink()
    for i, writer in enumerate(writers):
        name = f"src/part{i}"
        (writer / name).write_text(str(i))
        git(writer, "add", name)
    with concurrent.futures.ThreadPoolExecutor(len(writers)) as pool:
        results = list(pool.map(lambda node: run(node, *publish), writers))
    assert sum(json.loads(r.stdout)["merged"] for r in results) == len(writers) - 1
    tip = git(w, "rev-parse", "parallel")
    for i in range(len(writers)):
        assert git(w, "show", f"parallel:src/part{i}") == str(i).encode()
    # Staged and unstaged collisions both fail without advancing either HEAD.
    (conflict / "src/part1").write_text("local")
    git(conflict, "add", "src/part1")
    staged = git(conflict, "diff", "--cached")
    rejected(conflict, *publish)
    assert git(conflict, "diff", "--cached") == staged
    (w / "src/part1").write_text("late")
    rejected(w, *publish, "--snapshot", sid)
    assert git(w, "rev-parse", "parallel") == tip
    assert (w / "src/part1").read_text() == "late"
    (w / "src/part1").unlink()
    run(w, *publish, "--snapshot", sid)
    assert git(w, "show", "HEAD:ordinary") == b"captured"
    assert git(w, "show", "HEAD:temporary") == b"included"
    assert (w / "ordinary").read_text() == "later"
    assert not (w / "temporary").exists()
    assert (w / "src/part1").read_text() == "1"
    rejected(w, *publish, "--snapshot", sid)

    # A newer restore can expose the old lower file without any upper
    # entry. Installing the captured revision must keep that restore.
    w = ws("restored", "human=true", "branch=restored")
    (w / "ordinary").write_text("frozen")
    sid = json.loads(run(w, GIV, "snap").stdout)["snapshot"]["id"]
    git(w, "add", "ordinary")
    rejected(w, *publish, "--snapshot", sid)
    git(w, "reset", "HEAD", "--", "ordinary")
    git(w, "restore", "ordinary")
    run(w, GIV, "commit", "--snapshot", sid, "-m", "frozen")
    assert git(w, "show", "HEAD:ordinary") == b"frozen"
    assert (w / "ordinary").read_text() == "contents\n"

    # File/descendant collisions require review even when the exact
    # filenames differ. A rejected attempt must leave the index intact.
    flat, nested = [ws(f"shape{i}", "human=true", "branch=shape") for i in range(2)]
    (flat / "shape").write_text("file")
    (nested / "shape").mkdir()
    (nested / "shape/child").write_text("child")
    git(flat, "add", "shape")
    git(nested, "add", "shape/child")
    run(flat, *publish)
    rejected(nested, *publish)
    assert git(nested, "show", "shape:shape") == b"file"
    assert (nested / "shape/child").read_text() == "child"
    assert b"shape/child" in git(nested, "diff", "--cached")

    # Fail the real metadata append before publication. This only touches the
    # throwaway repo. The retry must retain the staged version on failure.
    w = ws("publication", "human=true", "branch=publish")
    (w / "ordinary").write_text("first")
    run(w, GIV, "add", "ordinary")
    (w / "ordinary").write_text("second")
    staged = git(w, "diff", "--cached")
    journal = root / "repo/meta/events.jsonl"
    saved = journal.with_suffix(".saved")
    fast = ws("journal", "human=true", "branch=journal")
    reset_cases = []
    for mode in ("hard", "mixed", "soft"):
        name = "reset-" + mode
        case = ws(name, "human=true", "branch=" + name)
        (case / "ordinary").write_text("index")
        git(case, "add", "ordinary")
        (case / "ordinary").write_text("unsaved")
        reset_cases.append((case, mode, git(case, "diff", "--cached")))
    journal.rename(saved)
    journal.mkdir()
    try:
        for case, mode, cached in reset_cases:
            rejected(case, shim, "reset", "--" + mode, "right")
            assert (
                git(case, "rev-parse", "HEAD")
                == git(case, "rev-parse", case.name)
                == base
            )
            assert git(case, "diff", "--cached") == cached
            assert (case / "ordinary").read_text() == "unsaved"
            assert not (case / "right").exists()
        rejected(fast, shim, "merge", "--ff-only", "right")
        assert (
            git(fast, "rev-parse", "HEAD") == git(fast, "rev-parse", "journal") == base
        )
        assert not (fast / "right").exists()
        assert run(w, GIV, "commit", "-a", "-m", "fail", check=False).returncode
        assert git(w, "rev-parse", "publish") == base
        assert git(w, "rev-parse", "HEAD") == base
        assert git(w, "diff", "--cached") == staged
        assert (w / "ordinary").read_text() == "second"
    finally:
        journal.rmdir()
        saved.rename(journal)
    commit(w)
    assert git(w, "show", "publish:ordinary") == b"first"

    # Publish each reset, then fail the index installation. The durable plan
    # must also restore the worktree and the correct index on the next mount.
    for case, mode, _ in reset_cases:
        index = root / "state/ws" / case.name / "staged.json"
        backup = index.with_suffix(".bak")
        index.rename(backup)
        index.mkdir()
        try:
            error = run(case, shim, "reset", "--" + mode, "right", check=False)
            assert error.returncode and b"published" in error.stderr, error
            assert git(case, "rev-parse", case.name) == git(right, "rev-parse", "HEAD")
            assert (case / "ordinary").read_text() == "unsaved"
            rejected(case, shim, "add", "ordinary")
            rejected(root, *ctl, "ws_remove", f"name={case.name}")
            workspaces = json.loads(run(root, *ctl, "ws_list").stdout)["workspaces"]
            assert next(x for x in workspaces if x["name"] == case.name)[
                "recovery_required"
            ]
            try:
                (case / "ordinary").unlink()
                raise AssertionError("write allowed before reset recovery")
            except OSError as e:
                assert e.errno == errno.EROFS, e
        finally:
            index.rmdir()
            backup.rename(index)

    # Creating or moving a name must not implicitly force an update.
    run(w, GIV, "branch", "prior", "main")
    assert run(w, GIV, "branch", "prior", "HEAD", check=False).returncode
    assert run(w, GIV, "branch", "-m", "prior", "publish", check=False).returncode
    assert git(w, "rev-parse", "prior") == base
    run(w, GIV, "branch", "-m", "prior", "renamed")
    assert git(w, "rev-parse", "renamed") == base
    assert run(w, shim, "rev-parse", "--verify", "prior", check=False).returncode
    git(w, "tag", "saved", "main")
    assert run(w, shim, "tag", "saved", "HEAD", check=False).returncode
    assert git(w, "rev-parse", "saved") == base
    git(w, "tag", "-f", "saved", "HEAD")
    assert git(w, "rev-parse", "saved") == git(w, "rev-parse", "HEAD")

    # Fail index replacement, then removal after ref publication. The first
    # failure must leave the index untouched. The second must identify the
    # published commit even though HEAD installation could not complete.
    w = ws("install", "human=true", "branch=install")
    (w / "ordinary").write_text("accepted")
    run(w, GIV, "add", "ordinary")
    staged = git(w, "diff", "--cached")
    index = root / "state/ws/install/staged.json"
    index.rename(index.with_suffix(".saved"))
    index.mkdir()
    try:
        (w / "ordinary").write_text("later")
        assert run(w, GIV, "add", "ordinary", check=False).returncode
        assert git(w, "diff", "--cached") == staged
        result = run(w, GIV, "commit", "-m", "partial", check=False)
        oid = git(w, "rev-parse", "refs/heads/install").strip()
        assert result.returncode and oid != base.strip() and oid in result.stderr, (
            result
        )
        assert git(w, "show", "refs/heads/install:ordinary") == b"accepted"
        assert (w / "ordinary").read_bytes() == b"later"
    finally:
        index.rmdir()

    # A detached worker has no branch to confirm publication. Its recorded
    # change revision must be sufficient for recovery.
    w = ws("detached")
    (w / "ordinary").write_text("worker")
    metadata = root / "state/ws/detached/meta.json"
    backup = metadata.with_suffix(".saved")
    metadata.rename(backup)
    metadata.mkdir()
    try:
        result = run(w, GIV, "commit", "-m", "worker", check=False)
        assert (
            result.returncode
            and b"published commit" in result.stderr
            and b"(change " in result.stderr
        ), result
    finally:
        metadata.rmdir()
        backup.rename(metadata)

    w = ws("paths")
    # Status on the worker socket must refresh the descriptor used for long
    # paths too, even when several requests race to repair the same root.
    upper = root / "state/ws/paths/upper"
    upper.rmdir()
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(lambda _: run(w, GIV, "status"), range(8)))
    assert upper.is_dir()
    for byte in (b"\xff", b"\xfe"):
        try:
            with open(os.fsencode(w) + b"/file-" + byte, "wb"):
                raise AssertionError("lossy name accepted")
        except OSError as e:
            assert e.errno == errno.EINVAL
    (w / "short").write_text("short")
    if os.geteuid() != 0:
        hidden = w / "hidden"
        hidden.mkdir()
        (hidden / "data").write_text("private")
        hidden.chmod(0)
        try:
            for cmd in [
                (shim, "status", "--porcelain"),
                (GIV, "snap"),
                (GIV, "commit", "-m", "blocked"),
            ]:
                result = run(w, *cmd, check=False)
                assert result.returncode and b"hidden/data" in result.stderr, result
            assert git(w, "rev-parse", "HEAD") == base
        finally:
            hidden.chmod(0o755)
    # The visible name fits Linux PATH_MAX. The state's longer prefix does not.
    deep = w / (("a" * 199 + "/") * 19)
    deep.mkdir(parents=True)
    while 4092 - len(os.fsencode(deep)) > 250:
        deep = deep / ("b" * 180)
        deep.mkdir()
    path = deep / ("x" * (4091 - len(os.fsencode(deep))))
    path.write_bytes(b"deep\n")
    rel = str(path.relative_to(w))
    assert rel.encode() in git(w, "status", "--porcelain", "-uall")
    snap = json.loads(run(w, GIV, "snap").stdout)["snapshot"]
    assert git(w, "show", snap["tree_oid"] + ":" + rel) == b"deep\n"
    directory = os.open(deep, os.O_RDONLY | os.O_DIRECTORY)
    try:
        commit(w)
        with os.fdopen(os.open(path.name, os.O_RDONLY, dir_fd=directory), "rb") as f:
            assert f.read() == b"deep\n"
    finally:
        os.close(directory)
    assert git(w, "show", "HEAD:" + rel) == b"deep\n"
    assert not git(w, "status", "--porcelain")

    # Keep a dirty path whose state-directory spelling exceeds PATH_MAX
    # for the daemon restart check below.
    path.write_bytes(b"pending\n")
    (root / "deep-name").write_text(rel)
    run(root, *ctl, "ws_clone", "src=paths", "name=deep")
    assert (mount / "deep" / rel).read_bytes() == b"pending\n"

    w = ws("live")
    with open(w / "ordinary", "r+b", buffering=0) as f:
        f.write(b"initial!\n")
        os.fsync(f.fileno())
        commit(w)
        assert os.pwrite(f.fileno(), b"NEW BYTES", 0) == 9
        os.fsync(f.fileno())
    assert git(w, "show", "HEAD:ordinary") == b"initial!\n"
    assert (w / "ordinary").read_bytes() == b"NEW BYTES"
    assert b" M ordinary" in git(w, "status", "--porcelain")
    with subprocess.Popen(
        [shim, "cat-file", "--batch-check"],
        cwd=w,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    ) as stream:

        def query(spec):
            stream.stdin.write(spec + b"\n")
            stream.stdin.flush()
            assert select.select([stream.stdout], [], [], 5)[0]
            return stream.stdout.readline()

        old = query(b"HEAD:ordinary")
        commit(w)
        oid = git(w, "rev-parse", "HEAD:ordinary").strip()
        assert query(oid) == query(b"HEAD:ordinary") == oid + b" blob 9\n" != old
        stream.stdin.close()
        assert stream.wait(timeout=5) == 0

    attrs = w / ".gitattributes"
    attrs.write_text("*.bin filter=lfs diff=lfs merge=lfs -text\n")
    (w / "data.bin").write_bytes(b"ordinary data\n")
    commit(w)
    assert git(w, "show", "HEAD:data.bin").startswith(
        b"version https://git-lfs.github.com/spec/v1\n"
    )
    attrs.unlink()
    (w / "data.bin").write_bytes(b"two\n")
    commit(w)
    assert git(w, "show", "HEAD:data.bin") == b"two\n"
    assert not git(w, "status", "--porcelain")

    w = ws("matrix")
    reference = root / "native"
    run(root, GIT, "clone", "-q", seed, reference)
    for q in (reference, w):
        (q / "src/main.c").write_text("after\n")
        (q / "src/added.c").write_text("added\n")
        (q / "old").rename(q / "moved")
        (q / "docs/note").unlink()
        (q / "empty file").touch()
        (q / "added.bin").write_bytes(b"abc\x00xyz\n")
        (q / "ordinary").chmod(0o755)
    run(reference, GIT, "add", "-A")
    run(reference, GIT, "commit", "-qm", "change")
    commit(w, "change")
    assert (
        git(w, "rev-parse", "HEAD^{tree}")
        == run(reference, GIT, "rev-parse", "HEAD^{tree}").stdout
    )
    for q in (reference, w):
        (q / "src/main.c").write_text("dirty\n")
        (q / "src/added.c").write_text("    \n")
        (q / "src/new.c").write_text("untracked\n")
    for line in Path(__file__).with_name("git-parity.txt").read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        cwd, args = line.split(" | ", 1)
        args = args.split()
        expected = run(reference / cwd, GIT, *args, check=False)
        actual = run(w / cwd, shim, *args, check=False)
        assert (actual.returncode, actual.stdout) == (
            expected.returncode,
            expected.stdout,
        ), (line, expected, actual)
    for args in [
        ("--raw", "--full-index", "--no-renames"),
        ("-z", "--name-status", "-M"),
    ]:
        cmd = ("diff-tree", "-r", "--no-commit-id", *args, "HEAD^", "HEAD")
        assert git(w, *cmd) == run(reference, GIT, *cmd).stdout
    head = git(w, "rev-parse", "HEAD")
    names = run(w, shim, "diff-tree", "--stdin", "-r", "--name-only", data=head).stdout
    assert (
        names
        == head
        + run(
            reference, GIT, "diff-tree", "--no-commit-id", "-r", "--name-only", "HEAD"
        ).stdout
    )
    assert (
        git(w, "log", "--diff-filter=R", "--name-status", "--format=")
        == b"R100\told\tmoved\n"
    )
    for args in [
        ("diff-tree", "-r", "--unknown", "HEAD"),
        ("diff-tree", "-r", "--diff-filter=Z", "main"),
        ("diff-tree", "-r"),
        ("diff-tree", "--stdin", "-r"),
    ]:
        assert run(w, shim, *args, data=b"bad input\n", check=False).returncode

    # An interrupted reset may be the last reference to another worker's
    # draft after that worker has been removed. GC must retain its objects.
    source = ws("gc-source")
    (source / "ordinary").write_text("only in pending target")
    commit(source)
    target = git(source, "rev-parse", "HEAD").decode().strip()
    ws("gc-pending")
    directory = root / "state/ws/gc-pending"
    index = directory / "staged.json"
    index.mkdir()
    try:
        rejected(
            root, *ctl, "ws_reset", "name=gc-pending", "mode=hard", f"target={target}"
        )
        assert (directory / "pending.json").is_file()
    finally:
        index.rmdir()
    run(root, *ctl, "ws_remove", "name=gc-source", "abandon_changes=true")
    pending = directory / "pending.json"
    original = pending.read_bytes()
    try:
        pending.unlink()
        rejected(root, *ctl, "compact", "gc=true")
        pending.write_text("{")
        rejected(root, *ctl, "compact", "gc=true")
    finally:
        pending.write_bytes(original)
    run(
        root,
        *ctl,
        "compact",
        "gc=true",
        "grace_secs=0",
        "compact_meta=true",
        "keep_snapshots=0",
        "prune_snapshots_older_than=0",
    )


def startup_checks(root, repo, mount):
    # No socket or mount should be published for a partially readable state.
    state = root / "state"
    # Simulate an interrupted clone with restrictive directory modes.
    partial = state / ".giv-scratch-v1/.clone-999/upper/readonly"
    partial.mkdir(parents=True)
    (partial / "payload").write_text("partial")
    partial.chmod(0o555)
    folder = state / "ws/white-1"
    metadata = folder / "meta.json"
    meta = json.loads(metadata.read_bytes())
    for filename, payload in (
        ("meta.json", None),
        ("upper", None),
        (
            "pending.json",
            json.dumps({"base": meta["base"], "root": meta["root"], "mode": "typo"}),
        ),
        ("conflicts.json", "{"),
        ("merge_head.json", "{}"),
        ("rebase_state.json", "{"),
        ("cherry_pick_head.json", "{"),
        ("sparse.json", "{"),
        ("staged.json", "{"),
        ("auto_snaps.json", "{"),
    ):
        path = folder / filename
        saved = path.read_bytes() if path.is_file() else None
        backup = folder / "saved-upper"
        try:
            if filename == "upper":
                path.rename(backup)
            elif payload is None:
                path.unlink()
            else:
                path.write_text(payload)
            error = run(
                root,
                GIV,
                "daemon",
                "--repo",
                repo,
                "--state",
                state,
                "--control",
                root / "bad-ctl",
                mount,
                check=False,
            )
            assert error.returncode and filename.encode() in error.stderr, error
            assert not mount.is_mount()
            upper = backup if filename == "upper" else folder / "upper"
            assert (upper / "ordinary").read_text() == "local"
        finally:
            if filename == "upper":
                backup.rename(path)
            elif saved is not None:
                path.write_bytes(saved)
            else:
                path.unlink()
    with (state / "ws/torn/white.log").open("ab") as f:
        f.write(b"unterminated")
    # Crashes on either side of installation must not replay a hard reset
    # on an unconfirmed branch update or on edits from a later generation.
    for name, confirmed in (("white-0", True), ("white-1", False)):
        directory = state / "ws" / name
        record = json.loads((directory / "meta.json").read_bytes())
        intent = dict(
            base=record["base"],
            root=record["root"],
            branch="refs/heads/main",
            mode="reset",
            generation=record["generation"] - int(confirmed),
        )
        (directory / ("pending.json" if confirmed else "prepared.json")).write_text(
            json.dumps(intent)
        )
    detached = json.loads((state / "ws/detached/pending.json").read_bytes())
    # Legacy detached plans used the exact change revision as their only proof.
    detached.pop("transaction", None)
    detached["install"]["commit"]["revision"] += 1
    (state / "ws/reuse/pending.json").write_text(json.dumps(detached))


def check_recovered(root, mount, shim):
    transition_checks.check_recovered(root, mount, shim, run)
    assert not (root / "state/.giv-scratch-v1/.clone-999").exists()
    assert (mount / "deep" / (root / "deep-name").read_text()).read_bytes() == b"pending\n"
    assert (mount / "copy-source/ordinary").read_text() == "unpublished"
    assert not (mount / "copy-result").exists()
    assert (mount / "lost-upper/src/main.c").read_bytes() == b"copy up"
    assert not (mount / "lost-upper/old").exists()
    assert (mount / "restored/ordinary").read_text() == "contents\n"
    assert (mount / "node1/second").read_text() == "node2"
    with (mount / "node1/large").open("rb", buffering=0) as f:
        assert os.pread(f.fileno(), 4096, 65400) == random.Random(29).randbytes(4096)
    assert (mount / "captured/ordinary").read_text() == "later"
    assert not (mount / "captured/temporary").exists()
    assert (mount / "captured/src/part1").read_text() == "1"
    w = mount / "gc-pending"
    assert (w / "ordinary").read_text() == "only in pending target"
    assert run(w, shim, "show", "HEAD:ordinary").stdout == b"only in pending target"
    assert not (root / "state/ws/gc-pending/pending.json").exists()
    assert (mount / "reuse/ordinary").read_text() == "contents\n"
    assert not (root / "state/ws/reuse/pending.json").exists()
    assert not (root / "state/ws/white-0/pending.json").exists()
    assert not (root / "state/ws/white-1/prepared.json").exists()
    w = mount / "interrupted"
    assert (
        run(w, shim, "rev-parse", "HEAD").stdout
        == run(w, shim, "rev-parse", "right").stdout
    )
    assert (
        run(w, shim, "rev-parse", "interrupted").stdout
        == run(mount / "follow", shim, "rev-parse", "HEAD").stdout
    )
    assert (
        not (w / "later").exists() and (mount / "follow/later").read_text() == "later"
    )
    w = mount / "install"
    assert (
        run(w, shim, "rev-parse", "HEAD").stdout
        == run(w, shim, "rev-parse", "install").stdout
    )
    assert run(w, shim, "show", "HEAD:ordinary").stdout == b"accepted"
    assert (w / "ordinary").read_text() == "later"
    assert not run(w, shim, "diff", "--cached").stdout
    assert run(mount / "detached", shim, "show", "HEAD:ordinary").stdout == b"worker"
    for name in ("install", "detached"):
        assert not (root / "state/ws" / name / "pending.json").exists()
    for i in (0, 1):
        w = mount / f"white-{i}"
        assert (w / "ordinary").read_text() == ("local" if i else "contents\n")
        assert (w / "destination").read_text() == "destination"
        assert not (w / "src").exists()
        assert (w / "moved/nested/unit.c").read_text() == "nested\n"
        assert (w / "moved/new").read_text() == "private"
    w = mount / "newlines"
    assert not (w / "old\nordinary").exists()
    assert (w / "old").is_file() and (w / "ordinary").is_file()
    w = mount / "torn"
    assert not (w / "old").exists()
    (w / "ordinary").unlink()
    assert (root / "state/ws/torn/white.log").read_bytes() == b"old\nordinary\n"
    for mode in ("hard", "soft", "mixed"):
        w = mount / ("reset-" + mode)
        assert (
            run(w, shim, "rev-parse", "HEAD").stdout
            == run(w, shim, "rev-parse", "right").stdout
        )
        assert not (root / "state/ws" / w.name / "pending.json").exists()
        assert (w / "ordinary").read_text() == (
            "contents\n" if mode == "hard" else "unsaved"
        )
        assert (w / "right").exists() == (mode == "hard")
        cached = run(w, shim, "diff", "--cached", "--name-only").stdout.splitlines()
        assert sorted(cached) == ([b"ordinary", b"right"] if mode == "soft" else []), (
            cached
        )


def main():
    with tempfile.TemporaryDirectory(prefix="giv-qa-") as scratch:
        root = Path(scratch)
        mount = root / "m"
        mount.mkdir()
        shim = root / "git"
        shim.symlink_to(GIV)
        seed = root / "seed"
        run(root, GIT, "init", "-q", "-b", "main", seed)
        for name, contents in {
            "src/main.c": "before\n",
            "src/nested/unit.c": "nested\n",
            "docs/note": "max\n",
            "old": "a\nb\nc\n",
            "drop/a": "persist\n",
            "ordinary": "contents\n",
            # Both blobs have a SHA-1 prefix of 8324.
            "prefix/a": "142",
            "prefix/b": "784",
            ".gitignore": "build/\n*.tmp\n",
        }.items():
            path = seed / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(contents)
        run(seed, GIT, "add", "-A")
        run(seed, GIT, "commit", "-qm", "seed")
        repo = root / "repo"
        control = root / "ctl"
        mode = ["--copy"] if os.getenv("GIV_TEST_COPY") == "1" else []
        run(root, GIV, "init", "--from-git", seed, "--ref", "main", *mode, repo)
        for cmd, args in [
            (["materialize"], [root / "ambiguous"]),
            (["exec"], ["--", "/bin/true"]),
            (["tap", "run"], ["--json"]),
        ]:
            result = run(root, GIV, *cmd, "--repo", repo, "--rev", "8324", *args, check=False)
            assert result.returncode and b"ambiguous object prefix 8324" in result.stderr, result
        for phase in ("initial", "readonly", "restart"):
            if phase == "readonly":
                startup_checks(root, repo, mount)
            with subprocess.Popen(
                [
                    GIV,
                    "daemon",
                    *(["--readonly"] if phase == "readonly" else []),
                    "--repo",
                    repo,
                    "--control",
                    control,
                    "--worker-control",
                    root / "worker",
                    "--state",
                    root / "state",
                    "--threads",
                    "8",
                    mount,
                ]
            ) as daemon:
                try:
                    deadline = time.monotonic() + 15
                    while not (mount.is_mount() and control.is_socket()):
                        assert daemon.poll() is None and time.monotonic() < deadline
                        time.sleep(0.02)
                    if phase == "readonly":
                        # A readonly daemon may reuse a stopped writer's state.
                        # Even an identically named scratch workspace is separate.
                        run(
                            root,
                            GIV,
                            "ctl",
                            "--control",
                            control,
                            "ws_create",
                            "name=white-1",
                            "scratch=true",
                            "base=main",
                        )
                        (mount / "white-1/ordinary").write_text("scratch")
                        assert (
                            root / "state/ws/white-1/upper/ordinary"
                        ).read_text() == "local"
                    elif phase == "restart":
                        check_recovered(root, mount, shim)
                        for name in (
                            "journal",
                            "collision0",
                            "collision1",
                            "collision2",
                        ):
                            w = mount / name
                            assert (
                                run(w, shim, "rev-parse", "HEAD").stdout
                                == run(w, shim, "rev-parse", name).stdout
                            )
                        assert (mount / "collision0/left").read_text() == "private"
                        assert not (mount / "journal/right").exists()
                        assert (mount / "interrupted/right").read_text() == "right"
                        assert not (root / "state/ws/interrupted/pending.json").exists()
                        w = mount / "paths"
                        rel = (root / "deep-name").read_text()
                        assert (w / rel).read_bytes() == b"pending\n"
                        assert run(w, shim, "show", "HEAD:" + rel).stdout == b"deep\n"
                        assert (
                            run(w, shim, "show", "publish:ordinary").stdout == b"first"
                        )
                    else:
                        other = root / "other"
                        other.mkdir()
                        busy = run(
                            root,
                            GIV,
                            "daemon",
                            "--readonly",
                            "--repo",
                            repo,
                            "--state",
                            root / "state",
                            "--control",
                            root / "other-ctl",
                            other,
                            check=False,
                        )
                        assert busy.returncode and b"already in use" in busy.stderr, (
                            busy
                        )
                        exercise(root, mount, control, shim, seed)
                        daemon.kill()
                        daemon.wait(timeout=10)
                finally:
                    if daemon.poll() is None:
                        run(
                            root,
                            GIV,
                            "ctl",
                            "--control",
                            control,
                            "shutdown",
                            check=False,
                        )
                    try:
                        daemon.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        daemon.kill()
                        daemon.wait()
                    run(root, "fusermount3", "-uz", mount, check=False)
        print("GIV reliability and Git parity checks passed")


if __name__ == "__main__":
    main()
