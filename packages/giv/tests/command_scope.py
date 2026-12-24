"""Command scope regressions. Run with GIV=/absolute/path/to/giv on Linux with FUSE."""

import json
import os
from pathlib import Path
import subprocess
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
        self.mount_seed(*options)

    def mount_seed(self, *options):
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


class AttributeScope(Fixture):
    def test_lfs_case_folding_only_applies_to_paths(self):
        import hashlib

        run(self.seed, GIT, "config", "core.ignoreCase", "true")
        rules = '"Sample File.BIN" filter=lfs -text\n"Other File.BIN" FILTER=lfs\n'
        (self.seed / ".gitattributes").write_text(rules)
        self.start()
        for phase in ("lower", "upper"):
            if phase == "upper":
                (self.ws / ".gitattributes").write_text(rules + "# edited\n")
            data = (phase + " payload").encode()
            for name in ("sample file.bin", "other file.bin"):
                (self.ws / name).write_bytes(data)
            self.git("add", "-A")
            self.git("commit", "-m", phase)
            self.assertIn(hashlib.sha256(data).hexdigest().encode(), self.git("show", "HEAD:sample file.bin"))
            self.assertEqual(self.git("show", "HEAD:other file.bin"), data)


class BackingConfig(Fixture):
    def test_optional_worktree_config(self):
        run(self.seed, GIT, "config", "extensions.worktreeConfig", "true")
        (self.seed / ".gitignore").write_text("ignored\n")
        self.start()
        config = self.seed / ".git/config.worktree"
        self.assertFalse(config.exists())
        (self.ws / "f").write_text("edited\n")
        (self.ws / "ignored").write_text("keep")
        (self.ws / "discard").touch()
        self.assertIn(b" M f\n", self.git("status", "--porcelain"))
        self.assertEqual(self.git("clean", "-n"), b"Would remove discard\n")
        self.git("clean", "-f")
        self.assertEqual((self.ws / "ignored").read_text(), "keep")
        self.assertFalse((self.ws / "discard").exists())
        self.git("add", "--", "f")
        self.git("commit", "-m", "edit")
        self.assertEqual(self.git("show", "HEAD:f"), b"edited\n")

        # A read error or invalid syntax must not disable clean protection.
        (self.ws / "private").write_text("keep")

        def assert_protected():
            self.assertNotEqual(run(self.ws, self.shim, "clean", "-f", check=False).returncode, 0)
            self.assertEqual((self.ws / "private").read_text(), "keep")

        config.mkdir()
        assert_protected()
        config.rmdir()
        config.write_text("[core\n")
        assert_protected()

    def check_rules(self):
        import hashlib

        expected = subprocess.run(
            [GIT, "check-ignore", "-v", "private"], cwd=self.seed, env=self.env,
            check=True, capture_output=True, timeout=10,
        ).stdout
        self.assertEqual(self.git("check-ignore", "-v", "private"), expected)
        (self.ws / "private").write_text("keep")
        (self.ws / "discard").touch()
        self.assertEqual(self.git("clean", "-n"), b"Would remove discard\n")
        self.git("clean", "-f")
        self.assertEqual((self.ws / "private").read_text(), "keep")
        self.assertFalse((self.ws / "discard").exists())
        name = "sample file.bin"
        data = b"protected\0binary"
        (self.ws / name).write_bytes(data)
        self.git("add", "--", name)
        self.git("commit", "-m", "add payload")
        self.assertIn(hashlib.sha256(data).hexdigest().encode(), self.git("show", "HEAD:" + name))

    def test_onbranch_include_uses_live_backing_head(self):
        rules = self.root / "rules"
        rules.write_text("# header\nPRIVATE\n")
        included = self.root / "included.config"
        included.write_text(f"[core]\n excludesFile = {rules}\n ignoreCase = true\n")
        self.global_config.write_text(f'[includeIf "onbranch:main"]\n path = {included}\n')
        (self.seed / ".gitattributes").write_text('"Sample File.BIN" filter=lfs -text\n')
        self.start()
        self.check_rules()

        # The workspace stays on main while the backing repository changes.
        run(self.seed, GIT, "switch", "-q", "--detach")
        self.assertEqual(run(self.ws, self.shim, "check-ignore", "private", check=False).returncode, 1)
        self.assertEqual(self.git("clean", "-n"), b"Would remove private\n")
        run(self.seed, GIT, "switch", "-q", "main")
        self.assertEqual(self.git("clean", "-n"), b"")
        self.assertEqual((self.ws / "private").read_text(), "keep")

    def test_linked_worktree_config(self):
        main = self.seed
        (main / ".gitattributes").write_text('"Sample File.BIN" filter=lfs -text\n')
        run(main, GIT, "add", "-A")
        run(main, GIT, "commit", "-qm", "base")
        run(main, GIT, "branch", "-m", "parent")
        self.seed = self.root / "linked"
        run(main, GIT, "worktree", "add", "-q", "-b", "main", self.seed)
        run(main, GIT, "config", "extensions.worktreeConfig", "true")
        run(main, GIT, "config", "--worktree", "core.ignoreCase", "false")
        run(self.seed, GIT, "config", "--worktree", "core.ignoreCase", "true")
        run(self.seed, GIT, "config", "--worktree", "core.excludesFile", "local.rules")
        (self.seed / "local.rules").write_text("# header\nPRIVATE\n")
        (main / ".git/info/exclude").write_text("shared\n")
        self.mount_seed()
        (self.ws / "shared").write_text("keep")
        self.check_rules()
        self.assertEqual((self.ws / "shared").read_text(), "keep")


