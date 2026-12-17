"""Independent strict native oracle for supported commands' rejected inputs."""

import argparse
import hashlib
import json
import os
import pathlib
import sys
import tarfile
import tempfile

sys.path.insert(0, str(pathlib.Path.cwd() / "tests"))
from durability import mounted
from reliability import GIT, GIV, run

P = pathlib.Path
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--artifact-dir", type=P, required=True)
E = parser.parse_args().artifact_dir
E.mkdir(parents=True, exist_ok=False)


# Keep this observer independent from implementation and repository test expected states.
def snap(p, e):
    files = {}
    for f in sorted(p.rglob("*")):
        n = str(f.relative_to(p))
        if set(P(n).parts) & {".git", ".giv", ".giv-ws"}:
            continue
        if f.is_symlink():
            files[n] = ["link", os.readlink(f)]
        elif f.is_dir():
            files[n] = ["dir"]
        else:
            files[n] = ["file", bool(f.stat().st_mode & 0o111), f.read_bytes().hex()]
    q = {}
    for cmd in [
        ("rev-parse", "HEAD"),
        ("symbolic-ref", "HEAD"),
        ("rev-parse", "case"),
        ("ls-files", "-s"),
        ("ls-files", "-u"),
        ("status", "--porcelain"),
        ("diff", "--cached", "--quiet"),
        ("diff", "--cached", "--name-status"),
        ("diff", "--name-status"),
    ]:
        r = run(p, e, *cmd, check=False)
        q[" ".join(cmd)] = {"exit": r.returncode, "stdout": r.stdout.hex()}
    return dict(
        files=files,
        queries=q,
        stashes=len(run(p, e, "stash", "list").stdout.splitlines()),
    )


CASES = [
    ("stash-apply-empty", False, ("stash", "apply")),
    ("stash-pop-empty", False, ("stash", "pop")),
    ("stash-drop-empty", False, ("stash", "drop")),
    ("stash-apply-out-of-range", True, ("stash", "apply", "stash@{1}")),
    ("stash-pop-out-of-range", True, ("stash", "pop", "--index", "stash@{1}")),
    ("stash-drop-out-of-range", True, ("stash", "drop", "stash@{1}")),
    ("stash-apply-number", True, ("stash", "apply", "99")),
    ("stash-apply-unknown", True, ("stash", "apply", "no-such-ref")),
    ("reset-hard-invalid", False, ("reset", "--hard", "no-such-ref")),
    ("reset-mixed-invalid", False, ("reset", "--mixed", "no-such-ref")),
    (
        "restore-source-invalid",
        False,
        ("restore", "--source=no-such-ref", "--staged", "f"),
    ),
    ("rm-missing", False, ("rm", "missing")),
    ("mv-missing-source", False, ("mv", "missing", "new")),
    ("mv-missing-parent", False, ("mv", "f", "missing/child")),
]
# Exact native exit codes and all observable state remain the oracle.
for action in ("apply", "pop", "drop"):
    for suffix, args in (
        ("extra", ("stash@{0}", "unexpected")),
        ("two-selectors", ("stash@{0}", "stash@{0}")),
        ("quiet-extra", ("--quiet", "0", "unexpected")),
        ("interleaved-extra", ("0", "-q", "unexpected")),
        ("terminated-extra", ("--", "0", "unexpected")),
        ("quiet-empty", ("-q",)),
        ("empty-ref", ("",)),
        ("terminated-invalid", ("--", "--quiet")),
        ("unknown", ("no-such-ref",)),
        ("large-index", ("999999999999999999999999999999999999",)),
        ("quiet-valid", ("-q", "0")),
        ("terminated-valid", ("--", "stash@{0}")),
        ("default-valid", ()),
    ):
        CASES.append(
            (f"{action}-{suffix}", suffix != "quiet-empty", ("stash", action, *args))
        )
for flags in (
    ("-s", "no-such-ref"),
    ("--source", "no-such-ref"),
    ("--source=",),
    ("--source=HEAD~99",),
):
    for dest in ((), ("--staged",), ("--worktree",), ("-SW",), ("-WS",)):
        CASES.append(
            (
                "restore-invalid-" + str(len(CASES)),
                False,
                ("restore", *flags, *dest, "f"),
            )
        )
for flags in ((), ("--source=HEAD",), ("--staged",), ("-SW",)):
    CASES.append(
        ("restore-missing-" + str(len(CASES)), False, ("restore", *flags, "missing"))
    )
