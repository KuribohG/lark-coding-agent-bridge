"""Git export publication contracts on disposable GIV mounts and Git repositories."""

import hashlib
from pathlib import Path
import tempfile

from transactions import GIT, GIV, Repo, mounted, run


def quoted_attributes(root):
    repo = Repo(root)
    seed = root / "seed"
    rules = br'''"data/a b.bin" filter=lfs
"data/q\"uote.bin" filter=lfs
"data/o\143tal.bin" filter=lfs
"data/*.dat" filter=lfs
"data/no way.dat" -filter
"data/off.dat" !filter
"data/yes.dat" -filter
"data/yes.dat" filter=lfs
'''
    (seed / ".gitattributes").write_bytes(rules + b'"data/skip ident this.bin" diff\n')
    names = ["a b.bin", 'q"uote.bin', "octal.bin", "new.dat", "no way.dat",
             "off.dat", "yes.dat", "sub/new.dat", "skip ident this.bin"]
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / ".gitattributes").write_bytes(rules)
        (ws / "data/sub").mkdir(parents=True)
        for name in names:
            (ws / "data" / name).write_bytes(name.encode())
        repo.git(ws, "add", "-A")
        repo.git(ws, "commit", "-m", "root attributes")
        for name in names:
            path = "data/" + name
            expected = run(seed, GIT, "check-attr", "-z", "filter", "--", path).stdout.split(b"\0")[2]
            blob = repo.git(ws, "show", "HEAD:" + path)
            payload = name.encode()
            if expected == b"lfs":
                assert hashlib.sha256(payload).hexdigest().encode() in blob, (name, blob)
            else:
                assert blob == payload, (name, blob)
    run(seed, GIT, "add", ".gitattributes")
    run(seed, GIT, "commit", "-qm", "attributes")
    run(root, GIV, "check-git", seed)


def git_refs(target):
    return run(target, GIT, "for-each-ref", "--format=%(refname) %(objectname)").stdout


def objects_only(root):
    repo = Repo(root)
    seed = root / "seed"
    base = run(seed, GIT, "rev-parse", "HEAD").stdout.strip().decode()
    run(seed, GIT, "branch", "ff")
    (seed / "upstream").write_text("independent change\n")
    run(seed, GIT, "add", "upstream")
    run(seed, GIT, "commit", "-qm", "diverge from topic")
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / "topic").write_text("work\n")
        repo.git(ws, "add", "topic")
        repo.git(ws, "commit", "-m", "local topic")
        tip = repo.git(ws, "rev-parse", "HEAD").decode()
        before = repo.rpc("refs")

        def check(name, oid, *args, empty=False):
            target = root / (name + ".git")
            if empty:
                run(root, GIT, "init", "-q", "--bare", target)
            else:
                run(root, GIT, "clone", "-q", "--bare", seed, target)
            run(target, GIT, "config", "core.logAllRefUpdates", "true")

            def state():
                files = [root / "repo/config.json", root / "repo/meta/events.jsonl", root / "repo/meta/ops.jsonl"]
                files += list((target / "logs").rglob("*"))
                return {p: p.read_bytes() for p in files if p.is_file()}

            old_refs, old_state = git_refs(target), state()
            assert run(target, GIT, "cat-file", "-e", oid, check=False).returncode
            report = repo.rpc("export_git", f"git_path={target}", "objects_only=true", *args)["export"]
            assert git_refs(target) == old_refs, (name, old_refs, git_refs(target))
            assert repo.rpc("refs") == before, name
            assert state() == old_state, name
            assert report["to_oid"] == oid and not report["rebased_on_remote"], report
            assert report["ref_name"] == "" and report["from_oid"] is None, report
            run(target, GIT, "cat-file", "-e", f"{oid}^{{commit}}")
            run(target, GIT, "fsck", "--no-dangling", oid)

        for kind, source in [("commit", f"commit={tip}"), ("ref", "src_ref=refs/heads/topic")]:
            check(kind + "-new", tip, source, empty=True)
            check(kind + "-ff", tip, source, "dst_ref=refs/heads/ff")
            check(kind + "-diverged", tip, source, "dst_ref=refs/heads/main")
        check("default-source", base, empty=True)

        # Normal publication to that same divergent target must still rebase and advance.
        target = root / "ref-diverged.git"
        report = repo.rpc("export_git", f"git_path={target}", "src_ref=refs/heads/topic")["export"]
        assert report["rebased_on_remote"] and report["to_oid"] != tip, report
        assert run(target, GIT, "rev-parse", "main").stdout.strip().decode() == report["to_oid"]
        assert repo.git(ws, "rev-parse", "refs/heads/topic").decode() == report["to_oid"]


if __name__ == "__main__":
    for case in (quoted_attributes, objects_only):
        with tempfile.TemporaryDirectory() as directory:
            case(Path(directory))
