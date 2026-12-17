"""Recovery at the boundaries between files, index and operation markers."""

import resource

from durability import mounted
from reliability import GIV, run
from transition_checks import block_file


def interrupt(repo, w, record, *cmd):
    state = repo.state / w.name
    with block_file(state / record):
        error = run(w, *cmd, check=False)
        assert error.returncode and (state / "pending.json").is_file(), error
    denied = run(
        w, *repo.ctl, "ws_restore", "name=" + w.name, 'paths=["f"]', check=False
    )
    assert denied.returncode and b"restart givd" in denied.stderr, denied
    return error


def compact(repo):
    run(
        repo.root,
        GIV,
        "compact",
        "--repo",
        repo.root / "repo",
        "--state",
        repo.root / "state",
        "--gc",
        "--compact-meta",
        "--keep-snapshots",
        "0",
        "--grace-secs",
        "0",
    )


def conflict_creation(repo):
    cases = {
        "merge": "merge_head.json",
        "cherry-pick": "cherry_pick_head.json",
        "rebase": "rebase_state.json",
    }
    with mounted(repo.root):
        for name in ("incoming", *cases):
            branch = "tx-" + name
            w = repo.create(branch, branch)
            (w / "f").write_text(name + "\n")
            if name == "incoming":
                (w / "addition").write_text("clean incoming file")
            repo.git(w, "add", "-A")
            repo.git(w, "commit", "-m", name)
            if name == "incoming":
                continue
            (w / "local").write_text("unrelated")
            # Rebase reads its marker before starting. Interrupt the preceding conflict write.
            block = "conflicts.json" if name == "rebase" else cases[name]
            interrupt(repo, w, block, repo.shim, name, "tx-incoming")
        w = repo.create("tx-sync", "tx-sync")
        (w / "f").write_text("local sync\n")
        interrupt(
            repo,
            w,
            "conflicts.json",
            *repo.ctl,
            "ws_sync",
            "name=tx-sync",
            "mode=merge",
            "target=tx-incoming",
        )
        w = repo.create("tx-clean", "tx-clean")
        interrupt(
            repo,
            w,
            "staged.json",
            repo.shim,
            "cherry-pick",
            "--no-commit",
            "tx-incoming",
        )
    # No marker points at the generated conflict text. The plan must keep it alive.
    compact(repo)
    with mounted(repo.root):
        for name, marker in cases.items():
            w = repo.mount / ("tx-" + name)
            assert (repo.state / w.name / marker).is_file()
            assert not (repo.state / w.name / "pending.json").exists()
            assert b"f" in repo.git(w, "ls-files", "-u")
            assert "<<<<<<<" in (w / "f").read_text()
            assert (w / "addition").read_text() == "clean incoming file"
            if name != "rebase":
                assert b"addition" in repo.git(w, "diff", "--cached")
            repo.git(w, name, "--abort")
            assert (w / "f").read_text() == name + "\n"
            assert (w / "local").read_text() == "unrelated"
            assert not (w / "addition").exists()
        w = repo.mount / "tx-sync"
        assert repo.git(w, "rev-parse", "HEAD") == repo.git(
            w, "rev-parse", "tx-incoming"
        )
        assert repo.git(w, "ls-files", "-u") and b"local sync" in (w / "f").read_bytes()
        w = repo.mount / "tx-clean"
        assert (w / "addition").is_file() and b"addition" in repo.git(
            w, "diff", "--cached"
        )
        assert repo.git(w, "show", "HEAD:f") == b"base"


