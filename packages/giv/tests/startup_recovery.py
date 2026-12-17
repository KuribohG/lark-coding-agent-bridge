"""Startup must preserve unknown data and reclaim only unpublished state temps."""
import json
from pathlib import Path
import tempfile

from reliability import run
from transactions import Repo, mounted

if not __debug__:
    raise RuntimeError("run without -O")

def main():
    with tempfile.TemporaryDirectory(prefix="gs-") as directory:
        root = Path(directory)
        repo = Repo(root)
        with mounted(root):
            ws = repo.create("w", "topic")
            (ws / "f").write_text("saved index\n")
            run(ws, repo.shim, "add", "f")
            before = repo.git(ws, "ls-files", "-s")
        state = repo.state / "w"
        stale = state / ".giv-tmp-w-123-456"
        stale.write_text("unpublished")
        unknown = state / ".giv-tmp-w-user-data"
        unknown.write_text("keep")
        directory = state / ".giv-tmp-w-123-789"
        directory.mkdir()
        (directory / "keep").write_text("keep")
        link = state / ".giv-tmp-w-123-987"
        link.symlink_to(unknown)
        with mounted(root):
            assert not stale.exists()
            assert unknown.read_text() == "keep"
            assert (directory / "keep").read_text() == "keep"
            assert link.is_symlink()
            assert repo.git(ws, "ls-files", "-s") == before
            run(ws, repo.shim, "commit", "-m", "reopened")
        scratch = root / "state/.giv-scratch-v1"
        marker = scratch / ".giv-scratch"
        original = marker.read_bytes()
        marker.write_bytes(b"")
        repo.reject_start(b"unrecognized scratch directory")
        assert marker.read_bytes() == b""
        marker.write_bytes(original)
        with mounted(root):
            (ws / "after").write_text("still writable")
            run(ws, repo.shim, "add", "after")
            run(ws, repo.shim, "commit", "-m", "after")
    print("PASS startup temp namespace, index durability and unknown scratch protection")

if __name__ == "__main__":
    main()
