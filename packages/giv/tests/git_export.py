"""Git export publication contracts on disposable GIV mounts and Git repositories."""

import hashlib
import json
import os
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
"data/mixed case.bin" filter=lfs -FILTER
"data/upper case.bin" FILTER=lfs
"data/macro file.bin" myfilter
"data/nested.bin" nested
"data/disabled.bin" myfilter
"data/disabled.bin" -myfilter
"data/reset.bin" myfilter -filter
"data/value.bin" myfilter=false
"data/cycle.bin" loop
[attr]myfilter filter=lfs
[attr]nested myfilter
[attr]loop loop nested
'''
    (seed / ".gitattributes").write_bytes(rules + b'"data/skip ident this.bin" diff\n')
    names = ["a b.bin", 'q"uote.bin', "octal.bin", "new.dat", "no way.dat",
             "off.dat", "yes.dat", "sub/new.dat", "skip ident this.bin",
             "mixed case.bin", "upper case.bin", "macro file.bin", "nested.bin",
             "disabled.bin", "reset.bin", "value.bin", "cycle.bin"]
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


def legacy_pointers(root):
    payload = b"missing payload"
    sha = hashlib.sha256(payload).hexdigest()
    raw = f"version https://git-lfs.github.com/spec/v1\noid sha256:{sha}\nsize {len(payload)}\n"
    for name, pointer in [("crlf", raw.replace("\n", "\r\n")),
                          ("hawser", raw.replace("git-lfs.github.com", "hawser.github.com"))]:
        work = root / name
        (work / "mount").mkdir(parents=True)
        seed, repo, target = work / "seed", work / "repo", work / "target.git"
        run(work, GIT, "init", "-q", "-b", "main", seed)
        run(work, GIT, "init", "-q", "--bare", "-b", "main", target)
        (seed / ".gitattributes").write_bytes(b"*.dat filter=lfs -text\n")
        (seed / "input.dat").write_bytes(pointer.encode())
        run(seed, GIT, "add", ".")
        run(seed, GIT, "commit", "-qm", "pointer")
        tip = run(seed, GIT, "rev-parse", "HEAD").stdout.strip().decode()
        run(work, GIV, "init", "--from-git", seed, repo)
        with mounted(work):
            for args in [("src_ref=refs/heads/main", "objects_only=true"),
                         (f"commit={tip}", "objects_only=true"), (f"commit={tip}",)]:
                result = run(work, GIV, "ctl", "--control", work / "ctl", "export_git",
                             f"git_path={target}", *args, check=False)
                assert result.returncode and sha.encode() in result.stderr, result
                assert not git_refs(target)
        export = (GIV, "export-git", "--repo", repo, "--to-git", target)
        missing = run(work, *export, check=False)
        assert missing.returncode and not git_refs(target), missing
        obj = Path("lfs/objects") / sha[:2] / sha[2:4] / sha
        (repo / obj).parent.mkdir(parents=True, exist_ok=True)
        (repo / obj).write_bytes(payload)
        run(work, *export)
        assert (target / obj).read_bytes() == payload
        assert run(target, GIT, "rev-parse", "main").stdout.strip().decode() == tip


def lfs_publication(root):
    repo = Repo(root)
    target = root / "target.git"
    run(root, GIT, "clone", "-q", "--bare", root / "seed", target)
    payload = b"new LFS payload\0" * 8192
    sha = hashlib.sha256(payload).hexdigest()
    obj = Path("lfs/objects") / sha[:2] / sha[2:4] / sha
    source, dest = root / "repo" / obj, target / obj
    original = git_refs(target)
    branch = "refs/heads/topic"
    blocker = target / "lfs/objects"
    blocker.parent.mkdir()
    blocker.write_bytes(b"blocked")

    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / ".gitattributes").write_text("*.bin filter=lfs\n")
        (ws / "file.bin").write_bytes(payload)
        repo.git(ws, "add", "-A")
        repo.git(ws, "commit", "-m", "add LFS payload")
        tip = repo.git(ws, "rev-parse", "HEAD").decode()
        assert source.read_bytes() == payload
        export = ("export_git", f"git_path={target}")
        for args in [
            (f"src_ref={branch}",),
            (f"commit={tip}",),
            (f"src_ref={branch}", "objects_only=true"),
            (f"commit={tip}", "objects_only=true"),
        ]:
            failure = run(root, *repo.ctl, *export, *args, check=False)
            assert failure.returncode and b"LFS" in failure.stderr, failure
            assert git_refs(target) == original
            assert source.read_bytes() == payload

    offline = (GIV, "export-git", "--repo", root / "repo", "--to-git", target, "--ref", branch)
    failure = run(root, *offline, check=False)
    assert failure.returncode and b"LFS" in failure.stderr, failure
    assert git_refs(target) == original
    blocker.unlink()
    blocker.mkdir()
    blocker.chmod(0o555)
    try:
        if not os.access(blocker, os.W_OK):
            failure = run(root, *offline, check=False)
            assert failure.returncode and b"LFS" in failure.stderr, failure
            assert git_refs(target) == original
            print("PASS unwritable directory (0555)")
    finally:
        blocker.chmod(0o755)
    dest.parent.mkdir(parents=True)
    # Matching size alone cannot establish that an existing file or a new copy is valid.
    damaged = b"!" * len(payload)
    for corrupt in [payload[:-1], damaged]:
        dest.write_bytes(corrupt)
        failure = run(root, *offline, check=False)
        assert failure.returncode and sha.encode() in failure.stderr, failure
        assert git_refs(target) == original
    dest.unlink()
    for corrupt in [payload[:-1], damaged]:
        source.write_bytes(corrupt)
        failure = run(root, *offline, check=False)
        assert failure.returncode and sha.encode() in failure.stderr, failure
        assert git_refs(target) == original and not list(dest.parent.iterdir())
    source.write_bytes(payload)
    run(root, *offline)
    assert run(target, GIT, "rev-parse", "main").stdout.strip().decode() == tip
    assert dest.stat().st_size == len(payload)
    assert hashlib.sha256(dest.read_bytes()).hexdigest() == sha
    target2 = root / "diverged.git"
    run(root, GIT, "clone", "-q", root / "seed", target2)
    (target2 / "remote").write_bytes(b"divergence")
    run(target2, GIT, "add", ".")
    run(target2, GIT, "commit", "-qm", "diverge")
    before = git_refs(target2)
    with mounted(root):
        src_before = repo.rpc("refs")
        source.unlink()
        failure = run(root, *repo.ctl, "export_git", f"git_path={target2}", f"src_ref={branch}", check=False)
        assert failure.returncode and sha.encode() in failure.stderr, failure
        assert git_refs(target2) == before and repo.rpc("refs") == src_before
        source.write_bytes(payload)

        # Git may already have the entire pack. Its presence is not proof of a complete LFS export.
        assert repo.rpc(*export, f"src_ref={branch}")["lfs_copied"] == 0
        dest.unlink()
        assert repo.rpc(*export, f"commit={tip}", "objects_only=true")["lfs_copied"] == 1
        assert dest.read_bytes() == payload

        # A deleted file still needs its payload when its introducing commit is exported.
        ws = repo.mount / "w"
        (ws / "file.bin").unlink()
        (ws / ".gitattributes").unlink()
        repo.git(ws, "add", "-A")
        repo.git(ws, "commit", "-m", "remove LFS file")
        history = root / "history.git"
        run(root, GIT, "init", "-q", "--bare", history)
        args = ("export_git", f"git_path={history}", f"src_ref={branch}")
        source.unlink()
        missing = run(root, *repo.ctl, *args, check=False)
        assert missing.returncode and sha.encode() in missing.stderr, missing
        assert not git_refs(history)
        source.write_bytes(payload)

        # Previously prepared Git objects can outlive or predate the LFS
        # payload. Publishing a new ref must still verify the full range.
        assert repo.rpc(*args, "objects_only=true")["lfs_copied"] == 1
        assert not git_refs(history)
        (history / obj).unlink()
        source.unlink()
        deleted_tip = repo.git(ws, "rev-parse", "HEAD").decode()
        for source_spec in [f"src_ref={branch}", f"commit={deleted_tip}"]:
            for only in [True, False]:
                flags = ["objects_only=true"] if only else []
                missing = run(root, *repo.ctl, *args[:2], source_spec, *flags, check=False)
                assert missing.returncode and sha.encode() in missing.stderr, missing
                assert not git_refs(history)
        source.write_bytes(payload)
        assert repo.rpc(*args)["lfs_copied"] == 1
        assert (history / obj).read_bytes() == payload


def staged_lfs(root):
    repo = Repo(root)
    target = root / "staged.git"
    run(root, GIT, "init", "-q", "--bare", target)
    with mounted(root):
        ws = repo.create("w", "topic")
        for n, attrs in enumerate([None, "*.dat filter=lfs\n"]):
            # The pointer is cleaned at add time, before the final attributes are known.
            (ws / ".gitattributes").write_text("*.bin filter=lfs\n")
            name = f"sample{n}.bin"
            payload = b"staged payload\0" + bytes([n])
            (ws / name).write_bytes(payload)
            repo.git(ws, "add", name)
            if attrs is not None:
                (ws / ".gitattributes").write_text(attrs)
                repo.git(ws, "add", ".gitattributes")
            repo.git(ws, "commit", "-m", name)
            sha = hashlib.sha256(payload).hexdigest()
            tip = repo.git(ws, "rev-parse", "HEAD").decode()
            export = ("export_git", f"git_path={target}", f"commit={tip}")
            source = root / "repo/lfs/objects" / sha[:2] / sha[2:4] / sha
            assert source.read_bytes() == payload
            source.unlink()
            before = git_refs(target)
            missing = run(root, *repo.ctl, *export, check=False)
            assert missing.returncode and sha.encode() in missing.stderr, missing
            assert git_refs(target) == before
            source.write_bytes(payload)
            assert repo.rpc(*export)["lfs_copied"] == 1
            assert sha.encode() in run(target, GIT, "show", f"main:{name}").stdout
            assert (target / "lfs/objects" / sha[:2] / sha[2:4] / sha).read_bytes() == payload
            assert repo.rpc(*export)["lfs_copied"] == 0


def linked_payload(root):
    seed, repo, target = root / "seed", root / "repo", root / "target.git"
    run(root, GIT, "init", "-q", "-b", "main", seed)
    run(root, GIT, "init", "-q", "--bare", target)
    payload = b"payload in linked Git base only\0"
    sha = hashlib.sha256(payload).hexdigest()
    obj = Path("lfs/objects") / sha[:2] / sha[2:4] / sha
    source, dest = seed / ".git" / obj, target / obj
    source.parent.mkdir(parents=True)
    source.write_bytes(payload)
    (seed / ".gitattributes").write_text('"a b.bin" filter=lfs\n')
    (seed / "a b.bin").write_text(
        f"version https://git-lfs.github.com/spec/v1\noid sha256:{sha}\nsize {len(payload)}\n"
    )
    # An embedded example followed by prose is not a pointer according to Git LFS.
    (seed / "guide.txt").write_text(
        f"version https://git-lfs.github.com/spec/v1\noid sha256:{'0' * 64}\nsize 77\ntrailing documentation\n"
    )
    run(seed, GIT, "add", ".")
    run(seed, GIT, "commit", "-qm", "pointer")
    run(root, GIV, "init", "--from-git", seed, repo)
    assert not (repo / obj).exists()
    offline = (GIV, "export-git", "--repo", repo, "--to-git", target)
    run(root, *offline)
    assert dest.read_bytes() == payload
    assert git_refs(target) == git_refs(seed)
    dest.write_bytes(payload[:-1])
    failure = run(root, *offline, check=False)
    assert failure.returncode and sha.encode() in failure.stderr, failure
    dest.unlink()
    # A damaged copy in the writable store must not hide a valid base payload.
    (repo / obj).parent.mkdir(parents=True)
    (repo / obj).write_bytes(b"corrupt")
    run(root, *offline)
    assert dest.read_bytes() == payload


def corrupt_clean(root):
    repo = Repo(root)
    payload = b"local payload\0"
    sha = hashlib.sha256(payload).hexdigest()
    obj = root / "repo/lfs/objects" / sha[:2] / sha[2:4] / sha
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / ".gitattributes").write_text("*.bin filter=lfs\n")
        (ws / "sample.bin").write_bytes(payload)
        obj.parent.mkdir(parents=True)
        for corrupt in [payload[:-1], b"!" * len(payload)]:
            obj.write_bytes(corrupt)
            failure = run(ws, repo.shim, "add", "-A", check=False)
            assert failure.returncode and sha.encode() in failure.stderr, failure
        obj.unlink()
        repo.git(ws, "add", "-A")
        assert obj.read_bytes() == payload


def remote_payload(root):
    repo = Repo(root)
    remote, mirror = root / "remote.git", root / "repo/git-mirror.git"
    run(root, GIT, "init", "-q", "--bare", remote)
    payload = b"historical LFS object for private mirror\0"
    sha = hashlib.sha256(payload).hexdigest()
    obj = Path("lfs/objects") / sha[:2] / sha[2:4] / sha
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / ".gitattributes").write_text("*.bin filter=lfs\n")
        (ws / "file.bin").write_bytes(payload)
        repo.git(ws, "add", "-A")
        repo.git(ws, "commit", "-m", "payload")
        (ws / "file.bin").unlink()
        repo.git(ws, "add", "-A")
        repo.git(ws, "commit", "-m", "delete payload")
        tip = repo.git(ws, "rev-parse", "HEAD")

    sync = (GIV, "sync-remote", "--repo", root / "repo", "--remote", remote.as_uri(), "--ref", "refs/heads/topic")
    blocker = remote / "lfs"
    blocker.write_bytes(b"cannot install LFS")
    failure = run(root, *sync, check=False)
    assert failure.returncode and b"LFS" in failure.stderr, failure
    assert not git_refs(remote) and not git_refs(mirror)
    assert (mirror / obj).read_bytes() == payload
    blocker.unlink()
    dest = remote / obj
    dest.parent.mkdir(parents=True)
    dest.write_bytes(b"!" * len(payload))
    failure = run(root, *sync, check=False)
    assert failure.returncode and b"LFS" in failure.stderr, failure
    assert not git_refs(remote) and not git_refs(mirror)
    dest.unlink()
    # Receiving a Git ref without the historical payload must fail even on a retry.
    hook = remote / "hooks/pre-receive"
    hook.write_text(f'#!/bin/sh\ntest -f "{obj}" && test "$(sha256sum {obj} | cut -d" " -f1)" = "{sha}"\n')
    hook.chmod(0o755)
    run(root, *sync)
    assert (remote / obj).read_bytes() == payload
    assert run(remote, GIT, "rev-parse", "main").stdout.strip() == tip
    run(remote, GIT, "fsck", "--no-dangling")

    # Reusing a mirror with the same tip for a new remote branch still needs its whole history.
    run(remote, GIT, "update-ref", "-d", "refs/heads/main")
    dest.unlink()
    run(root, *sync)
    assert dest.read_bytes() == payload

    # HEAD pushes pin the workspace commit and bypass the named-ref sync path.
    # A stale mirror ref must not hide payloads deleted from the tip tree.
    config = root / "repo/config.json"
    config.write_text(json.dumps(dict(json.loads(config.read_bytes()), git_remote=remote.as_uri())))
    run(remote, GIT, "update-ref", "-d", "refs/heads/main")
    dest.unlink()
    hook.unlink()
    blocker.rename(root / "saved-lfs")
    blocker.write_bytes(b"cannot install LFS")
    with mounted(root):
        push = (repo.shim, "push", "origin", "HEAD:refs/heads/pinned")
        failure = run(ws, *push, check=False)
        assert failure.returncode and b"LFS" in failure.stderr, (failure, git_refs(remote))
        assert not git_refs(remote)
        blocker.unlink()
        run(ws, *push)
        assert dest.read_bytes() == payload
        assert run(remote, GIT, "rev-parse", "pinned").stdout.strip() == tip
        run(remote, GIT, "fsck", "--no-dangling")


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
    for case in (quoted_attributes, objects_only, legacy_pointers, lfs_publication, staged_lfs, linked_payload, corrupt_clean, remote_payload):
        with tempfile.TemporaryDirectory() as directory:
            case(Path(directory))
            print(f"PASS {case.__name__}")
