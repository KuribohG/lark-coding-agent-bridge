"""Real Linux FUSE regression tests. Run with GIV=/absolute/path/to/giv."""

import concurrent.futures
import errno
import json
import os
from pathlib import Path
import select
import shutil
import subprocess
import tempfile
import time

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
    journal.rename(saved)
    journal.mkdir()
    try:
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

    w = ws("paths")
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
        for restart in (False, True):
            with subprocess.Popen(
                [
                    GIV,
                    "daemon",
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
                    if restart:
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
                    if mount.is_mount():
                        run(root, "fusermount3", "-uz", mount)
        print("GIV reliability and Git parity checks passed")


if __name__ == "__main__":
    main()
