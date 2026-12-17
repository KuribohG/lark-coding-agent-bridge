"""Git 2.56.1 exit/state oracle and explicit local-data protection contracts.

Never normalize native failures. Each case restarts twice and captures the full
index, conflicts, HEAD, branch, worktree and stash count before/after commands.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import tarfile
import tempfile

from durability import mounted
from reliability import GIT, GIV, run
from stash_index import observe


def cases():
    rows = []
    for flag in ((), ("-A",), ("--all",), ("-u",), ("--update",), ("-N",),
                 ("--intent-to-add",), ("--dry-run",), ("-f",)):
        rows.append(("add-" + (flag[0].lstrip("-") if flag else "plain"), "add", "", ("add", *flag, "f", "missing")))
    for path in ("./missing", "dir/missing", ":(literal)missing", ":(glob)absent*", ":(top)missing"):
        rows.append(("path-" + str(len(rows)), "add", "", ("add", "--", "f", path)))
    rows.append(("subdir-add", "add", "dir", ("add", "q", "missing")))
    rows.append(("ignored", "add", "", ("add", "f", "ignored.tmp")))
    for suffix, command in (
        ("default", ("stash",)), ("push", ("stash", "push")),
        ("save", ("stash", "save", "saved message")), ("quiet", ("stash", "-q")),
        ("include", ("stash", "push", "--include-untracked")),
        ("short-include", ("stash", "push", "-u")),
        ("keep", ("stash", "push", "--keep-index")),
        ("selected", ("stash", "push", "--", "f")),
        ("ita-selected", ("stash", "push", "--", "new")),
        ("exclude", ("stash", "push", "--", ":(exclude)new")),
        ("clean-selected", ("stash", "push", "--", "dir/q")),
    ):
        rows.append(("ita-" + suffix, "ita", "", command))
    for kind in ("ita-empty", "ita-deleted", "ita-link", "ita-exec"):
        rows.append((kind, kind, "", ("stash", "push")))
    rows.append(("ita-deleted-only", "ita-deleted-only", "", ("stash", "push")))
    for suffix, cmd in (("implicit", ("stash",)), ("keep", ("stash", "push", "--keep-index")),
                        ("selected", ("stash", "push", "--", "f")),
                        ("missing-selected", ("stash", "push", "--", "new")),
                        ("keep-selected", ("stash", "push", "--keep-index", "--", "f"))):
        rows.append(("ita-deleted-" + suffix, "ita-deleted", "", cmd))
    for kind in ("distant", "insert", "delete", "close", "overlap", "local", "mode", "binary", "conflict", "work-conflict", "insert-hunk", "delete-hunk",
                 "two-hunks", "no-newline", "multi-refusal", "already-one"):
        for action in ("apply", "pop"):
            rows.append((kind + "-" + action, kind, "", ("stash", action, "--index")))
    rows += [("protect-ita", "protect-ita", "", ("restore", "new")),
             ("protect-clean", "protect-clean", "", ("clean", "-fd"))]
    return rows


def setup(p, exe, kind, upstream):
    def git(*args):
        return run(p, exe, *args)
    if kind == "add" or kind.startswith("ita") or kind == "protect-ita":
        (p / "f").write_text("staged f\n")
        git("add", "f")
        (p / "f").write_text("later f\n")
        (p / "dir/q").write_text("q edit\n" if kind == "add" else "q\n")
        (p / "ignored.tmp").write_text("ignored\n")
        if kind != "add":
            if kind == "ita-link":
                (p / "new").symlink_to("f")
            else:
                (p / "new").write_text("" if kind == "ita-empty" else "only local contents\n")
            if kind == "ita-exec":
                (p / "new").chmod(0o755)
            git("add", "--intent-to-add", "new")
            if kind.startswith("ita-deleted"):
                (p / "new").unlink()
            if kind == "ita-deleted-only":
                git("restore", "--staged", "--worktree", "f")
        return
    if kind == "protect-clean":
        (p / "f").unlink()
        git("add", "f")
        (p / "f").write_text("only replacement copy\n")
        return
    base = (p / "f").read_bytes()
    def changed(line, value):
        lines = base.splitlines(keepends=True)
        lines[line] = value
        return b"".join(lines)
    indexed = changed(8, b"staged\n")
    if kind == "insert-hunk":
        indexed = base.replace(b"line 8\n", b"inserted\nline 8\n")
    elif kind == "delete-hunk":
        indexed = base.replace(b"line 8\n", b"")
    elif kind == "two-hunks":
        indexed = indexed.replace(b"line 24\n", b"second staged\n")
    (p / "f").write_bytes(indexed)
    git("add", "f")
    if kind in ("multi-refusal", "already-one"):
        (p / "dir/q").write_text("saved q\n")
        git("add", "dir/q")
    if kind == "conflict":
        (p / "f").write_bytes(changed(8, b"unstaged overlap\n"))
        git("stash", "push", "--keep-index")
        return
    later = (p / "f").read_bytes().replace(b"line 16\n", b"later\n")
    (p / "f").write_bytes(later)
    git("stash", "push")
    if kind == "local":
        (p / "f").write_bytes(changed(32, b"uncommitted local\n"))
        return
    git("reset", "--hard", upstream)



def one(out, row):
    name, kind, subdir, cmd = row
    record = dict(name=name, command=cmd, kind=kind, restarts=0, steps=[])
    with tempfile.TemporaryDirectory(prefix="edge-") as tmp:
        root = Path(tmp)
        seed = root / "seed"
        run(root, GIT, "init", "-q", "-b", "case", seed)
        (seed / "dir").mkdir()
        (seed / "dir/q").write_text("q\n")
        (seed / ".gitignore").write_text("*.tmp\n")
        (seed / "f").write_text("".join(f"line {i}\n" for i in range(40)))
        if kind == "no-newline":
            (seed / "f").write_bytes((seed / "f").read_bytes().rstrip(b"\n"))
        run(seed, GIT, "add", "-A")
        run(seed, GIT, "commit", "-qm", "initial")
        initial = run(seed, GIT, "rev-parse", "HEAD").stdout.decode().strip()
        if kind in ("distant", "insert", "delete", "close", "overlap", "mode", "binary", "work-conflict",
                    "insert-hunk", "delete-hunk", "two-hunks", "no-newline", "multi-refusal", "already-one"):
            lines = (seed / "f").read_bytes().splitlines(keepends=True)
            lines[10 if kind == "close" else 8 if kind in ("overlap", "already-one") else 16 if kind == "work-conflict" else 32] = (
                b"upstream\x00\n" if kind == "binary" else b"staged\n" if kind == "already-one" else b"upstream\n")
            if kind == "insert":
                lines.insert(0, b"prepended\n")
            if kind == "delete":
                lines.remove(b"line 26\n")
            (seed / "f").write_bytes(b"".join(lines))
            if kind == "mode":
                (seed / "f").chmod(0o755)
            if kind == "multi-refusal":
                (seed / "dir/q").write_text("upstream q\n")
            run(seed, GIT, "add", "-A")
            run(seed, GIT, "commit", "-qm", "upstream")
        upstream = run(seed, GIT, "rev-parse", "HEAD").stdout.decode().strip()
        run(root, GIV, "init", "--copy", "--from-git", seed, "--ref", "case", root / "repo")
        (root / "mount").mkdir()
        shim = root / "git"
        shim.symlink_to(GIV)
        ws = root / "mount/w"
        try:
            with mounted(root):
                run(root, GIV, "ctl", "--control", root / "ctl", "ws_create", "name=w", "branch=case", "human=true")
                for p, exe in ((seed, GIT), (ws, shim)):
                    run(p, exe, "reset", "--hard", initial)
                    setup(p, exe, kind, upstream)
                before = [observe(p, exe) for p, exe in ((seed, GIT), (ws, shim))]
                assert before[0] == before[1], ("setup", before)
            with mounted(root):
                record["restarts"] += 1
                for i, (p, exe) in enumerate(((seed, GIT), (ws, shim))):
                    assert observe(p, exe) == before[i], "setup restart"
                    result = run(p / subdir, exe, *cmd, check=False)
                    record["steps"].append(dict(exit=result.returncode, stdout=result.stdout.decode(errors="backslashreplace"),
                                                stderr=result.stderr.decode(errors="backslashreplace"), before=before[i], after=observe(p, exe)))
                native, giv = record["steps"]
                if kind == "protect-ita":
                    assert native["exit"] == 0 and (seed / "new").read_bytes() == b""
                    assert giv["exit"] == 1 and giv["before"] == giv["after"]
                    assert (ws / "new").read_bytes() == b"only local contents\n"
                elif kind == "protect-clean":
                    assert native["exit"] == giv["exit"] == 0 and not (seed / "f").exists()
                    assert giv["before"] == giv["after"]
                    assert (ws / "f").read_bytes() == b"only replacement copy\n"
                else:
                    assert native["exit"] == giv["exit"], ("exit", native["exit"], giv["exit"])
                    assert native["after"] == giv["after"], ("state", native["after"], giv["after"])
                if kind in ("conflict", "binary", "work-conflict"):
                    output = []
                    for p, exe in ((seed, GIT), (ws, shim)):
                        output.append({" ".join(query): {
                            "exit": (r := run(p, exe, *query, check=False)).returncode,
                            "stdout": r.stdout.decode(errors="backslashreplace"),
                            "stderr": r.stderr.decode(errors="backslashreplace")}
                            for query in (("diff", "--cached"), ("diff",), ("diff", "--cc"))})
                    record["conflict_output"] = output
                    assert output[0]["diff --cached"] == output[1]["diff --cached"]
                    assert "* Unmerged path f" in output[1]["diff"]["stdout"]
                    assert output[0]["diff --cc"]["exit"] == 0
                    assert output[1]["diff --cc"]["exit"] == 2
                    assert "unsupported" in output[1]["diff --cc"]["stderr"]
                    assert observe(ws, shim) == giv["after"], "read-only conflict queries"
                after = giv["after"]
            with mounted(root):
                record["restarts"] += 1
                assert observe(ws, shim) == after, "result restart"
            record["ok"] = True
        except Exception as e:
            record.update(ok=False, error=repr(e))
            with tarfile.open(out / (name + ".tar.gz"), "w:gz") as archive:
                for part in ("repo", "state", "seed"):
                    archive.add(root / part, arcname=part)
        (out / (name + ".json")).write_text(json.dumps(record, indent=2))
        print(json.dumps({k: record[k] for k in ("name", "ok", "restarts")}), flush=True)
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact-dir", required=True, type=Path)
    args = parser.parse_args()
    args.artifact_dir.mkdir(parents=True, exist_ok=True)
    records = [one(args.artifact_dir, row) for row in cases()]
    summary = dict(cases=len(records), passed=sum(r["ok"] for r in records),
                   failed=[r["name"] for r in records if not r["ok"]],
                   actual_restarts=sum(r["restarts"] for r in records),
                   binary_sha256=hashlib.sha256(GIV.read_bytes()).hexdigest(),
                   git_version=run(Path.cwd(), GIT, "--version").stdout.decode(), writeback=os.getenv("GIV_WRITEBACK"))
    (args.artifact_dir / "summary.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary), flush=True)
    raise SystemExit(bool(summary["failed"]))


if __name__ == "__main__":
    main()