def stash_recovery(repo):
    def stashes(w):
        return repo.rpc("ws_stash_list", "name=" + w.name)["stashes"]

    with mounted(repo.root) as daemon:
        w = repo.create("tx-save", "tx-save")
        (w / "f").write_text("index\n")
        repo.git(w, "add", "f")
        (w / "f").write_text("working\n")
        staged = repo.git(w, "diff", "--cached")
        journal = repo.root / "repo/meta/events.jsonl"
        before = journal.read_bytes()
        limits = resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE)
        try:
            # The first snapshot fits but its index and the stash entry do not.
            resource.prlimit(
                daemon.pid, resource.RLIMIT_FSIZE, (len(before) + 700, limits[1])
            )
            result = run(w, repo.shim, "stash", "push", check=False)
            assert result.returncode and b"File too large" in result.stderr, result
        finally:
            resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE, limits)
        assert journal.read_bytes() == before and not stashes(w)
        assert (w / "f").read_text() == "working\n" and repo.git(
            w, "diff", "--cached"
        ) == staged
        err = interrupt(repo, w, "staged.json", repo.shim, "stash", "push")
        assert b"published stash" in err.stderr
        saved = stashes(w)
        assert len(saved) == 1
    # Reconstruct a crash after repository publication, before local promotion.
    state = repo.state / w.name
    (state / "pending.json").rename(state / "prepared.json")
    compact(repo)
    with mounted(repo.root):
        assert stashes(w) == saved
        assert (w / "f").read_text() == "base\n" and not repo.git(w, "diff", "--cached")
        interrupt(repo, w, "staged.json", repo.shim, "stash", "pop", "--index")
        assert stashes(w) == saved
    with mounted(repo.root):
        assert not stashes(w)
        assert (w / "f").read_text() == "working\n" and repo.git(
            w, "diff", "--cached"
        ) == staged
        repo.git(w, "stash", "push")
        (w / "f").write_text("independent\n")
        saved = stashes(w)
        error = run(w, repo.shim, "stash", "pop", check=False)
        assert error.returncode == 128 and b"local changes" in error.stderr, error
        assert stashes(w) == saved and not repo.git(w, "ls-files", "-u")
        assert (w / "f").read_text() == "independent\n"
        assert not (repo.state / w.name / "pending.json").exists()
        # A real merge conflict requires a changed index; unstaged bytes
        # above must be protected before any replay intent is published.
        repo.git(w, "add", "f")
        interrupt(repo, w, "conflicts.json", repo.shim, "stash", "pop")
    with mounted(repo.root):
        assert len(stashes(w)) == 1 and repo.git(w, "ls-files", "-u")
        assert "<<<<<<<" in (w / "f").read_text()
        w = repo.create("tx-pop", "tx-pop")
        (w / "f").write_text("older")
        repo.git(w, "stash", "push")
        older = stashes(w)
        (w / "f").write_text("latest")
        repo.git(w, "stash", "push")
        # Interruption after dropping the exact ID must never pop the next entry.
        interrupt(repo, w, "meta.json", repo.shim, "stash", "pop")
        assert stashes(w) == older
    compact(repo)
    with mounted(repo.root):
        assert stashes(w) == older
        assert (w / "f").read_text() == "latest"


def stash_selection(repo):
    with mounted(repo.root):
        a = repo.create("stash-a", "stash-a")
        b = repo.create("stash-b", "stash-b")
        (a / "f").write_text("from a")
        repo.git(a, "stash", "push")
        saved = repo.git(a, "stash", "list")
        assert saved and not repo.git(b, "stash", "list")
    with mounted(repo.root):
        for spec in ([], ["stash@{1}"]):
            if spec:
                (b / "f").write_text("from b")
                repo.git(b, "stash", "push")
            local = repo.git(b, "stash", "list")
            for action in ("apply", "pop", "drop"):
                error = run(b, repo.shim, "stash", action, *spec, check=False)
                assert error.returncode and b"stash not found" in error.stderr, error
                assert (b / "f").read_text() == "base\n"
                assert repo.git(b, "stash", "list") == local
                assert repo.git(a, "stash", "list") == saved
        repo.git(b, "stash", "pop")
        assert (b / "f").read_text() == "from b"

        # Restore a deletion and a new file with distinct index/worktree bytes.
        for restore in (False, True):
            name = f"stash-index-{int(restore)}"
            w = repo.create(name, name)
            (w / "f").unlink()
            (w / "new").write_text("staged")
            repo.git(w, "add", "-A")
            index = repo.git(w, "ls-files", "-s")
            (w / "new").write_text("working")
            repo.git(w, "stash", "push")
            repo.git(w, "stash", "pop", *(["--index"] if restore else []))
            assert not (w / "f").exists() and not repo.git(w, "stash", "list")
            assert (w / "new").read_text() == "working"
            if restore:
                assert repo.git(w, "ls-files", "-s") == index
            else:
                assert repo.git(w, "ls-files") == b"f\nnew"
                assert not repo.git(w, "diff", "--", "new")

        for tracked in (False, True):
            name = f"stash-collision-{int(tracked)}"
            w = repo.create(name, name)
            (w / "new").write_text("saved")
            if tracked:
                repo.git(w, "add", "new")
            repo.git(w, "stash", "push", "-u")
            (w / "new").write_text("local")
            error = run(w, repo.shim, "stash", "pop", check=False)
            assert error.returncode and repo.git(w, "stash", "list")
            assert (w / "new").read_text() == "local"
            assert not repo.git(w, "ls-files", "-u")