for cmd in [
    ("restore", "--staged", "f"),
    ("restore", "--source=HEAD", "--staged", "f"),
    ("restore", "--source=HEAD", "--worktree", "f"),
]:
    CASES.append(("restore-valid-" + str(len(CASES)), False, cmd))
records = []
for name, stash, cmd in CASES:
    rec = {"name": name, "command": cmd, "steps": [], "restarts": 0}
    records.append(rec)
    with tempfile.TemporaryDirectory(prefix="rc-") as td:
        root = P(td)
        seed = root / "seed"
        run(root, GIT, "init", "-q", "-b", "case", seed)
        (seed / "f").write_text("base\n")
        run(seed, GIT, "add", "-A")
        run(seed, GIT, "commit", "-qm", "base")
        run(
            root,
            GIV,
            "init",
            "--copy",
            "--from-git",
            seed,
            "--ref",
            "case",
            root / "repo",
        )
        (root / "mount").mkdir()
        shim = root / "git"
        shim.symlink_to(GIV)
        pair = [(seed, GIT), (root / "mount/w", shim)]
        try:
            with mounted(root):
                run(
                    root,
                    GIV,
                    "ctl",
                    "--control",
                    root / "ctl",
                    "ws_create",
                    "name=w",
                    "branch=case",
                    "human=true",
                )
                for p, e in pair:
                    (p / "f").write_text("saved staging\n")
                    run(p, e, "add", "f")
                    (p / "f").write_text("only working copy\n")
                    if stash:
                        run(p, e, "stash", "push")
                    (p / "local").write_bytes(b"LOCAL\x00\xff\n")
                rec["before"] = [snap(p, e) for p, e in pair]
                assert rec["before"][0] == rec["before"][1], "setup"
                for p, e in pair:
                    r = run(p, e, *cmd, check=False)
                    rec["steps"].append(
                        {
                            "exit": r.returncode,
                            "stdout": r.stdout.hex(),
                            "stderr": r.stderr.hex(),
                            "after": snap(p, e),
                        }
                    )
            with mounted(root):
                rec["restarts"] += 1
                rec["after_restart"] = [snap(p, e) for p, e in pair]
            assert rec["after_restart"] == [s["after"] for s in rec["steps"]], (
                "persistence"
            )
            a, b = rec["steps"]
            rec["native_unchanged"] = a["after"] == rec["before"][0]
            rec["giv_unchanged"] = b["after"] == rec["before"][1]
            if name.endswith("-large-index"):
                assert b["exit"] == 128 and rec["giv_unchanged"]
                # Git 2.56.1 builds differ on overflowing numeric selectors.
                # Some reject them, others read the newest entry without dropping it.
                if a["exit"] == 128:
                    assert rec["native_unchanged"]
                else:
                    assert a["exit"] == 0
                    assert rec["native_unchanged"] == name.startswith("drop-")
                    assert a["after"]["stashes"] == 1
                    if not name.startswith("drop-"):
                        expected = dict(rec["before"][0]["files"])
                        expected["f"] = ["file", False, b"only working copy\n".hex()]
                        assert a["after"]["files"] == expected
            else:
                assert a["exit"] == b["exit"], ("exit", a["exit"], b["exit"])
                if a["exit"]:
                    assert rec["native_unchanged"] and rec["giv_unchanged"], (
                        "rejection changed state"
                    )
                assert a["after"] == b["after"], "state"
            rec["ok"] = True
        except Exception as e:
            rec.update(ok=False, error=repr(e))
        finally:
            with tarfile.open(E / (name + "-raw.tar.gz"), "w:gz") as t:
                for n in ["seed", "repo", "state"]:
                    if (root / n).exists():
                        t.add(root / n, arcname=n)
            (E / (name + ".json")).write_text(json.dumps(rec, indent=2))
            print(
                json.dumps(
                    {
                        "name": name,
                        "ok": rec["ok"],
                        "error": rec.get("error"),
                        "exits": [r["exit"] for r in rec["steps"]],
                    }
                ),
                flush=True,
            )
summary = dict(
    cases=len(records),
    passed=sum(r["ok"] for r in records),
    failed=[r["name"] for r in records if not r["ok"]],
    actual_restarts=sum(r["restarts"] for r in records),
    binary_sha256=hashlib.sha256(GIV.read_bytes()).hexdigest(),
    writeback=os.getenv("GIV_WRITEBACK"),
)
(E / "summary.json").write_text(json.dumps(summary, indent=2))
sys.exit(bool(summary["failed"]))
