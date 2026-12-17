"""Publication and installation failures on disposable Linux FUSE mounts."""

import errno
import json
import os
from pathlib import Path
import resource
import subprocess
import tempfile
import time

from durability import mounted
from overlay_checks import (
    compact,
    conflict_creation,
    index_paths,
    overlay_paths,
    resolution_recovery,
    restore_recovery,
    rewind_recovery,
    stash_conflicts,
    stash_recovery,
    stash_selection,
)
from reliability import GIT, GIV, run
from transition_checks import block_file


class Repo:
    def __init__(self, root):
        self.root = root
        self.mount = root / "mount"
        self.mount.mkdir()
        self.state = root / "state/ws"
        self.ctl = (GIV, "ctl", "--control", root / "ctl")
        self.shim = root / "git"
        self.shim.symlink_to(GIV)
        seed = root / "seed"
        run(root, GIT, "init", "-q", "-b", "main", seed)
        (seed / "f").write_text("base\n")
        run(seed, GIT, "add", "f")
        run(seed, GIT, "commit", "-qm", "base")
        run(root, GIV, "init", "--from-git", seed, "--copy", root / "repo")

    def rpc(self, *args):
        return json.loads(run(self.root, *self.ctl, *args).stdout)

    def create(self, name, branch, human=True):
        self.rpc(
            "ws_create",
            "name=" + name,
            "branch=" + branch,
            f"human={str(human).lower()}",
        )
        return self.mount / name

    def git(self, ws, *args):
        return run(ws, self.shim, *args).stdout.strip()

    def reject_start(self, message):
        error = run(
            self.root,
            GIV,
            "daemon",
            "--repo",
            self.root / "repo",
            "--state",
            self.root / "state",
            "--control",
            self.root / "bad-ctl",
            self.mount,
            check=False,
        )
        assert error.returncode and message in error.stderr, error
        assert not self.mount.is_mount()


def publication_gap(repo):
    state = repo.state / "w"
    pending, prepared = state / "pending.json", state / "prepared.json"
    with mounted(repo.root):
        w = repo.create("w", "topic")
        base = repo.git(w, "rev-parse", "HEAD")
        (w / "file").write_text("selected")
        repo.git(w, "add", "file")
        (w / "file").write_text("later")
        with block_file(state / "staged.json"):
            error = run(w, repo.shim, "commit", "-m", "first", check=False)
            assert error.returncode and b"published commit" in error.stderr, error
        accepted = repo.git(w, "rev-parse", "topic")
        assert accepted != base
        peer = repo.create("peer", "topic")
        (peer / "other").write_text("second")
        repo.git(peer, "add", "other")
        repo.git(peer, "commit", "-m", "second")
        tip = repo.git(peer, "rev-parse", "HEAD")
        assert tip != accepted

    # Recreate the instant after durable publication but before promotion.
    pending.rename(prepared)
    run(repo.root, GIV, "compact", "--repo", repo.root / "repo", "--compact-meta")
    original = prepared.read_bytes()
    prepared.write_bytes(original + b" ")
    repo.reject_start(b"differs from its receipt")
    assert prepared.read_bytes() == original + b" "
    prepared.write_bytes(original)
    pending.write_bytes(original)
    repo.reject_start(b"both prepared.json and pending.json")
    assert prepared.read_bytes() == pending.read_bytes() == original
    prepared.unlink()
    pending.write_bytes(original + b" ")
    repo.reject_start(b"differs from its receipt")
    pending.write_text(json.dumps(dict(json.loads(original), transaction="missing")))
    repo.reject_start(b"missing publication receipt")
    pending.unlink()
    prepared.write_bytes(original)

    with mounted(repo.root):
        assert repo.git(w, "rev-parse", "HEAD") == accepted
        assert repo.git(w, "show", "HEAD:file") == b"selected"
        assert not repo.git(w, "diff", "--cached")
        assert (w / "file").read_text() == "later"
        assert repo.git(w, "rev-parse", "topic") == tip
        assert not pending.exists() and not prepared.exists()
        (w / "file").write_text("after recovery")
        repo.git(w, "add", "file")

    # An unpublished reset to the same OID must not reuse the old receipt.
    meta = json.loads((state / "meta.json").read_bytes())
    plan = dict(
        transaction="different",
        base=meta["base"],
        root=meta["root"],
        branch="refs/heads/topic",
        mode="reset",
        generation=meta["generation"],
    )
    prepared.write_text(json.dumps(plan))
    with mounted(repo.root):
        assert not prepared.exists()
        assert (w / "file").read_text() == "after recovery"
        assert b"after recovery" in repo.git(w, "diff", "--cached")
        assert repo.git(w, "rev-parse", "topic") == tip
        # Ordinary reset-mode sync leaves staged additions as local files.
        local = repo.create("local", "local")
        (local / "new").write_text("only copy")
        repo.git(local, "add", "new")
        repo.rpc("ws_sync", "name=local", "mode=reset")
        assert not repo.git(local, "diff", "--cached")
        assert (local / "new").read_text() == "only copy"