def stash_conflicts(repo):
    with mounted(repo.root):
        # The suffix of a conflict backup can exceed the filesystem limit.
        # Reject it before journaling so recovery never replays an invalid name.
        long = repo.create("stash-long", "stash-long")
        path = long / ("l" * 245)
        path.symlink_to("target")
        repo.git(long, "add", "-A")
        path.unlink()
        path.write_text("regular")
        repo.git(long, "stash", "push", "--keep-index")
        error = run(long, repo.shim, "stash", "pop", check=False)
        assert error.returncode and b"File name too long" in error.stderr, error
        assert path.is_symlink() and repo.git(long, "stash", "list")
        assert not (repo.state / long.name / "pending.json").exists()

        w = repo.create("stash-split", "stash-split")
        (w / "f").unlink()
        (w / "f").symlink_to("target")
        (w / "clean").write_text("staged")
        repo.git(w, "add", "-A")
        index = repo.git(w, "ls-files", "-s")
        repo.git(w, "stash", "push", "--keep-index")
        repo.git(w, "stash", "pop", "--index")
        assert repo.git(w, "ls-files", "-s") == index
        assert not repo.git(w, "stash", "list")
        (w / "f").unlink()
        (w / "f").write_text("regular\n")
        repo.git(w, "stash", "push", "--keep-index")
        (w / "f~Stashed changes").write_text("existing")
        error = run(w, repo.shim, "stash", "pop", check=False)
        assert error.returncode and b"untracked" in error.stderr, error
        assert repo.git(w, "ls-files", "-s") == index
        assert repo.git(w, "stash", "list")
        repo.git(w, "add", "f~Stashed changes")
        interrupt(repo, w, "conflicts.json", repo.shim, "stash", "pop")
    with mounted(repo.root):
        assert (w / "f").is_symlink() and str((w / "f").readlink()) == "target"
        assert (w / "f~Stashed changes").read_text() == "existing"
        assert (w / "f~Stashed changes_0").read_text() == "regular\n"
        assert repo.git(w, "stash", "list")
        rows = repo.git(w, "ls-files", "-s").splitlines()
        assert [row.split(b" ", 2)[2] for row in rows] == [
            b"0\tclean",
            b"2\tf",
            b"0\tf~Stashed changes",
            b"1\tf~Stashed changes_0",
            b"3\tf~Stashed changes_0",
        ]
        assert repo.git(w, "ls-files", "-u").splitlines() == rows[1:2] + rows[3:]


