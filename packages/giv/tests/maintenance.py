"""Exercise destructive maintenance against disposable FUSE workspaces."""

from concurrent.futures import ThreadPoolExecutor
import fcntl
import json
import os
from pathlib import Path
import tempfile
import threading

from durability import mounted
from reliability import GIT, GIV, run
from transition_checks import block_file


def exercise(root):
    repo, seed, mount, state = (root / n for n in ("repo", "seed", "mount", "state"))
    mount.mkdir()
    shim = root / "git"
    shim.symlink_to(GIV)
    run(root, GIT, "init", "-q", "-b", "main", seed)
    (seed / "file").write_text("base\n")
    run(seed, GIT, "add", "file")
    run(seed, GIT, "commit", "-qm", "seed")
    run(root, GIV, "init", "--from-git", seed, "--ref", "main", "--copy", repo)
    ctl = (GIV, "ctl", "--control", root / "ctl")
    offline = (GIV, "compact", "--repo", repo)
    gc = (*offline, "--gc", "--keep-snapshots", "0", "--state", state)

    def reject(cwd, *args):
        result = run(cwd, *args, check=False)
        assert result.returncode, args
        return result.stderr

    def call(*args):
        return json.loads(run(root, *ctl, *args).stdout)

    def ws(name, branch=None):
        call(
            "ws_create",
            "name=" + name,
            "base=main",
            "human=true",
            "branch=" + (branch or name),
        )
        return mount / name

    def git(w, *args):
        return run(w, shim, *args).stdout

    def stop(daemon):
        call("shutdown")
        assert daemon.wait(timeout=15) == 0

    def repo_state():
        return tuple(
            (repo / name).read_bytes()
            for name in ("config.json", "meta/events.jsonl", "objects/manifest.json")
        )

    before = repo_state()
    for opts in [(), ("--from-git", seed)]:
        assert b"already initialized" in reject(root, GIV, "init", *opts, repo)
        assert repo_state() == before

    directory = state / "ws"
    rename = ("ref_rename", "old=refs/heads/before", "new=refs/heads/after")
    journal = state / "ref_rename.json"
    records = {}
    with mounted(root) as daemon:
        w = ws("stage")
        (w / "file").write_text("staged only\n")
        git(w, "add", "file")
        (w / "file").write_text("later\n")
        cached = git(w, "diff", "--cached")
        assert b"+staged only" in cached
        index = directory / "stage/staged.json"
        saved = index.read_bytes()
        head = git(w, "rev-parse", "HEAD")

        protect = ws("protect")
        (protect / "file").write_text("only copy\n")
        git(protect, "restore", "file")
        auto = json.loads((directory / "protect/auto_snaps.json").read_bytes())[-1][
            "snapshot_id"
        ]
        manual = call("ws_snap", "name=stage")["snapshot"]["id"]
        call("snap_mount", "name=reader", "snapshot=" + manual)
        unused = call("ws_snap", "name=protect", "label=unused")["snapshot"]["id"]

        for name in ("merge_head", "cherry_pick_head", "rebase_state"):
            path = directory / "stage" / (name + ".json")
            with block_file(path):
                assert path.name.encode() in reject(
                    root, *ctl, "compact", "gc=true", "keep_snapshots=0"
                )
            call("snap_get", "snapshot=" + unused)

        # An in-progress operation can outlive the branch, source workspace
        # and open change. Its head is the sole owner of this draft.
        for name in ("merge_head", "cherry_pick_head"):
            source = ws("source-" + name)
            (source / "file").write_text(name)
            git(source, "add", "file")
            git(source, "commit", "-m", "draft")
            oid = git(source, "rev-parse", "HEAD").decode().strip()
            path = directory / ws("target-" + name).name / (name + ".json")
            path.write_text(
                json.dumps(dict(oid=oid, label="source", author="QA", message="draft"))
            )
            call("ws_remove", "name=" + source.name, "abandon_changes=true")
            call("ref_del", "name=refs/heads/" + source.name, "force=true")
            records[oid] = name

        call("compact", "gc=true", "keep_snapshots=0")
        reject(root, *ctl, "snap_get", "snapshot=" + unused)
        for sid in (auto, manual):
            call("snap_get", "snapshot=" + sid)
        assert (mount / "reader/file").read_text() == "later\n"
        a, b = ws("a", "before"), ws("b", "before")
        meta = directory / "b/meta.json"
        old_meta = meta.read_bytes()
        for blocked in (meta, journal):
            with block_file(blocked):
                reject(root, *ctl, *rename)
            refs = call("refs")["refs"]
            assert "refs/heads/before" in refs and "refs/heads/after" not in refs
            for node in (a, b):
                assert git(node, "rev-parse", "--abbrev-ref", "HEAD") == b"before\n"
        oid = call(*rename)["oid"]
        assert not journal.exists()
        for node in (a, b):
            assert git(node, "rev-parse", "--abbrev-ref", "HEAD") == b"after\n"
        stop(daemon)

    before = repo_state()
    for args in (
        ("--gc",),
        ("--keep-snapshots", "0"),
        ("--prune-snapshots-older-than", "0"),
    ):
        assert b"--state" in reject(root, *offline, *args)
    reject(root, *gc, "--no-workspaces")
    reject(root, *offline, "--gc", "--state", root / "missing")
    with (state / ".giv-state.lock").open("r+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert b"already in use" in reject(root, *gc)
    for name in (
        "meta",
        "staged",
        "conflicts",
        "auto_snaps",
        "pending",
        "prepared",
        "rebase_state",
        "merge_head",
        "cherry_pick_head",
    ):
        path = directory / "stage" / (name + ".json")
        with block_file(path):
            assert path.name.encode() in reject(root, *gc)
    assert repo_state() == before
    run(root, *gc)

    # Crash after publishing the ref batch and updating just one attachment.
    meta.write_bytes(old_meta)
    intent = dict(
        old="refs/heads/before", new="refs/heads/after", oid=oid, workspaces=["a", "b"]
    )
    journal.write_text(json.dumps(intent))
    with mounted(root) as daemon:
        assert not journal.exists()
        for node in (a, b):
            assert git(node, "rev-parse", "--abbrev-ref", "HEAD") == b"after\n"
        for draft, name in records.items():
            assert git(w, "show", draft + ":file") == name.encode()
        call("snap_get", "snapshot=" + manual)
        call("ws_rewind", "name=protect", "snapshot_id=" + auto)
        assert (protect / "file").read_bytes() == b"only copy\n"
        assert git(w, "diff", "--cached") == cached

        # Pruning can race the gap between snapshot publication and ring update.
        race = ws("race")
        start = threading.Barrier(2, timeout=15)

        def prune():
            start.wait()
            call("compact", "gc=true", "keep_snapshots=0")

        with ThreadPoolExecutor(1) as pool:
            for i in range(8):
                (race / "file").write_text(f"safety-{i}")
                pending = pool.submit(prune)
                start.wait()
                git(race, "restore", "file")
                pending.result()
        history = json.loads((directory / "race/auto_snaps.json").read_bytes())
        assert len(history) == 8
        for entry in history:
            call("snap_get", "snapshot=" + entry["snapshot_id"])
        stop(daemon)

    # Also cover a crash before the next ref batch and pre-existing damage
    # from older offline GC. A failed commit must leave all three views intact.
    journal.write_text(
        json.dumps(dict(intent, old=intent["new"], new="refs/heads/unused"))
    )
    for field, value in (("oid", "1" * 40), ("oid", oid), ("size", 123456)):
        staged = json.loads(saved)
        staged["file"][field] = value
        index.write_text(json.dumps(staged))
        damaged = index.read_bytes()
        with mounted(root) as daemon:
            assert not journal.exists()
            assert git(b, "rev-parse", "--abbrev-ref", "HEAD") == b"after\n"
            assert b"staged blob" in reject(w, shim, "commit", "-m", "broken")
            assert git(w, "rev-parse", "HEAD") == git(w, "rev-parse", "stage") == head
            assert index.read_bytes() == damaged
            assert (w / "file").read_text() == "later\n"
            stop(daemon)
    index.write_bytes(saved)
    with mounted(root) as daemon:
        git(w, "commit", "-m", "selected")
        assert git(w, "show", "HEAD:file") == b"staged only\n"
        assert (w / "file").read_text() == "later\n"
        owner = ws("owner", "main")
        move = ("ref_rename", "old=refs/heads/main", "new=refs/heads/trunk")
        if os.geteuid() != 0:
            # Preflight succeeds, then the new workspace metadata cannot be
            # installed after the ref batch. More publications must wait.
            owner_dir = directory / owner.name
            mode = owner_dir.stat().st_mode
            owner_dir.chmod(0o555)
            try:
                assert b"restart givd" in reject(root, *ctl, *move)
                assert journal.is_file()
                assert b"restart givd" in reject(root, *ctl, "ws_create", "name=wait")
            finally:
                owner_dir.chmod(mode)
        else:
            call(*move)
        stop(daemon)
    with mounted(root) as daemon:
        assert not journal.exists()
        assert git(owner, "rev-parse", "--abbrev-ref", "HEAD") == b"trunk\n"
        call("ws_create", "name=follow-default")
        assert (mount / "follow-default/file").read_bytes() == b"base\n"
        stop(daemon)
    bare = root / "bare"
    run(root, GIV, "init", bare)
    run(root, GIV, "compact", "--repo", bare, "--gc", "--no-workspaces")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="giv-maint-") as tmp:
        exercise(Path(tmp))
    print("Maintenance, staged data and ref recovery passed")