def reset_cleanup(repo):
    with mounted(repo.root):
        w = repo.create("cleanup", "cleanup")
        outer = w / "outer"
        outer.mkdir()
        target = outer / "file"
        target.write_text("tracked")
        repo.git(w, "add", "-A")
        repo.git(w, "commit", "-m", "nested")
        state = repo.state / w.name
        pending = state / "pending.json"
        if os.geteuid() != 0:
            for shape in ("file", "empty", "subtree"):
                (w / "f").write_text("staged")
                repo.git(w, "add", "f")
                (w / "f").write_text("later")
                target.unlink()
                if shape == "file":
                    target.write_text("edit")
                else:
                    target.mkdir()
                    if shape == "subtree":
                        (target / "only").write_text("mine")
                before = repo.git(w, "ls-files", "-s")
                outer.chmod(0o555)
                try:
                    result = run(w, repo.shim, "reset", "--hard", check=False)
                    assert (
                        result.returncode and b"cannot edit directory" in result.stderr
                    ), result
                    assert (
                        not pending.exists() and not (state / "prepared.json").exists()
                    )
                    assert repo.git(w, "ls-files", "-s") == before
                    assert (w / "f").read_text() == "later"
                    if shape == "file":
                        assert target.read_text() == "edit"
                    elif shape == "subtree":
                        assert (target / "only").read_text() == "mine"
                    else:
                        assert target.is_dir()
                finally:
                    # Preflight must leave the workspace writable through FUSE.
                    outer.chmod(0o755)
                repo.git(w, "reset", "--hard")
                assert target.read_text() == "tracked"
                assert (w / "f").read_text() == "base\n"

        # A backing entry unknown to the live view makes rmdir fail *after*
        # the staged addition was unlinked. The empty directory has no HEAD
        # entry, and the original index will already be gone during replay.
        new = w / "new"
        new.mkdir()
        (new / "added").write_text("staged")
        repo.git(w, "add", "new/added")
        (w / "unrelated").write_text("mine")
        late = state / "upper/new/late"
        late.write_text("unseen")
        assert (new / "added").read_text() == "staged"
        result = run(w, repo.shim, "reset", "--hard", check=False)
        assert result.returncode and b"cannot prune" in result.stderr, result
        assert not (new / "added").exists() and late.read_text() == "unseen"
        assert pending.is_file()
        late.unlink()
    compact(repo)
    with mounted(repo.root):
        assert not new.exists() and not pending.exists()
        assert (w / "unrelated").read_text() == "mine"
        assert not repo.git(w, "diff", "--cached")
        repo.git(w, "add", "unrelated")
        repo.git(w, "commit", "-m", "resumed")
    with mounted(repo.root):
        assert repo.git(w, "show", "HEAD:unrelated") == b"mine"