def index_paths(repo):
    with mounted(repo.root):
        w = repo.create("tx-index-shapes", "tx-index-shapes")
        f = w / "f"
        f.unlink()
        f.mkdir()
        (f / "a").write_text("a")
        (f / "b").write_text("b")
        repo.git(w, "add", "-u")
        assert not repo.git(w, "ls-files")
        repo.git(w, "add", "f/a", "f/b")
        repo.git(w, "stash", "push")
        interrupt(repo, w, "meta.json", repo.shim, "stash", "pop")
    compact(repo)
    with mounted(repo.root):
        assert not repo.git(w, "stash", "list")
        assert repo.git(w, "ls-files") == b"f/a\nf/b"
        assert (f / "a").read_text() == "a" and (f / "b").read_text() == "b"
        repo.git(w, "commit", "-m", "directory")
        # The index can hold a file while the worktree holds a directory.
        # Replay both sides without resurrecting the file over its children.
        (f / "a").unlink()
        (f / "b").unlink()
        f.rmdir()
        f.write_text("staged file")
        repo.git(w, "add", "-A")
        staged = repo.git(w, "ls-files", "-s")
        f.unlink()
        f.mkdir()
        (f / "a").write_text("changed")
        (f / "new").write_text("only copy")
        repo.git(w, "stash", "push", "-u")
        error = run(w, repo.shim, "stash", "pop", check=False)
        assert error.returncode and b"--index" in error.stderr, error
        assert (f / "a").read_text() == "a" and repo.git(w, "stash", "list")
        interrupt(repo, w, "meta.json", repo.shim, "stash", "pop", "--index")
    with mounted(repo.root):
        assert not repo.git(w, "stash", "list")
        assert repo.git(w, "ls-files", "-s") == staged
        assert (f / "a").read_text() == "changed" and not (f / "b").exists()
        assert (f / "new").read_text() == "only copy"
        (f / "new").unlink()
        repo.git(w, "reset", "--hard", "HEAD")
        (f / "a").unlink()
        (f / "b").unlink()
        f.rmdir()
        f.write_text("only copy")
        # The untracked file would prevent revealing either tracked child.
        error = run(w, repo.shim, "stash", "push", check=False)
        assert error.returncode and not repo.git(w, "stash", "list"), error
        assert f.read_text() == "only copy"
        repo.git(w, "add", "-N", "f/a")
        assert repo.git(w, "ls-files") == b"f/b"
        repo.git(w, "add", "-A")
        repo.git(w, "stash", "push")
        repo.git(w, "stash", "pop")
        assert repo.git(w, "ls-files") == b"f"
        for cmd in (("restore", "--staged"), ("reset", "HEAD"), ("unstage",)):
            if cmd == ("unstage",):
                run(w, GIV, "unstage", "f/a")
            else:
                repo.git(w, *cmd, "--", "f/a")
            assert repo.git(w, "ls-files") == b"f/a"
            assert f.read_text() == "only copy"
            repo.git(w, "add", "f")
            assert repo.git(w, "ls-files") == b"f"
    with mounted(repo.root):
        assert repo.git(w, "ls-files") == b"f"
        repo.git(w, "commit", "-m", "single file")
        assert repo.git(w, "show", "HEAD:f") == b"only copy"


def overlay_paths(repo):
    with mounted(repo.root):
        w = repo.create("tx-index-directory", "tx-index-directory")
        (w / "new").write_text("staged")
        repo.git(w, "add", "new")
        index = repo.git(w, "ls-files", "-s")
        head = repo.git(w, "rev-parse", "HEAD")
        (w / "new").unlink()
        (w / "new").mkdir()
        (w / "new/kid").write_text("untracked")
        (w / "f").write_text("also modified")
        error = run(w, repo.shim, "commit", "-m", "partial", "--", ".", check=False)
        assert error.returncode
        assert repo.git(w, "ls-files", "-s") == index
        assert repo.git(w, "rev-parse", "HEAD") == head
        assert (w / "new/kid").read_text() == "untracked"
        assert b"?? new/" not in repo.git(w, "status", "--porcelain")
        assert b"?? new/kid" in repo.git(w, "status", "--porcelain", "-uall")

        source = repo.create("tx-shape", "tx-shape")
        (source / "f").unlink()
        (source / "f").mkdir()
        (source / "f/sub").write_text("child\n")
        (source / "added").write_text("incoming")
        repo.git(source, "add", "-A")
        repo.git(source, "commit", "-m", "file to directory")

        w = repo.create("tx-blocked", "tx-blocked")
        (w / "added").write_text("only copy")
        cmd = (repo.shim, "cherry-pick", "--no-commit", "tx-shape")
        error = run(w, *cmd, check=False)
        assert error.returncode and b"untracked" in error.stderr, error
        assert (w / "f").read_text() == "base\n" and (
            w / "added"
        ).read_text() == "only copy"
        assert not repo.git(w, "diff", "--cached")
        assert not (repo.state / w.name / "pending.json").exists()

        # Removing only the children leaves an empty upper directory
        # shadowing the original lower file, even when status looks clean.
        for name in ("tx-reveal-stash", "tx-reveal-rewind"):
            reveal = repo.create(name, name)
            (reveal / "other").write_text("other")
            sid = repo.rpc("ws_snap", "name=" + name)["snapshot"]["id"]
            (reveal / "f").unlink()
            (reveal / "f/sub").mkdir(parents=True)
            (reveal / "f/sub/file").write_text("nested")
            repo.git(reveal, "add", "-A")
            if name.endswith("stash"):
                interrupt(repo, reveal, "staged.json", repo.shim, "stash", "push")
            else:
                interrupt(
                    repo,
                    reveal,
                    "meta.json",
                    *repo.ctl,
                    "ws_rewind",
                    "name=" + name,
                    "snapshot=" + sid,
                    'paths=["f"]',
                )
            assert (reveal / "f").read_text() == "base\n"

        w = repo.create("tx-directory", "tx-directory")
        interrupt(repo, w, "meta.json", *cmd)
        assert (w / "f/sub").read_text() == "child\n"
        # Replay the inverse transition on the source as well.
        interrupt(
            repo,
            source,
            "meta.json",
            *repo.ctl,
            "ws_revert",
            "name=tx-shape",
            "rev=HEAD",
            "no_commit=true",
        )
    with mounted(repo.root):
        for name in ("tx-reveal-stash", "tx-reveal-rewind"):
            assert (repo.mount / name / "f").read_text() == "base\n"
        assert (w / "f/sub").read_text() == "child\n"
        assert b"f/sub" in repo.git(w, "diff", "--cached")
        assert (source / "f").read_text() == "base\n"
        assert not (source / "added").exists()
        assert not (repo.state / source.name / "pending.json").exists()


