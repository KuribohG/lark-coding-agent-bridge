"""A backing rename can have taken effect even when its caller sees EIO."""
from concurrent.futures import ThreadPoolExecutor
import errno
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

from exchange_recovery import exchange
from namespace_contract import Barrier
from transactions import Repo, mounted, run


class RenameOutcomes(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        build = tempfile.TemporaryDirectory(prefix="bar-")
        cls.addClassCleanup(build.cleanup)
        cls.library = Path(build.name) / "barrier.so"
        subprocess.run(["cc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror",
                        Path(__file__).with_name("syscall_barrier.c"), "-o", cls.library, "-ldl"], check=True)

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="gro-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = Repo(self.root)

    def fault(self, target):
        fault = Barrier(self.root, self.library, target, "renamed", "eio")
        fault.release()
        return fault

    def reject(self, *args):
        result = run(self.root, *self.repo.ctl, *args, check=False)
        self.assertNotEqual(result.returncode, 0, result)
        return result.stderr

    def test_uncertain_append_blocks_collection_until_reopen(self):
        events = self.root / "repo/meta/events.jsonl"
        fault = Barrier(self.root, self.library, events, "journal-rollback", "eio")
        fault.release()
        arm = self.root / "arm"
        fault.env["GIV_BARRIER_ARM"] = str(arm)
        ref = "refs/heads/late"
        with mounted(self.root):
            self.repo.rpc("ws_create", "name=draft", "base=main")
            (self.repo.mount / "draft/f").write_bytes(b"draft")
            oid = self.repo.rpc("ws_commit", "name=draft", "message=draft", "all=true")["commit_oid"]
            self.repo.rpc("ws_remove", "name=draft", "abandon_changes=true")
            self.repo.rpc("compact", "keep_snapshots=0")
        with mounted(self.root, fault.env):
            arm.touch()
            self.assertIn(b"rollback failed", self.reject("ref_create", "name=" + ref, "oid=" + oid))
            arm.unlink()
            self.assertEqual((fault.root / "hit").read_text().count("hit"), 2)
            self.assertEqual(self.repo.rpc("refs")["refs"][ref], oid)
            self.assertIn(b"durability uncertain", self.reject("compact", "gc=true", "grace_secs=0"))
            self.assertIn(b"durability uncertain", self.reject("ref_create", "name=other", "oid=" + oid))
        with mounted(self.root):
            self.repo.rpc("compact", "gc=true", "grace_secs=0")
            self.repo.rpc("ws_create", "name=verify", "base=" + ref)
            self.assertEqual((self.repo.mount / "verify/f").read_bytes(), b"draft")

    def test_checkpoint(self):
        fault = self.fault(self.root / "repo/meta/events.jsonl")
        with mounted(self.root, fault.env):
            self.repo.create("w", "topic")
            snap = self.repo.rpc("ws_snap", "name=w")["snapshot"]["id"]
            self.reject("compact", "keep_snapshots=0")
            self.assertEqual(fault.hits(), 1)
            self.assertIn(b"not found", self.reject("snap_get", "snapshot=" + snap))
            self.assertIn(b"durability uncertain", self.reject("compact", "gc=true"))
        with mounted(self.root):
            self.assertIn(b"not found", self.reject("snap_get", "snapshot=" + snap))
            self.repo.rpc("compact", "gc=true")

    def test_uncertain_checkpoint_hides_snapshots_from_fuse_and_stat(self):
        events = self.root / "repo/meta/events.jsonl"
        fault = Barrier(self.root, self.library, events, "renamed", "eio")
        with mounted(self.root, fault.env):
            ws = self.repo.create("w", "topic")
            (ws / "f").write_bytes(b"old snapshot")
            snap = self.repo.rpc("ws_snap", "name=w")["snapshot"]["id"]
            (ws / "f").write_bytes(b"current")
            # Hide the installed generation just for the verification open.
            with ThreadPoolExecutor(1) as pool:
                compact = pool.submit(self.reject, "compact", "keep_snapshots=0")
                try:
                    fault.wait(compact)
                    saved = events.rename(self.root / "installed")
                finally:
                    fault.release()
                self.assertIn(b"cannot identify visible checkpoint", compact.result(timeout=10))
                saved.rename(events)
            self.assertEqual(fault.hits(), 1)
            self.assertNotIn(snap.encode(), events.read_bytes())
            self.assertIn(b"visibility uncertain", self.reject("snap_list"))
            snapshots = ws / ".giv/snapshots"
            for read in [lambda: (snapshots / snap / "f").read_bytes(), lambda: list(snapshots.iterdir())]:
                with self.assertRaises(OSError) as err:
                    read()
                self.assertEqual(err.exception.errno, errno.EIO)
            stat = self.repo.rpc("stat")
            self.assertIsNone(stat["meta"])
            self.assertIn("visibility uncertain", stat["meta_error"])
            self.assertEqual((ws / "f").read_bytes(), b"current")
        with mounted(self.root):
            self.assertEqual(self.repo.rpc("stat")["meta"]["snapshots"], 0)
            self.assertEqual(list(snapshots.iterdir()), [])

    def test_missing_temporary_name_does_not_prove_checkpoint_installation(self):
        events = self.root / "repo/meta/events.jsonl"
        fault = Barrier(self.root, self.library, events, "rename-lost-source", "eio")
        fault.release()
        with mounted(self.root, fault.env):
            self.repo.create("w", "topic")
            snap = self.repo.rpc("ws_snap", "name=w")["snapshot"]["id"]
            before = events.read_bytes()
            self.reject("compact", "keep_snapshots=0")
            self.assertEqual(fault.hits(), 1)
            self.assertEqual(events.read_bytes(), before)
            self.repo.rpc("snap_get", "snapshot=" + snap)
        with mounted(self.root):
            self.repo.rpc("snap_get", "snapshot=" + snap)

    def test_manifest(self):
        manifest = self.root / "repo/objects/manifest.json"
        fault = self.fault(manifest)
        old = json.loads(manifest.read_bytes())
        with mounted(self.root, fault.env):
            self.reject("compact", "gc=true", "grace_secs=0")
            self.assertEqual(fault.hits(), 1)
            new = json.loads(manifest.read_bytes())
            self.assertEqual(new["generation"], old["generation"] + 1)
            for number in old["segments"] + new["segments"]:
                self.assertTrue((manifest.parent / f"seg-{number:06}.gseg").is_file(), number)
            self.assertIn(b"sealed", self.reject("compact", "gc=true"))
            self.assertEqual(fault.hits(), 1)
        with mounted(self.root):
            ws = self.repo.create("w", "topic")
            self.assertEqual((ws / "f").read_bytes(), b"base\n")
            self.repo.rpc("compact", "gc=true", "grace_secs=0")
        with mounted(self.root):
            self.assertEqual((ws / "f").read_bytes(), b"base\n")

    def test_unapplied_manifest(self):
        manifest = self.root / "repo/objects/manifest.json"
        fault = Barrier(self.root, self.library, manifest, "rename", "eio")
        fault.release()
        with mounted(self.root, fault.env):
            before = manifest.read_bytes()
            self.reject("compact", "gc=true")
            self.assertEqual(fault.hits(), 1)
            self.assertEqual(manifest.read_bytes(), before)
            # A definite pre-rename error must not fence subsequent writes.
            ws = self.repo.create("w", "topic")
            (ws / "f").write_bytes(b"still writable")
            self.repo.rpc("ws_snap", "name=w")

    def check_upper(self, swap):
        with mounted(self.root):
            ws = self.repo.create("w", "topic")
            (ws / "f").write_bytes(b"edit")
            (ws / "b").write_bytes(b"previous")
        state = self.repo.state / "w"
        fault = self.fault(state / "upper/b")
        with mounted(self.root, fault.env):
            with (ws / "f").open("rb") as source, (ws / "b").open("rb") as target:
                if swap:
                    self.assertEqual(exchange(ws / "f", ws / "b"), (-1, errno.EIO))
                else:
                    with self.assertRaises(OSError) as error:
                        (ws / "f").rename(ws / "b")
                    self.assertEqual(error.exception.errno, errno.EIO)
                self.assertEqual(fault.hits(), 1)
                self.assertEqual((state / "upper/b").read_bytes(), b"edit")
                self.assertEqual(source.read(), b"edit")
                self.assertEqual(target.read(), b"previous")
        for _ in range(2):
            with mounted(self.root):
                self.assertEqual((ws / "b").read_bytes(), b"edit")
                self.assertEqual((state / "white.log").read_bytes(), b"f\n")
                if swap:
                    self.assertEqual((ws / "f").read_bytes(), b"previous")
                else:
                    self.assertFalse((ws / "f").exists())

    def test_overwrite(self):
        self.check_upper(False)

    def test_exchange(self):
        self.check_upper(True)


if __name__ == "__main__":
    unittest.main()