def interrupted_abort(repo):
    markers = {
        "merge": "merge_head.json",
        "cherry-pick": "cherry_pick_head.json",
        "rebase": "rebase_state.json",
    }
    heads = {}
    with mounted(repo.root):
        for name in ("source", *markers):
            w = repo.create(name, name)
            (w / "f").write_text(name + "\n")
            if name == "source":
                (w / "addition").write_text("in source")
            repo.git(w, "add", "-A")
            repo.git(w, "commit", "-m", name)
            if name == "source":
                continue
            heads[name] = repo.git(w, "rev-parse", "HEAD")
            (w / "untracked").write_text("keep me")
            state = repo.state / name
            error = run(w, repo.shim, name, "source", check=False)
            assert error.returncode and (state / markers[name]).is_file(), error
            assert (w / "addition").exists() and repo.git(w, "ls-files", "-u")
            with block_file(state / "conflicts.json"):
                error = run(w, repo.shim, name, "--abort", check=False)
                assert error.returncode and (state / "pending.json").exists(), error
                assert run(w, repo.shim, "add", "f", check=False).returncode
    with mounted(repo.root):
        for name, marker in markers.items():
            w, state = repo.mount / name, repo.state / name
            assert repo.git(w, "rev-parse", "HEAD") == heads[name]
            assert repo.git(w, "symbolic-ref", "HEAD") == f"refs/heads/{name}".encode()
            assert (w / "f").read_text() == name + "\n"
            assert not (w / "addition").exists()
            assert (w / "untracked").read_text() == "keep me"
            assert (
                not (state / marker).exists() and not (state / "pending.json").exists()
            )
            assert not repo.git(w, "ls-files", "-u") and not repo.git(
                w, "diff", "--cached"
            )


def interrupted_rebase(repo):
    cases = {"continue": b"resolved", "skip": b"upstream"}
    with mounted(repo.root):
        for name in ("upstream", *cases):
            w = repo.create(name, name)
            (w / "f").write_text(name + "\n")
            repo.git(w, "add", "f")
            repo.git(w, "commit", "-m", name)
            if name == "upstream":
                continue
            state = repo.state / name
            assert run(w, repo.shim, "rebase", "upstream", check=False).returncode
            assert repo.git(w, "ls-files", "-u")
            if name == "continue":
                (w / "f").write_text("resolved\n")
                repo.git(w, "add", "f")
            # Fail after the index is cleared but before saving the local HEAD.
            with block_file(state / "meta.json"):
                error = run(w, repo.shim, "rebase", "--" + name, check=False)
                assert error.returncode and (state / "pending.json").is_file(), error
    with mounted(repo.root):
        for name, content in cases.items():
            w, state = repo.mount / name, repo.state / name
            assert repo.git(w, "show", "HEAD:f") == content
            assert not repo.git(w, "ls-files", "-u")
            assert (
                json.loads((state / "rebase_state.json").read_bytes())["current_commit"]
                is None
            )
            # Now interrupt final cleanup after the ref has been published.
            with block_file(state / "conflicts.json"):
                error = run(w, repo.shim, "rebase", "--continue", check=False)
                assert error.returncode and b"published" in error.stderr, error
                assert (state / "pending.json").is_file()
            assert repo.git(w, "show", name + ":f") == content
    with mounted(repo.root):
        for name, content in cases.items():
            w, state = repo.mount / name, repo.state / name
            assert repo.git(w, "show", "HEAD:f") == content
            assert repo.git(w, "rev-parse", "HEAD") == repo.git(w, "rev-parse", name)
            assert repo.git(w, "symbolic-ref", "HEAD") == f"refs/heads/{name}".encode()
            assert not (state / "rebase_state.json").exists()
            assert not (state / "pending.json").exists()


