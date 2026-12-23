"""Command scope regressions. Run with GIV=/absolute/path/to/giv on Linux with FUSE."""

import json
import os
from pathlib import Path
import tempfile
import unittest

from durability import mounted
from reliability import GIT, GIV, run


class Fixture(unittest.TestCase):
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
        self.global_config = root / "global.config"
        self.env["GIT_CONFIG_GLOBAL"] = str(self.global_config)

    def start(self, *options):
        run(self.seed, GIT, "add", "-A")
        run(self.seed, GIT, "commit", "-qm", "base")
        run(self.root, GIV, "init", *options, "--from-git", self.seed, "--ref", "main", self.root / "repo")
        daemon = mounted(self.root, self.env)
        daemon.__enter__()
        self.addCleanup(daemon.__exit__, None, None, None)
        run(self.root, GIV, "ctl", "--control", self.root / "ctl",
            "ws_create", "name=w", "branch=main", "human=true")

    def git(self, *args, **kwargs):
        return run(self.ws, self.shim, *args, **kwargs).stdout


class CommandScope(Fixture):
    def setUp(self):
        super().setUp()
        self.start()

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


class IgnoreScope(Fixture):
    def test_global_default(self):
        excludes = self.root / "xdg/git/ignore"
        excludes.parent.mkdir(parents=True)
        excludes.write_text("private\n")
        self.start("--copy")
        (self.ws / "private").write_text("only copy")
        (self.ws / "remove").touch()
        self.assertEqual(self.git("clean", "-n"), b"Would remove remove\n")
        self.git("clean", "-f")
        self.assertEqual((self.ws / "private").read_text(), "only copy")
        self.assertFalse((self.ws / "remove").exists())

    def test_clean(self):
        self.global_config.write_text("[core]\n    excludesFile = ~/rules\n")
        home = self.root / "home"
        home.mkdir()
        (home / "rules").write_text("global\nreinclude\n")
        (self.seed / ".git/info/exclude").write_text("info\n!reinclude\n")
        (self.seed / ".gitignore").write_text("standard\n")
        self.start()
        names = {"global", "info", "reinclude", "standard", "extra", "plain"}
        for opts, selected in (
            (("-e", "extra"), {"reinclude", "plain"}),
            (("-x", "--exclude=extra"), names - {"extra"}),
            (("-X",), {"global", "info", "standard"}),
            (("-X", "-e", "extra"), {"global", "info", "standard", "extra"}),
            (("-e", "!info"), {"info", "extra", "plain", "reinclude"}),
        ):
            with self.subTest(opts=opts):
                for name in names:
                    (self.ws / name).write_text(name)
                preview = self.git("clean", "-n", *opts)
                self.assertEqual({p.removeprefix(b"Would remove ").decode() for p in preview.splitlines()}, selected)
                self.assertTrue(all((self.ws / name).exists() for name in names))
                self.git("clean", "-f", *opts)
                self.assertEqual({name for name in names if not (self.ws / name).exists()}, selected)
                for name in names - selected:
                    self.assertEqual((self.ws / name).read_text(), name)

    def oversized(self):
        return b"#" * ((4 << 20) - 4) + b"\nprivate\nother\n"

    def check_limit(self):
        (self.ws / "private").write_text("only copy")
        for flag in ("-n", "-f", "-nX", "-fx"):
            result = run(self.ws, self.shim, "clean", flag, check=False)
            self.assertNotEqual(result.returncode, 0, flag)
            self.assertIn(b"4194304", result.stderr)
            self.assertEqual((self.ws / "private").read_text(), "only copy")

    def test_upper_limit(self):
        (self.seed / ".gitignore").write_text("lower\n")
        self.start()
        (self.ws / ".gitignore").write_bytes(self.oversized())
        self.check_limit()
        (self.ws / ".gitignore").write_bytes(b"#" * ((4 << 20) - 9) + b"\nprivate\n")
        self.assertEqual(self.git("clean", "-n"), b"")

    def test_lower_limit(self):
        (self.seed / ".gitignore").write_bytes(self.oversized())
        self.start()
        self.check_limit()

    def test_info_limit(self):
        self.start()
        (self.seed / ".git/info/exclude").write_bytes(self.oversized())
        self.check_limit()

    def test_exclude_scope(self):
        (self.seed / "sub").mkdir()
        (self.seed / "sub/f").write_text("base")
        self.start()
        (self.ws / "sub/keep").write_text("only copy")
        (self.ws / "sub/delete").touch()
        (self.ws / "outside").touch()
        run(self.ws / "sub", self.shim, "clean", "-f", "-e", "/sub/keep")
        self.assertEqual((self.ws / "sub/keep").read_text(), "only copy")
        self.assertFalse((self.ws / "sub/delete").exists())
        self.assertTrue((self.ws / "outside").exists())
        result = run(self.root, GIV, "ctl", "--control", self.root / "ctl", "git_clean",
                     "name=w", "force=true", "only_ignored=true", 'excludes=["outside"]', check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"upgrade", result.stderr)
        self.assertTrue((self.ws / "outside").exists())

    def test_native_clean(self):
        (self.seed / ".gitignore").write_text("lower\n")
        self.start()
        (self.ws / "private").write_text("only copy")
        (self.ws / "remove").touch()
        rules = self.seed / "local.rules"
        rules.write_text("private\n")
        run(self.seed, GIT, "config", "core.excludesFile", "local.rules")
        for option in ("-n", "-f"):
            result = run(self.ws, GIV, "clean", option)
            self.assertEqual(json.loads(result.stdout)["removed"], ["remove"])
            self.assertEqual((self.ws / "private").read_text(), "only copy")
        self.assertFalse((self.ws / "remove").exists())
        rules.unlink()
        rules.mkdir()
        self.assertNotEqual(run(self.ws, GIV, "clean", "-f", check=False).returncode, 0)
        self.assertEqual((self.ws / "private").read_text(), "only copy")

    def test_global_limit(self):
        path = self.root / "excludes"
        self.global_config.write_text(f"[core]\n    excludesFile = {path}\n")
        path.write_bytes(self.oversized())
        self.start()
        self.check_limit()


if __name__ == "__main__":
    unittest.main()
