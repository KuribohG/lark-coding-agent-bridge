"""Repeated interrupted replay of a partial stash with a complete saved index."""

import argparse
import json
from pathlib import Path
import tempfile
import tarfile

from overlay_checks import compact, interrupt
from replay_io import fail_sync
from transactions import Repo, mounted


def exercise(repo, repeats):
    with mounted(repo.root):
        w = repo.create("partial", "partial")
        (w / "excluded").mkdir()
        (w / "selected").mkdir()
        (w / "selected/f").write_text("base f\n")
        repo.git(w, "add", "selected/f")
        (w / "excluded/q").write_text("base q\n")
        repo.git(w, "add", "excluded/q")
        repo.git(w, "commit", "-m", "base q")
        head = repo.git(w, "rev-parse", "HEAD")
        (w / "f").write_text("older stash\n")
        repo.git(w, "stash", "push")
        older = repo.git(w, "stash", "list")
        (w / "excluded/q").write_text("saved staged q\n")
        repo.git(w, "add", "excluded/q")
        index = repo.git(w, "ls-files", "-s")
        (w / "excluded/q").write_text("outside local q\n")
        (w / "selected/f").write_text("selected working f\n")
        repo.git(w, "stash", "push", "--", "selected/f")
        assert (w / "excluded/q").read_text() == "outside local q\n"
        assert repo.git(w, "ls-files", "-s") == index
        saved = repo.git(w, "stash", "list")
        assert len(saved.splitlines()) == 2
        repo.git(w, "reset", "--hard")
        interrupt(repo, w, "staged.json", repo.shim, "stash", "pop", "--index")
        assert repo.git(w, "stash", "list") == saved

    state = repo.state / w.name
    pending, meta = state / "pending.json", state / "meta.json"
    before = pending.read_bytes(), meta.read_bytes()
    hits = 0
    # Both the selected file and the excluded staged version must survive
    # failed replays. Require syscall evidence for every attempted failure.
    for name in ("selected", "excluded"):
        for fault in ("EIO", "SIGKILL"):
            for attempt in range(repeats):
                print(f"stash replay path={name} fault={fault} attempt={attempt + 1}", flush=True)
                compact(repo)
                fail_sync(repo, state / "upper" / name, "fsync", fault)
                hits += 1
                assert before == (pending.read_bytes(), meta.read_bytes())

    with mounted(repo.root):
        assert not pending.exists()
        assert (w / "selected/f").read_text() == "selected working f\n"
        assert (w / "excluded/q").read_text() == "saved staged q\n"
        assert repo.git(w, "ls-files", "-s") == index
        assert repo.git(w, "stash", "list") == older
        assert repo.git(w, "rev-parse", "HEAD") == head
        assert repo.git(w, "rev-parse", "partial") == head
        repo.git(w, "commit", "-m", "recovered index")
        resumed = repo.git(w, "rev-parse", "HEAD")
        assert repo.git(w, "rev-parse", "HEAD^") == head
    with mounted(repo.root):
        assert repo.git(w, "rev-parse", "HEAD") == resumed
        assert repo.git(w, "stash", "list") == older
        assert repo.git(w, "show", "HEAD:excluded/q") == b"saved staged q"
        assert (w / "selected/f").read_text() == "selected working f\n"
    return hits


def exercise_parent(repo, repeats, sibling):
    with mounted(repo.root):
        w = repo.create("parent", "parent")
        (w / "q").write_text("base q\n")
        repo.git(w, "add", "q")
        repo.git(w, "commit", "-m", "base q")
        head = repo.git(w, "rev-parse", "HEAD")
        (w / "q").write_text("saved parent\n")
        repo.git(w, "add", "q")
        (w / "q").unlink()
        (w / "q").mkdir()
        (w / "q/child").write_text("only child copy\n")
        if sibling:
            (w / "q/keep").write_text("unselected sibling\n")
        interrupt(repo, w, "staged.json", repo.shim, "stash", "push", "-u", "--", "q/child")
        saved = repo.rpc("ws_stash_list", "name=parent")["stashes"]
        assert len(saved) == 1
    state = repo.state / w.name
    pending, meta = state / "pending.json", state / "meta.json"
    before = pending.read_bytes(), meta.read_bytes()
    hits = 0
    for fault in ("EIO", "SIGKILL"):
        for _ in range(repeats):
            compact(repo)
            fail_sync(repo, state / "upper/q" if sibling else state / "upper", "fsync", fault)
            hits += 1
            assert before == (pending.read_bytes(), meta.read_bytes())
    with mounted(repo.root):
        assert not pending.exists()
        assert repo.rpc("ws_stash_list", "name=parent")["stashes"] == saved
        blob = repo.rpc("show_path", "workspace=parent", "rev=" + saved[0]["snapshot_id"], "path=q/child")
        assert bytes.fromhex(blob["data_hex"]) == b"only child copy\n"
        assert repo.git(w, "ls-files") == b"f"
        assert repo.git(w, "diff", "--cached", "--name-status") == b"D\tq"
        assert (w / "q").exists() == sibling
        if sibling:
            assert (w / "q/keep").read_text() == "unselected sibling\n"
        repo.git(w, "commit", "-m", "recovered parent cleanup")
        resumed = repo.git(w, "rev-parse", "HEAD")
        assert repo.git(w, "rev-parse", "HEAD^") == head
    with mounted(repo.root):
        assert repo.git(w, "rev-parse", "HEAD") == resumed
        assert repo.rpc("ws_stash_list", "name=parent")["stashes"] == saved
        if sibling:
            assert (w / "q/keep").read_text() == "unselected sibling\n"
    return hits