def stack_publication(repo):
    def commit(name, branch):
        w = repo.create(name, branch, human=False)
        (w / name).write_text(name)
        return repo.rpc("ws_commit", "name=" + name, "message=" + name)

    def head(name):
        return repo.rpc("resolve_rev", "workspace=" + name, "rev=HEAD")["oid"]

    def revisions(change):
        return repo.rpc("change_show", "change=" + change["change_id"])["change"][
            "revisions"
        ]

    with mounted(repo.root):
        child = commit("child", "stack")
        onto = commit("onto", "other")
        peer = commit("sibling", "stack")
        target = "onto=" + onto["commit_oid"]

        def sync(change):
            return run(
                repo.root,
                *repo.ctl,
                "stack_sync",
                "change=" + change["change_id"],
                target,
                check=False,
            )

        error = sync(child)
        assert error.returncode and b"CAS mismatch" in error.stderr, error
        assert head("child") == child["commit_oid"] and len(revisions(child)) == 1
        assert repo.rpc("refs")["refs"]["refs/heads/stack"] == peer["commit_oid"]
        assert not (repo.state / "child/prepared.json").exists()

        clean = commit("clean", "clean")
        with block_file(repo.state / "clean/meta.json"):
            error = sync(clean)
            assert error.returncode and b"published" in error.stderr, error
        new = repo.rpc("refs")["refs"]["refs/heads/clean"]
        assert new != clean["commit_oid"] and head("clean") == clean["commit_oid"]
        assert len(revisions(clean)) == 2 and revisions(clean)[-1]["commit_oid"] == new

    with mounted(repo.root):
        assert (
            head("clean") == new and (repo.mount / "clean/onto").read_text() == "onto"
        )
        assert not (repo.state / "clean/pending.json").exists()
        assert (
            not json.loads(sync(clean).stdout)["rebased"] and len(revisions(clean)) == 2
        )
        dirty = commit("dirty", "dirty")
        (repo.mount / "dirty/dirty").write_text("edited")
        assert not json.loads(sync(dirty).stdout)["rebased"][0]["synced_workspace"]
        assert head("dirty") == dirty["commit_oid"] and len(revisions(dirty)) == 2
        assert (repo.mount / "dirty/dirty").read_text() == "edited"


def interrupted_land(repo):
    with mounted(repo.root) as daemon:
        w = repo.create("draft", "draft", human=False)
        (w / "draft").write_text("land me")
        cid = repo.rpc("ws_commit", "name=draft", "message=draft")["change_id"]
        args = (GIV, "land", "--control", repo.root / "ctl", cid)
        journal = repo.root / "repo/meta/events.jsonl"
        before = journal.read_bytes()
        original = repo.rpc("refs")["refs"]["refs/heads/main"]
        limits = resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE)
        try:
            # A standalone ref update fits, but a complete landing does not.
            resource.prlimit(
                daemon.pid, resource.RLIMIT_FSIZE, (len(before) + 240, limits[1])
            )
            result = run(repo.root, *args, check=False)
            assert result.returncode and b"File too large" in result.stderr, result
        finally:
            resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE, limits)
        assert repo.rpc("refs")["refs"]["refs/heads/main"] == original
        assert repo.rpc("change_show", "change=" + cid)["change"]["status"] == "open"
        assert journal.read_bytes() == before
        landed = json.loads(run(repo.root, *args).stdout)
    with mounted(repo.root):
        change = repo.rpc("change_show", "change=" + cid)["change"]
        assert (
            change["status"] == "landed" and change["landed_rev"] == landed["main_rev"]
        )
        assert (
            change["landed_oid"]
            == repo.rpc("refs")["refs"]["refs/heads/main"]
            != original
        )


