"""Differential Git/GIV state transitions for reset, stash, rename and modes.

Run with GIV=/absolute/path/to/giv python3 tests/git_transition_cases.py.
The reference executable is selected through PATH (including GIT_EXEC_PATH when
using a built Git tree), so the same cases can be checked against multiple Git
releases without changing expectations.
"""

import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import tempfile

from durability import mounted
from reliability import GIT, GIV, run


def make_seed(root):
    seed = root / "seed"
    run(root, GIT, "init", "-q", "-b", "main", seed)
    (seed / "f").write_text("f-base\n")
    (seed / "a.c").write_text("a-base\n")
    (seed / "b.c").write_text("b-base\n")
    (seed / "note.txt").write_text("note-base\n")
    (seed / "clean.txt").write_text("clean\n")
    (seed / "show").write_text("show-base\n")
    (seed / "clear").write_text("clear-base\n")
    (seed / "exec.sh").write_text("#!/bin/sh\necho base\n")
    (seed / "exec.sh").chmod(0o755)
    (seed / "link").symlink_to("f")
    (seed / "dir").mkdir()
    (seed / "dir/one").write_text("one\n")
    (seed / "dir/two.c").write_text("two\n")
    run(seed, GIT, "add", "-A")
    run(seed, GIT, "commit", "-m", "base")
    run(root, GIV, "init", "--from-git", seed, "--ref", "main", "--copy", root / "repo")
    (root / "mount").mkdir()
    (root / "git").symlink_to(GIV)
    return seed


def create_workspace(root, name):
    run(
        root,
        GIV,
        "ctl",
        "--control",
        root / "ctl",
        "ws_create",
        "name=" + name,
        "base=main",
        "branch=" + name,
        "human=true",
    )
    return root / "mount" / name


def worktree(root):
    result = {}
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root).as_posix()
        if rel in (".git", ".giv", ".giv-ws") or rel.startswith((".git/", ".giv/")):
            continue
        mode = path.lstat().st_mode
        if path.is_symlink():
            result[rel] = ("link", os.readlink(path))
        elif path.is_dir():
            result[rel] = ("dir",)
        else:
            result[rel] = ("file", bool(mode & 0o111), path.read_bytes())
    return result


def snapshot(root, exe):
    return {
        "worktree": worktree(root),
        "index": sorted(run(root, exe, "ls-files", "-s").stdout.splitlines()),
        "tree": sorted(run(root, exe, "ls-tree", "-r", "HEAD").stdout.splitlines()),
        "head": run(root, exe, "rev-parse", "HEAD").stdout,
        "stashes": len(run(root, exe, "stash", "list").stdout.splitlines()),
        "cached": run(root, exe, "diff", "--cached", "--name-status").stdout,
        "cached_exit": run(root, exe, "diff", "--cached", "--quiet", check=False).returncode,
    }


def run_pair(root, seed, name, setup, commands, cwd=None):
    reference = root / "refs" / name
    reference.parent.mkdir(exist_ok=True)
    run(root, GIT, "clone", "-q", seed, reference)
    workspace = create_workspace(root, name)
    pair = ((reference, GIT), (workspace, root / "git"))
    for target, exe in pair:
        setup(target, exe)
    for command in commands:
        results = [
            run(target / cwd if cwd else target, exe, *command, check=False)
            for target, exe in pair
        ]
        compatible_exit = results[0].returncode == results[1].returncode
        # Git 2.43 reports 1 for an unmatched path-limited stash pathspec,
        # while Git 2.56 reports 128. GIV keeps a stable nonzero status.
        if command[:2] == ("stash", "push"):
            compatible_exit = (
                results[0].returncode in (0, 1, 128)
                and results[1].returncode in (0, 1, 128)
                and bool(results[0].returncode) == bool(results[1].returncode)
            )
        assert compatible_exit, (
            name,
            command,
            results[0].returncode,
            results[0].stderr[:400],
            results[1].returncode,
            results[1].stderr[:400],
        )
        expected, actual = [snapshot(target, exe) for target, exe in pair]
        assert actual == expected, (name, command, expected, actual)


def assert_rejected_without_mutation(root, name, setup, command):
    workspace = create_workspace(root, name)
    setup(workspace, root / "git")
    before = snapshot(workspace, root / "git")
    result = run(workspace, root / "git", *command, check=False)
    assert result.returncode, (name, command, result)
    assert snapshot(workspace, root / "git") == before, (name, command)


def staged(root, exe, path, text):
    (root / path).write_text(text)
    run(root, exe, "add", path)


