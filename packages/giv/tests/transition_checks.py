"""Failure and restart checks run on reliability.py's disposable FUSE mounts."""

from contextlib import contextmanager
import json


@contextmanager
def block_file(path):
    """Make the next write or unlink fail, then restore the exact old record."""
    backup = path.with_suffix(".saved")
    assert not backup.exists()
    if path.exists():
        path.rename(backup)
    path.mkdir()
    try:
        yield
    finally:
        path.rmdir()
        if backup.exists():
            backup.rename(path)


def exercise(root, shim, run, ws, ctl):
    state = root / "state/ws"

    def git(w, *args):
        return run(w, shim, *args).stdout

    def reject(w, *args):
        result = run(w, *args, check=False)
        assert result.returncode, (args, result)

    for name, args in (
        ("reset", (shim, "reset", "--hard")),
        ("sync", (*ctl, "ws_sync", "name=checkpoint-sync", "mode=reset")),
        ("restore", (shim, "restore", "ordinary")),
        ("clean", (shim, "clean", "-fd")),
    ):
        w = ws("checkpoint-" + name, "human=true", "branch=checkpoint-" + name)
        (w / "ordinary").write_text("tracked edit")
        (w / "extra").write_text("only copy")
        ring = state / w.name / "auto_snaps.json"
        with block_file(ring):
            for _ in range(2):
                reject(w, *args)
                assert (w / "ordinary").read_text() == "tracked edit"
                assert (w / "extra").read_text() == "only copy"
        run(w, *args)
        assert len(json.loads(ring.read_bytes())) == 1
        assert (w / "extra").exists() == (name != "clean")

    w = ws("sparse-journal", "human=true", "branch=sparse-journal")
    sparse = (*ctl, "ws_sparse", "name=" + w.name)
    directory = state / w.name
    with block_file(directory / "sparse.json"):
        reject(root, *sparse, "mode=set", 'include=["src"]')
        assert not json.loads(run(root, *sparse).stdout)["active"]
        assert (w / "ordinary").exists()
    run(root, *sparse, "mode=set", 'include=["ordinary"]')
    with block_file(directory / "sparse.json"):
        reject(root, *sparse, "mode=clear")
        assert json.loads(run(root, *sparse).stdout)["active"]
        assert not (w / "old").exists()
    (w / "ordinary").write_text("published")
    git(w, "add", "ordinary")
    with block_file(directory / "meta.json"):
        reject(w, shim, "commit", "-m", "sparse transition")
    # The next mount must be able to replay this exact generation.
    pending = json.loads((directory / "pending.json").read_bytes())
    meta = json.loads((directory / "meta.json").read_bytes())
    assert pending["generation"] == meta["generation"]

    for name, record in (
        ("switch-attach", "meta.json"),
        ("switch-detach", "meta.json"),
        ("reset-index", "staged.json"),
        ("reset-markers", "conflicts.json"),
    ):
        w = ws(name, "human=true", "branch=" + name)
        directory = state / name
        old_head = git(w, "rev-parse", "HEAD")
        if name.startswith("reset-"):
            (w / "ordinary").write_text("staged")
            git(w, "add", "ordinary")
            (w / "ordinary").write_text("later")
            command = (
                *ctl,
                "ws_sync",
                "name=" + name,
                "target=right",
                "target_ref=right",
                "mode=reset",
            )
        elif name == "switch-detach":
            command = (shim, "switch", "--detach", "right")
        else:
            command = (shim, "switch", "right")
        with block_file(directory / record):
            reject(w, *command)
            assert (directory / "pending.json").is_file()
            assert git(w, "rev-parse", "HEAD") == old_head
            reject(w, shim, "add", "ordinary")
            if name == "reset-index":
                assert (w / "ordinary").read_text() == "later"
                assert b"+staged" in git(w, "diff", "--cached")

    # Resolution must acknowledge both the index and the conflict record.
    theirs = ws("resolution-source", "human=true", "branch=resolution-source")
    (theirs / "ordinary").write_text("theirs")
    (theirs / "ordinary").chmod(0o755)
    git(theirs, "add", "ordinary")
    git(theirs, "commit", "-m", "executable")
    for name, record in (
        ("resolve-index", "staged.json"),
        ("resolve-record", "conflicts.json"),
    ):
        w = ws(name, "human=true", "branch=" + name)
        (w / "ordinary").write_text("ours")
        git(w, "add", "ordinary")
        git(w, "commit", "-m", "ours")
        reject(w, shim, "merge", "resolution-source")
        unresolved = git(w, "ls-files", "-u")
        assert unresolved
        (w / "ordinary").write_text("manual resolution")
        reject(w, shim, "add", "ordinary", "absent")
        assert git(w, "ls-files", "-u") == unresolved
        with block_file(state / name / record):
            reject(w, shim, "add", "ordinary")
            reject(root, *ctl, "ws_resolve", "name=" + name, "all=true", "side=theirs")
            assert git(w, "ls-files", "-u") == unresolved
        assert not (state / name / "staged.json").exists()

    w = ws("hard-replay", "human=true", "branch=hard-replay")
    (w / "addition").write_text("staged")
    (w / "untracked").write_text("keep")
    git(w, "add", "addition")
    (w / "addition").write_text("later")
    with block_file(state / w.name / "staged.json"):
        reject(w, shim, "reset", "--hard")
    # Emulate a crash immediately after the new, empty index was installed.
    (state / w.name / "staged.json").unlink()


def check_recovered(root, mount, shim, run):
    w = mount / "sparse-journal"
    assert not (root / "state/ws" / w.name / "pending.json").exists()
    assert not (w / "old").exists()
    assert (w / "ordinary").read_text() == "published"
    assert run(w, shim, "show", "HEAD:ordinary").stdout == b"published"
    for name in ("switch-attach", "switch-detach", "reset-index", "reset-markers"):
        w = mount / name
        directory = root / "state/ws" / name
        assert not (directory / "pending.json").exists()
        meta = json.loads((directory / "meta.json").read_bytes())
        expected = None if name == "switch-detach" else "refs/heads/right"
        assert meta.get("target_ref") == expected, name
        assert (
            run(w, shim, "rev-parse", "HEAD").stdout
            == run(w, shim, "rev-parse", "right").stdout
        )
        assert (w / "right").read_text() == "right"
        assert (w / "ordinary").read_text() == "contents\n"
        assert not run(w, shim, "status", "--porcelain").stdout
    w = mount / "hard-replay"
    assert not (w / "addition").exists()
    assert (w / "untracked").read_text() == "keep"
    for name in ("resolve-index", "resolve-record"):
        w = mount / name
        assert run(w, shim, "ls-files", "-u").stdout
        run(w, shim.resolve(), "resolve", "--theirs", "ordinary")
        assert not run(w, shim, "ls-files", "-u").stdout
        assert (w / "ordinary").read_text() == "theirs"
        assert (w / "ordinary").stat().st_mode & 0o111
        assert run(w, shim, "ls-files", "-s", "ordinary").stdout.startswith(b"100755 ")
