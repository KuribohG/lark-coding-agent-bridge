"""Run with GIV=<candidate> GIV_LEGACY=<pre-v2 binary> against real disposable daemons."""

import os
from pathlib import Path
import tempfile
from unittest.mock import patch

from git_export import GIV, GIT, Repo, git_refs, mounted, run


def mixed_export(root, legacy):
    repo = Repo(root)
    target = root / "target.git"
    run(root, GIT, "init", "-q", "--bare", target)
    args = ("ctl", "--control", root / "ctl", "export_git", f"git_path={target}")
    with patch("durability.GIV", legacy), mounted(root):
        ws = repo.create("w", "topic")
        (ws / ".gitattributes").write_text("*.bin filter=lfs\n")
        (ws / "data.bin").write_bytes(b"new payload")
        repo.git(ws, "add", "-A")
        repo.git(ws, "commit", "-m", "export me")
        tip = repo.git(ws, "rev-parse", "HEAD").decode()
        old_refs = repo.rpc("refs")
        (target / "lfs").write_bytes(b"blocked")
        for spec in [("src_ref=refs/heads/topic", "objects_only=true"),
                     (f"commit={tip}", "objects_only=true"), (f"commit={tip}",)]:
            failure = run(root, GIV, *args, *spec, check=False)
            assert failure.returncode and b"export_git_v2" in failure.stderr, failure
            assert not git_refs(target) and repo.rpc("refs") == old_refs
            assert run(target, GIT, "cat-file", "-e", tip, check=False).returncode
        remote = run(root, GIV, "ctl", "--control", root / "ctl", "sync_remote",
                     f"remote_url={target.as_uri()}", "src_ref=refs/heads/topic", check=False)
        assert remote.returncode and b"sync_remote_v2" in remote.stderr, remote
        pinned = run(ws, repo.shim, "push", "origin", "HEAD:refs/heads/pinned", check=False)
        assert pinned.returncode and b"git_push_head" in pinned.stderr, pinned
        assert not git_refs(target) and not (root / "repo/git-mirror.git").exists()
        # The legacy wire operation really would publish through the blocked LFS path.
        run(root, legacy, *args, "src_ref=refs/heads/topic", "objects_only=true")
        assert tip.encode() in git_refs(target)
        print("legacy daemon rejected v2 before writes, legacy operation reproduced unsafe publication")

    with mounted(root):
        # Old clients still reach the fixed implementation on an upgraded daemon.
        failure = run(root, legacy, *args, f"commit={tip}", check=False)
        assert failure.returncode and b"LFS" in failure.stderr, failure
        (target / "lfs").unlink()
        run(root, GIT, "--git-dir", target, "update-ref", "-d", "refs/heads/main")
        run(root, legacy, *args, "src_ref=refs/heads/topic", "objects_only=true")
        assert not git_refs(target)
        assert any(p.read_bytes() == b"new payload" for p in (target / "lfs/objects").glob("*/*/*"))
        print("new daemon verified legacy requests, objects-only left refs empty")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        mixed_export(Path(directory), Path(os.environ["GIV_LEGACY"]).resolve(strict=True))