class IgnoreScope(Fixture):
    def test_check_ignore_matches_pathspec_against_staged_index(self):
        (self.seed / "tracked.log").touch()
        run(self.seed, GIT, "add", "tracked.log")
        (self.seed / ".gitignore").write_text("# comment\n*.log\n")
        self.start()
        for phase in ("tracked", "deleted", "added"):
            for repo, exe in [(self.seed, GIT), (self.ws, self.shim)]:
                if phase == "deleted":
                    run(repo, exe, "rm", "--cached", "tracked.log")
                if phase == "added":
                    (repo / "added.log").touch()
                    run(repo, exe, "add", "-f", "added.log")
            for name in ("*.log", "?racked.log", "[ta]*.log", "tracked.log", "added.log", "missing.log"):
                for flags in ((), ("--no-index",)):
                    with self.subTest(phase=phase, name=name, flags=flags):
                        args = ("check-ignore", "-v", *flags, "--", name)
                        expected = run(self.seed, GIT, *args, check=False)
                        actual = run(self.ws, self.shim, *args, check=False)
                        self.assertEqual((actual.returncode, actual.stdout), (expected.returncode, expected.stdout))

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

    def compare_global_clean(self, pattern, name, *, icase=False, negated=True):
        run(self.seed, GIT, "add", "-A")
        rules = self.root / "rules"
        rules.write_text(("*\n!" if negated else "") + pattern + "\n")
        run(self.seed, GIT, "config", "core.excludesFile", rules)
        run(self.seed, GIT, "config", "core.ignoreCase", str(icase).lower())
        self.start()
        outcomes = []
        for repo, exe in [(self.seed, GIT), (self.ws, self.shim)]:
            path = repo / name
            path.write_bytes(b"keep")
            (repo / "ordinary").touch()
            match = run(repo, exe, "check-ignore", "-v", name, check=False)
            flags = "X" if negated else ""
            preview = run(repo, exe, "clean", "-n" + flags)
            actual = run(repo, exe, "clean", "-f" + flags)
            self.assertEqual(path.read_bytes(), b"keep")
            self.assertFalse((repo / "ordinary").exists())
            outcomes.append((match.returncode, match.stdout, preview.stdout, actual.stdout))
        self.assertEqual(*outcomes)

    def test_negated_posix_class(self):
        self.compare_global_clean("secret[[:digit:]]", "secret7")

    def test_negated_ignore_case(self):
        self.compare_global_clean("PRIVATE", "private", icase=True)

    def test_positive_posix_class(self):
        self.compare_global_clean("secret[[:digit:]a-z]", "secret7", negated=False)

    def test_bom_on_first_exclusion(self):
        rules = self.root / "global-rules"
        rules.write_bytes(b"\xef\xbb\xbfprivate\n")
        run(self.seed, GIT, "config", "core.excludesFile", rules)
        self.start()
        (self.ws / "private").write_text("only copy")
        (self.ws / "ordinary").touch()
        expected = run(self.seed, GIT, "check-ignore", "-v", "private")
        matched = run(self.ws, self.shim, "check-ignore", "-v", "private", check=False)
        preview = self.git("clean", "-n")
        self.git("clean", "-f")
        self.assertTrue((self.ws / "private").is_file(), (matched, preview))
        self.assertEqual((self.ws / "private").read_text(), "only copy")
        self.assertFalse((self.ws / "ordinary").exists())
        self.assertEqual(preview, b"Would remove ordinary\n")
        self.assertEqual((matched.returncode, matched.stdout), (expected.returncode, expected.stdout))

    def test_clean_x_preserves_case_policy_for_explicit_excludes(self):
        run(self.seed, GIT, "config", "core.ignoreCase", "true")
        (self.seed / ".gitignore").write_text("private\nremove\n")
        self.start()
        for repo, exe in [(self.seed, GIT), (self.ws, self.shim)]:
            (repo / "private").write_bytes(b"keep")
            (repo / "remove").touch()
            preview = run(repo, exe, "clean", "-nx", "-e", "PRIVATE")
            self.assertEqual(preview.stdout, b"Would remove remove\n")
            run(repo, exe, "clean", "-fx", "-e", "PRIVATE")
            self.assertEqual((repo / "private").read_bytes(), b"keep")
            self.assertFalse((repo / "remove").exists())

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

    def test_literal_exclude_arguments(self):
        self.start()
        for name in ("#keep", "trailing ", "one\ntwo"):
            with self.subTest(name=name):
                (self.ws / name).write_text("only copy")
                self.assertEqual(self.git("clean", "-nx", "-e", name, "--", name), b"")
                self.git("clean", "-fx", "-e", name, "--", name)
                self.assertEqual((self.ws / name).read_text(), "only copy")
                (self.ws / name).unlink()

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


