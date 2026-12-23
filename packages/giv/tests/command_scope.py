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

    def commit(self, path, text):
        (self.ws / path).write_text(text)
        self.git("add", path)
        self.git("commit", "-m", text)
        return self.git("rev-parse", "HEAD")

    def state(self, *branches):
        return (
            [self.git("rev-parse", ref) for ref in ("HEAD", *branches)],
            self.git("symbolic-ref", "HEAD"),
            self.git("ls-files", "-s"),
            self.git("status", "--porcelain"),
            (self.ws / "f").read_bytes(),
        )

    def rejected(self, branches, *args):
        old = self.state(*branches)
        result = run(self.ws, self.shim, *args, check=False)
        self.assertEqual(self.state(*branches), old, args)
        self.assertEqual(result.returncode, 128, (args, result))

    def test_merge(self):
        self.git("switch", "-c", "b")
        tip = self.commit("f", "b")
        self.git("switch", "-c", "c", "main")
        self.commit("f", "c")
        self.git("switch", "main")
        refs = ("main", "b", "c")
        for args in (("b", "c"), ("--ff-only", "b", "--", "c"), ("b", "-m")):
            self.rejected(refs, "merge", *args)
        self.git("merge", "-m", "message", "--", "b")
        self.assertEqual(self.git("rev-parse", "HEAD"), tip)
        before = self.state(*refs)
        self.assertEqual(run(self.ws, self.shim, "merge", "c", check=False).returncode, 1)
        self.assertIn(b"<<<<<<<", (self.ws / "f").read_bytes())
        self.rejected(refs, "merge", "--abort", "b")
        self.git("merge", "--abort")
        self.assertEqual(self.state(*refs), before)

    def test_rebase(self):
        self.git("branch", "topic")
        self.git("switch", "-c", "a")
        self.commit("f", "a")
        self.git("switch", "main")
        main = self.commit("other", "main")
        self.git("switch", "a")
        refs = ("main", "a", "topic")
        for args in (("main", "topic"), ("--onto", "main", "topic", "a"),
                     ("--onto=main", "--", "topic", "a"), ("main", "--onto")):
            self.rejected(refs, "rebase", *args)
        self.git("rebase", "--onto", "main", "topic")
        self.assertEqual(self.git("rev-parse", "HEAD^"), main)
        self.git("switch", "main")
        self.commit("f", "conflict")
        self.git("switch", "a")
        before = self.state(*refs)
        self.assertEqual(run(self.ws, self.shim, "rebase", "main", check=False).returncode, 1)
        self.assertIn(b"<<<<<<<", (self.ws / "f").read_bytes())
        for action in ("--abort", "--skip", "--continue"):
            self.rejected(refs, "rebase", action, "topic")
        self.git("rebase", "--abort")
        self.assertEqual(self.state(*refs), before)


if __name__ == "__main__":
    unittest.main()