def rename_attachment_sync(repo):
    state = repo.state / "rename-sync"
    journal = repo.root / "state/ref_rename.json"
    mount, ctl = repo.mount, repo.root / "ctl"

    def attach(pid, trace):
        log = trace.with_suffix(".strace.log").open("wb")
        args = [
            "strace",
            "-f",
            "-qq",
            "-P",
            str(state),
            "-e",
            "trace=fsync",
            "-e",
            "inject=fsync:error=EIO:when=1",
            "-o",
            str(trace),
            "-p",
            str(pid),
        ]
        proc = subprocess.Popen(args, stdout=log, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 10
        while True:
            status = Path(f"/proc/{pid}/status")
            if not status.exists() or "TracerPid:\t0" not in status.read_text():
                return proc, log
            assert proc.poll() is None and time.monotonic() < deadline
            time.sleep(0.01)

    def launch_under_strace(trace):
        ctl.unlink(missing_ok=True)
        log = trace.with_suffix(".daemon.log").open("wb")
        proc = subprocess.Popen(
            [
                "strace",
                "--kill-on-exit",
                "-f",
                "-qq",
                "-P",
                str(state),
                "-e",
                "trace=fsync",
                "-e",
                "inject=fsync:error=EIO:when=1",
                "-o",
                str(trace),
                str(GIV),
                "daemon",
                "--repo",
                str(repo.root / "repo"),
                "--state",
                str(repo.root / "state"),
                "--control",
                str(ctl),
                "--threads",
                "8",
                str(mount),
            ],
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        return proc, log

    first_trace = repo.root / "rename-sync-first.strace"
    with mounted(repo.root) as daemon:
        w = repo.create("rename-sync", "rename-sync")
        peer = repo.create("rename-sync-peer", "rename-sync")
        head = repo.git(w, "rev-parse", "HEAD")
        tracer, log = attach(daemon.pid, first_trace)
        try:
            result = run(w, repo.shim, "branch", "-m", "renamed", check=False)
            assert (
                result.returncode and b"failed to update workspace" in result.stderr
            ), result
            assert journal.is_file()
            meta = json.loads((state / "meta.json").read_bytes())
            assert meta["target_ref"] == "refs/heads/renamed"
            assert repo.git(w, "branch", "--show-current") == b"renamed"
            receipt = json.loads(journal.read_bytes())
            assert receipt["transaction"]
            assert set(receipt["workspaces"]) == {w.name, peer.name}
            for fenced in (w, peer):
                try:
                    (fenced / "blocked").write_text("must not land\n")
                    raise AssertionError(f"{fenced.name} was not fenced")
                except OSError as error:
                    assert error.errno == errno.EROFS, error
            tracer.terminate()
            tracer.wait(timeout=10)
            log.close()
            run(repo.root, *repo.ctl, "shutdown", check=False)
            daemon.wait(timeout=15)
        finally:
            if tracer.poll() is None:
                tracer.kill()
            tracer.wait(timeout=10)
            if not log.closed:
                log.close()

    first = first_trace.read_text()
    assert first.count("INJECTED") == 1, first
    assert journal.is_file()

    # The durable ref rename and disk attachment are already visible. A
    # restart must retry the directory sync before dropping the journal.
    recovery_trace = repo.root / "rename-sync-recovery.strace"
    daemon, log = launch_under_strace(recovery_trace)
    try:
        daemon.wait(timeout=20)
    finally:
        if daemon.poll() is None:
            daemon.kill()
        daemon.wait(timeout=10)
        log.close()
        run(repo.root, "fusermount3", "-uz", mount, check=False)
        assert not mount.is_mount()

    assert daemon.returncode, "recovery swallowed the injected fsync failure"
    recovery = recovery_trace.read_text()
    assert recovery.count("INJECTED") == 1, recovery
    assert journal.is_file()

    with mounted(repo.root):
        assert not journal.exists()
        current = repo.git(w, "branch", "--show-current")
        assert current == b"renamed", current
        assert repo.git(peer, "branch", "--show-current") == b"renamed"
        assert repo.git(w, "rev-parse", "renamed") == head
        (peer / "writable").write_text("workspace attachment is writable\n")
        (w / "after").write_text("writable after recovery\n")
        repo.git(w, "add", "after")
        repo.git(w, "commit", "-m", "after rename recovery")
    with mounted(repo.root):
        assert repo.git(w, "show", "HEAD:after") == b"writable after recovery"
    print("Rename attachment recovery passed injected=2", flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="giv-tx-") as directory:
        repo = Repo(Path(directory))
        for check in (
            publication_gap,
            reset_cleanup,
            interrupted_abort,
            interrupted_rebase,
            stack_publication,
            conflict_creation,
            index_paths,
            overlay_paths,
            stash_recovery,
            stash_selection,
            stash_conflicts,
            rewind_recovery,
            restore_recovery,
            resolution_recovery,
            interrupted_land,
            rename_attachment_sync,
        ):
            check(repo)
            print(f"{check.__name__} passed", flush=True)