def rewind_recovery(repo):
    with mounted(repo.root):
        for partial in (False, True):
            name = "tx-part" if partial else "tx-full"
            w = repo.create(name, name)
            (w / "f").write_text("target\n")
            (w / "tool").write_text("executable")
            (w / "tool").chmod(0o755)
            (w / "link").symlink_to("tool")
            sid = repo.rpc("ws_snap", "name=" + name)["snapshot"]["id"]
            (w / "tool").unlink()
            (w / "link").unlink()
            (w / "f").write_text("selected\n")
            repo.git(w, "add", "f")
            (w / "f").write_text("later\n")
            (w / "unrelated").write_text("keep")
            args = ["ws_rewind", "name=" + name, "snapshot=" + sid]
            if partial:
                args.append('paths=["f"]')
            interrupt(
                repo, w, "meta.json" if partial else "staged.json", *repo.ctl, *args
            )
    compact(repo)
    with mounted(repo.root):
        for name in ("tx-part", "tx-full"):
            w = repo.mount / name
            assert not (repo.state / name / "pending.json").exists()
            assert (w / "f").read_text() == "target\n"
            assert (w / "unrelated").read_text() == "keep"
            if name == "tx-part":
                assert not (w / "link").is_symlink() and not (w / "tool").exists()
                assert b"selected" in repo.git(w, "diff", "--cached")
            else:
                assert (w / "link").is_symlink() and (
                    w / "link"
                ).read_text() == "executable"
                assert (w / "tool").stat().st_mode & 0o111
                assert not repo.git(w, "diff", "--cached")
            (w / "f").write_text("after recovery\n")
    with mounted(repo.root):
        for name in ("tx-part", "tx-full"):
            assert (repo.mount / name / "f").read_text() == "after recovery\n"


