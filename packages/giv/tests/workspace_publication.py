"""Actual creation/clone cuts must never expose incomplete persistent workspaces."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

from namespace_contract import Barrier
from transactions import Repo, mounted, run, GIV

if not __debug__:
    raise RuntimeError("run without -O")


def check(root, library, operation, cut, action):
    repo = Repo(root)
    with mounted(root):
        src = repo.create("src", "source")
        (src / "dir").mkdir()
        (src / "dir/local").write_text("keep source edits\n")
        repo.git(src, "add", "dir/local")
        (src / "dir/local").write_text("later source edits\n")
        (src / "link").symlink_to("dir/local")
    target = repo.state / "new" if cut == "published" else root / "state/.giv-scratch-v1"
    kind = "fsync" if cut in ("published", "data", "inventory") else "rename"
    barrier = Barrier(root, library, target, kind, action)
    if cut != "published":
        barrier.env["GIV_BARRIER_SUFFIX"] = "/meta.json" if cut == "meta" else "/upper/dir/local"
    if cut == "inventory":
        barrier.env.update(GIV_BARRIER_SUFFIX="/upper/dir", GIV_BARRIER_SKIP="1")
    command = ["ws_create", "name=new", "branch=new-branch", "human=true"]
    if operation != "create":
        command = ["ws_clone", "src=src", "name=new"]
        command += ["readonly=true"] if operation == "readonly" else ["branch=new-branch"]
    with mounted(root, barrier.env), ThreadPoolExecutor(1) as pool:
        pending = pool.submit(run, root, *repo.ctl, *command, check=False)
        try:
            barrier.wait(pending)
        finally:
            barrier.release()
        result = pending.result(timeout=15)
        assert result.returncode, result
        if action == "eio" and cut == "published":
            duplicate = run(root, *repo.ctl, *command, check=False)
            assert duplicate.returncode and b"already exists" in duplicate.stderr, duplicate
            if operation != "readonly":
                delete = run(root, *repo.ctl, "ref_del", "name=refs/heads/new-branch", check=False)
                assert delete.returncode and b"used by workspace" in delete.stderr, delete
                blocked = run(repo.mount / "new", repo.shim, "add", "f", check=False)
                assert blocked.returncode, blocked
    for restart in range(2):
        with mounted(root):
            assert (src / "dir/local").read_text() == "later source edits\n"
            ws = repo.mount / "new"
            assert ws.exists() == (cut == "published"), (operation, cut)
            if cut == "published":
                if operation != "create":
                    assert (ws / "dir/local").read_text() == "later source edits\n"
                    assert os.readlink(ws / "link") == "dir/local"
                if operation != "readonly":
                    assert repo.git(ws, "branch", "--show-current") == b"new-branch"
                    repo.git(ws, "rev-parse", "new-branch")
                    (ws / f"after-{restart}").write_text("writable")
                    repo.git(ws, "add", f"after-{restart}")
                    repo.git(ws, "commit", "-m", f"restart {restart}")
            (src / f"still-{restart}").write_text("source writable")
    return dict(operation=operation, cut=cut, action=action, hits=barrier.hits(), restarts=2)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact-dir", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="gp-") as scratch:
        root = Path(scratch)
        source = Path(__file__).with_name("syscall_barrier.c")
        library = root / "barrier.so"
        command = ["cc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(library), "-ldl"]
        subprocess.run(command, check=True)
        results = []
        for operation in ("create", "clone", "readonly"):
            for cut in (("meta", "published", "data", "inventory") if operation == "clone" else ("meta", "published")):
                for action in ("crash", "eio"):
                    case = root / f"{operation}-{cut}-{action}"
                    case.mkdir()
                    result = check(case, library, operation, cut, action)
                    results.append(result)
                    print(json.dumps(result), flush=True)
        record = dict(cases=results, binary_sha256=hashlib.sha256(GIV.read_bytes()).hexdigest(),
                      command=command, source_sha256=hashlib.sha256(source.read_bytes()).hexdigest(),
                      library_sha256=hashlib.sha256(library.read_bytes()).hexdigest())
        if args.artifact_dir:
            args.artifact_dir.mkdir(parents=True, exist_ok=True)
            (args.artifact_dir / "workspace-publication.json").write_text(json.dumps(record, indent=2))
        print(json.dumps(record), flush=True)


if __name__ == "__main__":
    main()