def main(storage_dir=None):
    with ExitStack() as stack:
        root = Path(
            stack.enter_context(
                tempfile.TemporaryDirectory(prefix="giv-git-transition-")
            )
        )
        if storage_dir is not None:
            backing = Path(
                stack.enter_context(
                    tempfile.TemporaryDirectory(
                        prefix="giv-git-transition-backing-",
                        dir=storage_dir.resolve(),
                    )
                )
            )
            for part in ("repo", "state", "seed"):
                (backing / part).mkdir()
                (root / part).symlink_to(backing / part, target_is_directory=True)
        seed = make_seed(root)

        with mounted(root):

            def both_modified(target, exe):
                (target / "a.c").write_text("a-edit\n")
                (target / "note.txt").write_text("note-edit\n")

            run_pair(root, seed, "stash-default", both_modified, [("stash",), ("stash", "pop")])
            run_pair(root, seed, "stash-option-default", both_modified, [("stash", "-u"), ("stash", "pop")])
            run_pair(
                root,
                seed,
                "stash-glob",
                both_modified,
                [("stash", "push", "--", "*.c"), ("stash", "pop")],
            )
            run_pair(
                root,
                seed,
                "stash-exclude",
                both_modified,
                [
                    ("stash", "push", "--", ".", ":(exclude)note.txt"),
                    ("stash", "pop", "--index"),
                ],
            )
            run_pair(
                root,
                seed,
                "stash-exclude-only",
                both_modified,
                [("stash", "push", "--", ":(exclude)a.c"), ("stash", "pop")],
            )
            run_pair(
                root,
                seed,
                "stash-positive-then-excluded",
                both_modified,
                [("stash", "push", "--", "a.c", ":(exclude)a.c")],
            )
            run_pair(
                root,
                seed,
                "stash-exclude-all",
                both_modified,
                [("stash", "push", "--", ".", ":(exclude)*")],
            )

            def dir_modified(target, exe):
                (target / "dir/two.c").write_text("dir-edit\n")

            run_pair(
                root,
                seed,
                "stash-dir-glob",
                dir_modified,
                [("stash", "push", "--", "dir/*.c"), ("stash", "pop")],
            )

            def untracked_log(target, exe):
                (target / "new.log").write_text("new\n")

            run_pair(
                root,
                seed,
                "stash-untracked-glob",
                untracked_log,
                [("stash", "push", "-u", "--", "*.log"), ("stash", "pop")],
            )

            def both_c_modified(target, exe):
                (target / "a.c").write_text("a-edit\n")
                (target / "dir/two.c").write_text("two-edit\n")

            run_pair(
                root,
                seed,
                "stash-subdir-glob",
                both_c_modified,
                [("stash", "push", "--", "*.c"), ("stash", "pop")],
                cwd="dir",
            )

            def clean_selection(target, exe):
                (target / "note.txt").write_text("note-edit\n")

            run_pair(
                root,
                seed,
                "stash-clean-selection",
                clean_selection,
                [("stash", "push", "--", "clean.txt")],
            )
            run_pair(
                root,
                seed,
                "stash-missing-selection",
                clean_selection,
                [("stash", "push", "--", "missing.txt")],
            )

            def remove_tracked(target, exe):
                run(target, exe, "rm", "f")

            run_pair(
                root,
                seed,
                "stash-staged-delete-path",
                remove_tracked,
                [("stash", "push", "--", "f")],
            )

            def staged_mode(target, exe):
                (target / "f").chmod(0o755)
                run(target, exe, "add", "f")

            run_pair(
                root,
                seed,
                "stash-keep-index-mode",
                staged_mode,
                [
                    ("stash", "push", "--keep-index", "--", "f"),
                    ("stash", "pop", "--index"),
                ],
            )

            def modify_show(target, exe):
                (target / "show").write_text("show-edit\n")

            assert_rejected_without_mutation(
                root,
                "stash-show-no-mutation",
                modify_show,
                ("stash", "show"),
            )
            run_pair(
                root,
                seed,
                "stash-unknown-no-mutation",
                modify_show,
                [("stash", "unexpected")],
            )

            def modify_clear(target, exe):
                staged(target, exe, "a.c", "a-for-stash\n")
                run(target, exe, "stash", "push", "--", "a.c")
                (target / "clear").write_text("clear-edit\n")

            assert_rejected_without_mutation(
                root,
                "stash-clear-no-mutation",
                modify_clear,
                ("stash", "clear"),
            )

            def reset_ambiguous_fixture(path):
                def setup(target, exe):
                    run(target, exe, "branch", path, "HEAD")
                    staged(target, exe, path, "staged\n")
                    (target / path).write_text("worktree\n")

                return setup

            run_pair(
                root,
                seed,
                "reset-ambiguous",
                reset_ambiguous_fixture("note.txt"),
                [("reset", "note.txt")],
            )
            run_pair(
                root,
                seed,
                "reset-hard-ambiguous",
                reset_ambiguous_fixture("clean.txt"),
                [("reset", "--hard", "clean.txt")],
            )

            def reset_staged(target, exe):
                staged(target, exe, "f", "staged\n")
                staged(target, exe, "b.c", "b-staged\n")

            run_pair(
                root,
                seed,
                "reset-revision-path",
                reset_staged,
                [("reset", "HEAD", "f")],
            )
            run_pair(
                root,
                seed,
                "reset-implicit-paths",
                reset_staged,
                [("reset", "f", "b.c")],
            )
            run_pair(
                root,
                seed,
                "reset-glob-paths",
                reset_staged,
                [("reset", "*.c")],
            )
            run_pair(
                root,
                seed,
                "reset-missing-path",
                reset_staged,
                [("reset", "missing")],
            )
            run_pair(
                root,
                seed,
                "reset-double-dash",
                reset_staged,
                [("reset", "HEAD", "--", "f")],
            )

            def reset_c_files(target, exe):
                staged(target, exe, "a.c", "a-staged\n")
                staged(target, exe, "b.c", "b-staged\n")

            run_pair(
                root,
                seed,
                "reset-revision-multiple-paths",
                reset_c_files,
                [("reset", "HEAD", "a.c", "b.c")],
            )
            run_pair(
                root,
                seed,
                "reset-implicit-multiple-paths",
                reset_c_files,
                [("reset", "a.c", "b.c")],
            )
            run_pair(
                root,
                seed,
                "reset-exclude-only",
                reset_c_files,
                [("reset", ":(exclude)a.c")],
            )

            run_pair(
                root,
                seed,
                "mv-link",
                lambda target, exe: None,
                [("mv", "link", "moved-link")],
            )
            run_pair(
                root,
                seed,
                "mv-executable",
                lambda target, exe: None,
                [("mv", "exec.sh", "moved-exec")],
            )

            def move_modified(target, exe):
                (target / "f").write_text("unstaged-edit\n")

            run_pair(
                root,
                seed,
                "mv-modified",
                move_modified,
                [("mv", "f", "moved")],
            )
            run_pair(
                root,
                seed,
                "mv-directory",
                lambda target, exe: None,
                [("mv", "dir", "moved-dir")],
            )

            def directory_with_untracked(target, exe):
                (target / "dir/private").write_text("only copy\n")

            run_pair(
                root,
                seed,
                "mv-directory-untracked",
                directory_with_untracked,
                [("mv", "dir", "moved-dir")],
            )
            run_pair(
                root,
                seed,
                "mv-into-directory",
                lambda target, exe: None,
                [("mv", "f", "dir")],
            )
            run_pair(
                root,
                seed,
                "mv-overwrite",
                lambda target, exe: None,
                [("mv", "-f", "f", "note.txt")],
            )
            run_pair(
                root,
                seed,
                "mv-untracked-refused",
                lambda target, exe: (target / "untracked").write_text("mine\n"),
                [("mv", "untracked", "moved")],
            )

            def intent_to_add(target, exe):
                (target / "new").write_text("new\n")
                run(target, exe, "add", "-N", "new")

            run_pair(
                root,
                seed,
                "mv-intent-to-add",
                intent_to_add,
                [("mv", "new", "moved")],
            )
            run_pair(
                root,
                seed,
                "rm-link",
                lambda target, exe: None,
                [("rm", "link")],
            )
            run_pair(
                root,
                seed,
                "rm-directory",
                lambda target, exe: None,
                [("rm", "-r", "dir")],
            )
            run_pair(
                root,
                seed,
                "rm-cached",
                lambda target, exe: None,
                [("rm", "--cached", "f")],
            )

            def replace_with_link(target, exe):
                (target / "f").unlink()
                (target / "f").symlink_to("note.txt")
                run(target, exe, "add", "f")

            run_pair(
                root,
                seed,
                "link-restore-staged",
                replace_with_link,
                [("restore", "--staged", "f")],
            )
            run_pair(
                root,
                seed,
                "link-reset-hard",
                replace_with_link,
                [("reset", "--hard")],
            )
            run_pair(
                root,
                seed,
                "mode-reset-hard",
                staged_mode,
                [("reset", "--hard")],
            )

    print(f"Git transition parity passed for {GIT}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--storage-dir",
        type=Path,
        help="parent for temporary repositories and state, keeping the FUSE mount local",
    )
    args = parser.parse_args()
    main(args.storage_dir)
