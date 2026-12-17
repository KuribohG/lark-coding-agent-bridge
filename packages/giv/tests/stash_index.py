"""Native Git oracle for complete stash indexes and cached conflict queries.

Each case owns its repository and daemon. Compare every transition, including
rejections, and restart before apply/pop and after the final observation. Failure
artifacts contain the command trace and raw repositories; no expected result is
read from GIV metadata. Run against Git 2.56.1 with GIV pointing to the candidate.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import tarfile
import tempfile

from durability import mounted
from git_transition_cases import worktree
from reliability import GIT, GIV, run


def result(r):
    return [r.returncode, r.stdout.decode(errors="backslashreplace")]


def observe(root, exe):
    queries = [
        ("rev-parse", "HEAD"),
        ("symbolic-ref", "HEAD"),
        ("rev-parse", "case"),
        ("ls-files", "-s"),
        ("ls-files", "-u"),
        ("status", "--porcelain"),
        ("status", "--porcelain", "--untracked-files=all"),
        ("diff", "--quiet"),
        ("diff", "--name-status"),
        ("diff", "--name-only"),
        ("diff", "--diff-filter=U", "--name-status"),
        ("diff", "--diff-filter=u", "--name-status"),
        ("diff", "--diff-filter=MU", "--name-status"),
        ("diff", "--cached", "--quiet"),
        ("diff", "--cached", "--name-status"),
        ("diff", "--cached", "--exit-code", "--name-status"),
        ("diff", "--cached", "--diff-filter=U", "--name-only"),
        ("diff", "--cached", "--diff-filter=u", "--name-only"),
        ("diff", "--cached", "--diff-filter=M", "--name-only"),
        ("diff", "--cached", "--diff-filter=MU", "--name-only"),
        ("diff", "--cached", "HEAD", "--quiet", "--", "f"),
        ("diff", "--cached", "--quiet", "--", "q"),
        ("diff", "--cached", "--quiet", "--", ":(exclude)f"),
    ]
    files = {p: [v.hex() if isinstance(v, bytes) else v for v in values]
             for p, values in worktree(root).items()}
    return {
        "worktree": files,
        "queries": {" ".join(cmd): result(run(root, exe, *cmd, check=False)) for cmd in queries},
        "stashes": len(run(root, exe, "stash", "list").stdout.splitlines()),
    }


def setup(root, exe, variant):
    if variant == "conflict":
        (root / "f").write_text("staged\n")
        run(root, exe, "add", "f")
        (root / "f").write_text("later\n")
        return
    if variant == "addition":
        (root / "new").write_text("staged addition\n")
        run(root, exe, "add", "new")
        (root / "new").write_text("later addition\n")
    elif variant.startswith("parent-index-child-work"):
        if (root / "q").is_dir():
            (root / "q/old").unlink()
            (root / "q").rmdir()
        (root / "q").write_text("saved parent\n")
        run(root, exe, "add", "q")
        (root / "q").unlink()
        (root / "q").mkdir()
        (root / "q/child").write_text("only child copy\n")
        if variant.endswith("-sibling"):
            (root / "q/keep").write_text("unselected child\n")
            (root / "q/empty").mkdir()
    elif variant == "rename":
        run(root, exe, "mv", "q", "moved")
    elif variant == "rename-link":
        run(root, exe, "mv", "link", "moved-link")
    elif variant == "link-to-file":
        (root / "link").unlink()
        (root / "new").write_text("f")
        run(root, exe, "add", "-A")
    elif variant == "delete":
        run(root, exe, "rm", "q")
    elif variant == "mode":
        (root / "q").chmod(0o755)
        run(root, exe, "add", "q")
    elif variant == "symlink":
        (root / "q").unlink()
        (root / "q").symlink_to("f")
        run(root, exe, "add", "q")
    elif variant == "file-to-dir":
        (root / "q").unlink()
        (root / "q").mkdir()
        (root / "q/child").write_text("saved child\n")
        run(root, exe, "add", "-A")
    elif variant == "dir-to-file":
        (root / "dir/child").unlink()
        (root / "dir").rmdir()
        (root / "dir").write_text("saved parent\n")
        run(root, exe, "add", "-A")
    else:
        (root / "q").write_text("saved staged q\n")
        run(root, exe, "add", "q")
        if variant == "later":
            (root / "q").write_text("outside later q\n")
    if variant != "clean-selection":
        (root / "f").write_text("edit f\n")
    if variant == "refusal":
        run(root, exe, "add", "f")
        (root / "f").write_text("later f\n")


def cases():
    push = ("stash", "push", "--", "f")
    reset = ("reset", "--hard")
    pop = ("stash", "pop", "--index")
    out = []
    for variant in ("modify", "later", "addition", "delete", "mode", "symlink", "file-to-dir", "dir-to-file", "rename", "rename-link", "link-to-file"):
        for index in (False, True):
            out.append((f"{variant}-index-{int(index)}", variant, push,
                        [reset, pop if index else ("stash", "pop")]))
    out.extend([
        ("partial-parent-child-base-dir", "parent-index-child-work-base-dir",
         ("stash", "push", "-u", "--", "q/child"), [reset, pop]),
        ("partial-parent-child-base-new", "parent-index-child-work-base-new",
         ("stash", "push", "-u", "--", "q/child"), [reset, pop]),
        ("partial-parent-child-keep", "parent-index-child-work",
         ("stash", "push", "-u", "--keep-index", "--", "q/child"), [reset, pop]),
        ("partial-parent-child-sibling", "parent-index-child-work-sibling",
         ("stash", "push", "-u", "--", "q/child"), [reset, pop]),
        ("partial-parent-child", "parent-index-child-work",
         ("stash", "push", "-u", "--", "q/child"), [reset, pop]),
        ("refusal", "refusal", push, [("stash", "apply", "--index"), pop]),
        ("exclude-refusal", "refusal", ("stash", "push", "--", ".", ":(exclude)q"), [pop]),
        ("exclude-only-save", "later", ("stash", "push", "--", ":(exclude)q"), [reset, pop]),
        ("entire-index-already-present", "modify", push, [pop]),
        ("outside-unstaged-plain", "later", push, [("stash", "pop")]),
        ("dirty-target-plain", "dirty-target", push, [("stash", "pop")]),
        ("dirty-target-index", "dirty-target", push, [pop]),
        ("dirty-target-matches", "dirty-target-matches", push, [("stash", "pop")]),
        ("keep-full-index", "refusal", ("stash", "push", "--keep-index", "--", "f"), [pop]),
        ("clean-selection", "clean-selection", push, []),
        ("conflict-diff", "conflict", ("stash", "push", "--keep-index"), [pop]),
    ])
    return out


def one_case(artifact_dir, case):
    name, variant, push, commands = case
    record = {"name": name, "writeback": os.getenv("GIV_WRITEBACK"), "steps": [], "restarts": 0}
    with tempfile.TemporaryDirectory(prefix="s-") as td:
        root = Path(td)
        seed = root / "seed"
        run(root, GIT, "init", "-q", "-b", "main", seed)
        for path in ("f", "q", "dir/child"):
            (seed / path).parent.mkdir(exist_ok=True)
            (seed / path).write_text("base\n")
        if variant.endswith("-base-dir"):
            (seed / "q").unlink()
            (seed / "q").mkdir()
            (seed / "q/old").write_text("base child\n")
        elif variant.endswith("-base-new"):
            (seed / "q").unlink()
        (seed / "link").symlink_to("f")
        run(seed, GIT, "add", "-A")
        run(seed, GIT, "commit", "-qm", "base")
        run(root, GIV, "init", "--from-git", seed, "--ref", "main", "--copy", root / "repo")
        reference = root / "reference"
        run(root, GIT, "clone", "-q", seed, reference)
        run(reference, GIT, "checkout", "-qb", "case")
        (root / "mount").mkdir()
        shim = root / "git"
        shim.symlink_to(GIV)
        pair = [(reference, GIT), (root / "mount/case", shim)]

        def check(label):
            states = [observe(p, e) for p, e in pair]
            record["steps"].append({"observation": label, "states": states})
            assert states[0] == states[1], (name, label, states)
            if variant.startswith("parent-index-child-work") and states[1]["stashes"]:
                saved = json.loads(run(root, GIV, "ctl", "--control", root / "ctl",
                                       "ws_stash_list", "name=case").stdout)["stashes"][0]
                blob = json.loads(run(root, GIV, "ctl", "--control", root / "ctl",
                                      "show_path", "workspace=case", "rev=" + saved["snapshot_id"],
                                      "path=q/child").stdout)
                assert bytes.fromhex(blob["data_hex"]) == b"only child copy\n"
            return states

        def command(cmd):
            results = [run(p, e, *cmd, check=False) for p, e in pair]
            record["steps"].append({"command": cmd, "results": [
                {"exit": r.returncode, "stdout": r.stdout.decode(errors="backslashreplace"),
                 "stderr": r.stderr.decode(errors="backslashreplace")} for r in results]})
            assert results[0].returncode == results[1].returncode, (name, cmd, results)
            return check(cmd)

        try:
            with mounted(root):
                run(root, GIV, "ctl", "--control", root / "ctl", "ws_create",
                    "name=case", "branch=case", "human=true")
                for p, e in pair:
                    setup(p, e, variant)
                check("setup")
                before_restart = command(push)
            with mounted(root):
                record["restarts"] += 1
                assert check("restart-before-apply") == before_restart
                if variant.startswith("dirty-target"):
                    for p, _ in pair:
                        (p / "f").write_text("edit f\n" if variant.endswith("matches") else "only local edit\n")
                    check("local-edit-after-stash")
                for cmd in commands:
                    command(cmd)
                if variant == "conflict":
                    for opts in ((), ("--numstat",), ("--stat",), ("--shortstat",),
                                 ("--summary",), ("--check",), ("--full-index",)):
                        cmd = ("diff", "--cached", *opts)
                        answers = [result(run(p, e, *cmd, check=False)) for p, e in pair]
                        record["steps"].append({"query": cmd, "results": answers})
                        assert answers[0] == answers[1], (cmd, answers)
                    for option in ("--stat", "--shortstat", "--numstat"):
                        cmd = ("diff", option)
                        answers = [result(run(p, e, *cmd, check=False)) for p, e in pair]
                        record["steps"].append({"query": cmd, "results": answers})
                        assert answers[0] == answers[1], (cmd, answers)
                    for p, _ in pair:
                        (p / "f").write_text("staged\n")
                    check("unresolved-worktree-matches-ours")
                    # Exercise U alongside ordinary stage-zero entries, then
                    # resolving U must make the cached clean fast path correct.
                    for p, e in pair:
                        (p / "q").write_text("another staged edit\n")
                        run(p, e, "add", "q")
                    check("conflict-plus-staged")
                    command(("reset", "--", "q"))
                    for p, e in pair:
                        (p / "f").write_text("base\n")
                        run(p, e, "add", "f")
                    check("resolved-clean-index")
                before_restart = check("final")
            with mounted(root):
                record["restarts"] += 1
                assert check("restart-final") == before_restart
            record["passed"] = True
        except BaseException as exc:
            record["error"] = repr(exc)
            if artifact_dir:
                with tarfile.open(artifact_dir / f"{name}-raw.tar.gz", "w:gz") as tf:
                    for part in ("seed", "reference", "repo", "state"):
                        tf.add(root / part, arcname=part)
            raise
        finally:
            if artifact_dir:
                (artifact_dir / f"{name}.json").write_text(json.dumps(record, indent=2))
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact-dir", type=Path)
    parser.add_argument("--case", help="run one named case")
    args = parser.parse_args()
    if args.artifact_dir:
        args.artifact_dir.mkdir(parents=True, exist_ok=True)
    chosen = [c for c in cases() if args.case is None or c[0] == args.case]
    assert chosen, args.case
    records = [one_case(args.artifact_dir, case) for case in chosen]
    summary = {"cases": len(records), "passed": len(records),
               "actual_restarts": sum(r["restarts"] for r in records),
               "binary_sha256": hashlib.sha256(GIV.read_bytes()).hexdigest(),
               "git_version": run(Path.cwd(), GIT, "--version").stdout.decode().strip(),
               "writeback": os.getenv("GIV_WRITEBACK")}
    if args.artifact_dir:
        (args.artifact_dir / "summary.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary), flush=True)


if __name__ == "__main__":
    main()