class CheckIgnore(Fixture):
    def setUp(self):
        super().setUp()
        (self.seed / "sub").mkdir()
        (self.seed / "sub/.gitignore").write_text("# local\n\n*.tmp\n")
        (self.seed / "tracked.log").write_text("base")
        run(self.seed, GIT, "add", "tracked.log")
        (self.seed / ".gitignore").write_text("# comment\n*.log\n!keep.log\n/build/\n--dash\n")
        (self.seed / ".git/info/exclude").write_text("# info\nignored-info\n")
        global_rules = self.root / "global-rules"
        global_rules.write_text("# global\n\nignored-global\n")
        run(self.seed, GIT, "config", "core.excludesFile", global_rules)
        self.start()

    def compare(self, *args, subdir="", data=None):
        with self.subTest(args=args, subdir=subdir, data=data):
            expected = run(self.seed / subdir, GIT, "check-ignore", *args, data=data, check=False)
            actual = run(self.ws / subdir, self.shim, "check-ignore", *args, data=data, check=False)
            self.assertEqual((actual.returncode, actual.stdout), (expected.returncode, expected.stdout),
                             (actual.stderr, expected.stderr))

    def test_index(self):
        for root, exe in ((self.seed, GIT), (self.ws, self.shim)):
            (root / "added.log").touch()
            run(root, exe, "add", "-f", "added.log")
            (root / "intent.log").touch()
            run(root, exe, "add", "-N", "-f", "intent.log")
        names = ("tracked.log", "added.log", "intent.log")
        self.compare(*names)
        self.compare("-v", "--no-index", *names)
        self.compare("-q", "tracked.log")
        self.compare("-q", "--no-index", "tracked.log")
        for root, exe in ((self.seed, GIT), (self.ws, self.shim)):
            run(root, exe, "rm", "--cached", "tracked.log")
        self.compare("-v", *names)
        self.compare("--no-index", "--index", *names)

    def test_origins(self):
        self.compare("-v", "ignored-global", "ignored-info", "sub/name.tmp", "build/sub/file", "keep.log")
        self.compare("keep.log")
        self.compare("-v", "keep.log")
        self.compare("-vn", "ordinary", "keep.log", "tracked.log", "build/")
        self.compare("-v", "--", "--dash", "a.log", "--dash")
        self.compare("-v", "../ignored-info", "./foo.tmp", "../sub//foo.tmp", "../build/a",
                     "nested/../b.tmp", subdir="sub")
        self.compare("-v", "../outside.log")
        self.compare("-v", "../../outside.log", subdir="sub")
        self.compare("-v", ":/ignored-info", subdir="sub")
        for root in (self.seed, self.ws):
            (root / "sub/.gitignore").write_text("# overlay\n\n# comment\n/overlay\n")
        self.compare("-v", "sub/overlay", "sub/name.tmp")

    def test_directories_and_relative_source(self):
        (self.seed / "local.rules").write_text("relative-source\n")
        run(self.seed, GIT, "config", "core.excludesFile", "local.rules")
        self.compare("-v", "relative-source")
        for root in (self.seed, self.ws):
            (root / ".gitignore").write_text("sub/\n*.log\n")
            (root / "link").symlink_to("sub")
        self.compare("-v", "sub", "sub/", "sub/.gitignore", "sub/other")
        self.compare("-v", "--no-index", "sub", "sub/", "sub/.gitignore")
        self.compare("-v", "--no-index", "link/x.log")
        for root, exe in ((self.seed, GIT), (self.ws, self.shim)):
            run(root, exe, "rm", "--cached", "sub/.gitignore")
        self.compare("-v", "sub", "sub/", "sub/.gitignore", "sub/other")
        absolute = self.ws / "absolute.log"
        self.assertEqual(self.git("check-ignore", str(absolute)), f"{absolute}\n".encode())
        self.assertEqual(run(self.ws, self.shim, "check-ignore", self.root / "outside.log",
                             check=False).returncode, 128)

    def test_input(self):
        self.compare("--stdin", "-v", data=b'--dash\nkeep.log\n"b\\tc.log"\n a.log\n')
        self.compare("--stdin", "-z", "-v", "-n", data=b"tracked.log\0a.log\0none\0sub/a.tmp\0")
        self.compare("--stdin", "-z", "--no-index", data=b"tracked.log\0a\nb.log\0")
        self.compare("-v", "tab\tname.log", "文件.log", 'a"b.log')
        self.compare("--stdin", data=b"")
        self.compare("--stdin", data=b"\n")
        for args in ((), ("",), ("-q", "a.log", "b.log"), ("-q", "-v", "a.log"), ("--stdin", "f"),
                     ("-z", "a.log"), ("-n", "none"), ("--unsupported",)):
            self.compare(*args)


if __name__ == "__main__":
    unittest.main()
