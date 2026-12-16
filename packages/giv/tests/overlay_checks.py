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
    denied = run(w, repo.shim, "add", "f", check=False)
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


def overlay_paths(repo):
    with mounted(repo.root):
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