def exercise_context(repo, repeats):
    with mounted(repo.root):
        w = repo.create("context", "context")
        base = "".join(f"line {i}\n" for i in range(40))
        (w / "f").write_text(base)
        repo.git(w, "add", "f")
        repo.git(w, "commit", "-m", "context base")
        (w / "older").write_text("retained stash\n")
        repo.git(w, "stash", "push", "-u")
        older = repo.git(w, "stash", "list")
        indexed = base.replace("line 8\n", "staged\n")
        working = indexed.replace("line 16\n", "unstaged\n")
        (w / "f").write_text(indexed)
        repo.git(w, "add", "f")
        (w / "f").write_text(working)
        repo.git(w, "stash", "push")
        saved = repo.git(w, "stash", "list")
        (w / "f").write_text(base.replace("line 32\n", "upstream\n"))
        repo.git(w, "add", "f")
        repo.git(w, "commit", "-m", "new head")
        head = repo.git(w, "rev-parse", "HEAD")
        interrupt(repo, w, "staged.json", repo.shim, "stash", "pop", "--index")
        assert repo.git(w, "stash", "list") == saved
    state = repo.state / w.name
    pending = state / "pending.json"
    before = pending.read_bytes(), (state / "meta.json").read_bytes()
    hits = 0
    for fault in ("EIO", "SIGKILL"):
        for _ in range(repeats):
            compact(repo)
            fail_sync(repo, state / "upper", "fsync", fault)
            hits += 1
            assert before == (pending.read_bytes(), (state / "meta.json").read_bytes())
    for _ in range(2):
        with mounted(repo.root):
            assert not pending.exists()
            assert repo.git(w, "rev-parse", "HEAD") == head
            assert repo.git(w, "rev-parse", "context") == head
            assert repo.git(w, "stash", "list") == older
            assert (w / "f").read_text() == working.replace("line 32\n", "upstream\n")
            assert repo.git(w, "show", ":f") == indexed.replace("line 32\n", "upstream\n").encode().rstrip(b"\n")
    with mounted(repo.root):
        repo.git(w, "commit", "-m", "recovered contextual index")
        assert repo.git(w, "rev-parse", "HEAD^") == head
    return hits


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repeats", type=int, default=2)
    parser.add_argument("--artifact-dir", type=Path)
    args = parser.parse_args()
    if args.repeats < 2:
        parser.error("at least two consecutive failures are required")
    if args.artifact_dir:
        args.artifact_dir.mkdir(parents=True, exist_ok=True)
    hits = 0
    cases = [("context", lambda repo: exercise_context(repo, args.repeats)),
             ("pop", lambda repo: exercise(repo, args.repeats)),
             ("parent-prune", lambda repo: exercise_parent(repo, args.repeats, False)),
             ("parent-sibling", lambda repo: exercise_parent(repo, args.repeats, True))]
    for name, case in cases:
        with tempfile.TemporaryDirectory(prefix="sr-") as td:
            root = Path(td)
            try:
                hits += case(Repo(root))
            finally:
                if args.artifact_dir:
                    with tarfile.open(args.artifact_dir / (name + "-raw.tar.gz"), "w:gz") as tf:
                        for part in ("seed", "repo", "state"):
                            if (root / part).exists():
                                tf.add(root / part, arcname=part)
    assert hits == args.repeats * 10
    print(json.dumps({"passed": True, "injected": hits, "repeats": args.repeats}), flush=True)


if __name__ == "__main__":
    main()