def restore_recovery(repo):
    with mounted(repo.root) as daemon:
        w = repo.create("tx-restore", "tx-restore")
        (w / "f").write_text("staged\n")
        large = b"z" * (4 << 20)
        (w / "z").write_bytes(large)
        repo.git(w, "add", "f", "z")
        (w / "f").write_text("manual\n")
        (w / "z").write_text("later\n")
        (w / "untouched").write_text("local")
        before = repo.git(w, "ls-files", "-s")
        # Fail the second write after the first file has already been replaced.
        limits = resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE)
        try:
            resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE, (2 << 20, limits[1]))
            result = run(w, repo.shim, "restore", "f", "z", check=False)
            assert result.returncode and b"File too large" in result.stderr, result
        finally:
            resource.prlimit(daemon.pid, resource.RLIMIT_FSIZE, limits)
        pending = repo.state / w.name / "pending.json"
        assert pending.stat().st_size < 4096
        assert (w / "f").read_text() == "staged\n"
        assert (w / "z").read_text() == "later\n"
        assert b"restart givd" in run(w, repo.shim, "add", "f", check=False).stderr
    compact(repo)
    with mounted(repo.root):
        assert not pending.exists() and (w / "z").read_bytes() == large
        assert (w / "f").read_text() == "staged\n"
        assert (w / "untouched").read_text() == "local"
        assert repo.git(w, "ls-files", "-s") == before
        (w / "f").write_text("worktree only\n")
        interrupt(repo, w, "meta.json", repo.shim, "restore", "--staged", "f")
    with mounted(repo.root):
        assert (w / "f").read_text() == "worktree only\n"
        assert not repo.git(w, "diff", "--cached", "--", "f")
        assert b"z" in repo.git(w, "ls-files", "-s", "z")
        assert not pending.exists()


def resolution_recovery(repo):
    names = ("restore", "ours", "theirs", "merged", "add", "automatic")
    with mounted(repo.root):
        source = repo.create("tx-sides", "tx-sides")
        (source / "f").write_text("incoming\n")
        (source / "f").chmod(0o755)
        (source / "other").write_text("remote\n")
        repo.git(source, "add", "-A")
        repo.git(source, "commit", "-m", "incoming")
        for side in names:
            name = "tx-select-" + side
            w = repo.create(name, name, human=side != "automatic")
            (w / "f").write_text("ours\n")
            (w / "other").write_text("local\n")
            if side == "automatic":
                repo.rpc("ws_commit", "name=" + name, "message=" + name)
                result = repo.rpc("ws_merge", "name=" + name, "rev=tx-sides")
                assert result["conflicts"]
            else:
                repo.git(w, "add", "-A")
                repo.git(w, "commit", "-m", name)
                error = run(w, repo.shim, "merge", "tx-sides", check=False)
                assert error.returncode and repo.git(w, "ls-files", "-u"), error
            state = repo.state / name
            if side == "restore":
                cmd = (repo.shim, "restore", "-SW", "--source=tx-sides", "f")
            elif side == "add":
                cmd = (repo.shim, "add", "f")
            else:
                cmd = (
                    *repo.ctl,
                    "ws_resolve",
                    "name=" + name,
                    'paths=["f", "f"]',
                    "side=" + ("theirs" if side == "automatic" else side),
                )
            if side in ("merged", "add"):
                error = run(w, *cmd, check=False)
                assert error.returncode and b"markers" in error.stderr
            (w / "f").write_text("manual\n")
            (w / "f").chmod(0o644)
            if side in ("restore", "theirs"):
                record = "conflicts.json" if side == "restore" else "staged.json"
                with block_file(state / record):
                    assert run(w, *cmd, check=False).returncode
                assert (w / "f").read_text() == "manual\n"
                assert not (state / "pending.json").exists()
            if side == "add":
                repo.git(w, "add", "--dry-run", "f")
                assert repo.git(w, "ls-files", "-u", "--", "f")
            interrupt(repo, w, "meta.json", *cmd)
    compact(repo)
    with mounted(repo.root):
        for side in names:
            name = "tx-select-" + side
            w = repo.mount / name
            assert not (repo.state / name / "pending.json").exists()
            expected = {"merged": "manual", "add": "manual", "ours": "ours"}.get(
                side, "incoming"
            )
            assert (w / "f").read_text() == expected + "\n"
            assert bool((w / "f").stat().st_mode & 0o111) == (expected == "incoming"), (
                side,
                oct((w / "f").stat().st_mode),
            )
            assert not repo.git(w, "ls-files", "-u", "--", "f")
            assert repo.git(w, "ls-files", "-u", "--", "other")
            cached = repo.git(w, "diff", "--cached", "--", "f")
            if side in ("ours", "automatic"):
                assert not cached, cached
            else:
                assert ("+" + expected).encode() in cached, cached
            if side != "automatic":
                repo.git(w, "merge", "--abort")
                assert (w / "f").read_text() == "ours\n"
