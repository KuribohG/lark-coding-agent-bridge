"""Command scope regressions. Run with GIV=/absolute/path/to/giv on Linux with FUSE."""

import os
from pathlib import Path
import tempfile
import unittest

from durability import mounted
from reliability import GIT, GIV, run


class CommandScope(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="scope-")
        self.addCleanup(tmp.cleanup)
        self.root = root = Path(tmp.name)
        self.seed = seed = root / "seed"
        self.shim = root / "git"
        self.shim.symlink_to(GIV)
        self.ws = root / "mount/w"
        (root / "mount").mkdir()
        run(root, GIT, "init", "-q", "-b", "main", seed)
        (seed / "f").write_text("base\n")
        (seed / "-A").write_text("base\n")
        (seed / "--amend").write_text("base\n")
        self.env = dict(os.environ, HOME=str(root / "home"), XDG_CONFIG_HOME=str(root / "xdg"))
        self.start()

    def start(self):
        run(self.seed, GIT, "add", "-A")
        run(self.seed, GIT, "commit", "-qm", "base")
        run(self.root, GIV, "init", "--from-git", self.seed, "--ref", "main", self.root / "repo")
        daemon = mounted(self.root, self.env)
        daemon.__enter__()
        self.addCleanup(daemon.__exit__, None, None, None)
        run(self.root, GIV, "ctl", "--control", self.root / "ctl",
            "ws_create", "name=w", "branch=main", "human=true")

    def git(self, *args, **kwargs):
        return run(self.ws, self.shim, *args, **kwargs).stdout

    def test_stage(self):
        for name in ("-A", "f"):
            (self.ws / name).write_text("edited\n")
        run(self.ws, GIV, "stage", "--", "-A")
        self.assertEqual(self.git("diff", "--cached", "--name-only"), b"-A\n")
        (self.ws / "--control").write_text("local\n")
        run(self.ws, GIV, "stage", "--", "--control", "f")
        self.assertEqual(self.git("diff", "--cached", "--name-only").splitlines(), [b"--control", b"-A", b"f"])

    def test_commit(self):
        for message, name in (("ordinary", "--amend"), ("--amend", "f"), ("--help", "f")):
            old = self.git("rev-parse", "HEAD")
            (self.ws / name).write_text(message)
            run(self.ws, GIV, "commit", "-m", message, "--", name)
            self.assertEqual(self.git("rev-parse", "HEAD^"), old)


if __name__ == "__main__":
    unittest.main()
