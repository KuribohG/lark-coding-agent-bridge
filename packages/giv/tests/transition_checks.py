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


def check_recovered(root, mount, shim, run):
    w = mount / "sparse-journal"
    assert not (root / "state/ws" / w.name / "pending.json").exists()
    assert not (w / "old").exists()
    assert (w / "ordinary").read_text() == "published"
    assert run(w, shim, "show", "HEAD:ordinary").stdout == b"published"
