"""A backing rename can have taken effect even when its caller sees EIO."""
import errno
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
