"""Linux CLI regressions for exec and TAP. Run with python3 exec_timeouts.py /path/to/giv."""

import ctypes
import errno
import json
import os
import pty
import select
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest


class ExecTimeouts(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Take ownership of orphaned fixture processes so even failed tests reap them.
        if ctypes.CDLL(None).prctl(36, 1, 0, 0, 0):  # PR_SET_CHILD_SUBREAPER
            raise OSError("could not become a child subreaper")
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)
        cls.root = Path(cls.tmp.name)
        cls.repo = cls.root / "repo.giv"
        cls.env = dict(os.environ, TMPDIR=str(cls.root))
        git = ["git", "-C", cls.root]
        subprocess.run([*git, "init", "-qb", "main"], check=True)
        (cls.root / "input").write_text("hello")
        subprocess.run([*git, "add", "input"], check=True)
        subprocess.run([*git, "-c", "user.name=test", "-c", "user.email=test@example.invalid",
                        "commit", "-qm", "fixture"], check=True)
        subprocess.run([GIV, "init", "--from-git", cls.root, cls.repo], check=True, env=cls.env)
        cls.common = ["--repo", cls.repo, "--rev", "main", "--mode", "materialize"]
        cls.pid = cls.root / "sleeper"

    def tearDown(self):
        if self.pid.exists():
            pid = int(self.pid.read_text())
            self.pid.unlink()
            try:
                deadline = time.monotonic() + 0.5
                while os.waitpid(pid, os.WNOHANG)[0] == 0:
                    if not self.escaped and time.monotonic() < deadline:
                        time.sleep(0.01)
                        continue
                    os.kill(pid, signal.SIGKILL)
                    os.waitpid(pid, 0)
                    if not self.escaped:
                        self.fail("command left a running descendant")
                    break
            except ChildProcessError:
                pass  # Already reaped by the shell.

    def invoke(self, *args, expected=0):
        start = time.monotonic()
        result = subprocess.run([GIV, *args], capture_output=True, text=True, timeout=10, env=self.env)
        elapsed = time.monotonic() - start
        self.assertEqual(result.returncode, expected, result)
        self.assertLess(elapsed, 3, f"waited for descendant EOF or missed timeout ({elapsed:.2f}s)")
        return result

    def shell(self, last, *, escaped=False):
        self.escaped = escaped
        return ["sh", "-c", f'echo out; echo err >&2; {"setsid " if escaped else ""}sleep 5 & '
                f'echo $! > "$1"; {last}', "fixture", str(self.pid)]

    def test_foreground_input(self):
        for flags in ([], ["--json"], ["--timeout-secs", "1"], ["--timeout-secs", "1", "--json"]):
            with self.subTest(flags=flags):
                pid, master = pty.fork()
                if pid == 0:
                    signal.signal(signal.SIGTTIN, signal.SIG_DFL)
                    os.execve(GIV, [GIV, "exec", *self.common, *flags, "--", sys.executable, "-c",
                                    "import os; assert os.tcgetpgrp(0) == os.getpgrp(); "
                                    "assert input() == 'hello'; print('read-ok')"], self.env)
                try:
                    os.write(master, b"hello\n")
                    output = bytearray()
                    deadline = time.monotonic() + 5
                    while select.select([master], [], [], max(0, deadline - time.monotonic()))[0]:
                        try:
                            data = os.read(master, 4096)
                        except OSError as exc:
                            if exc.errno != errno.EIO:
                                raise
                            break
                        if not data:
                            break
                        output.extend(data)
                    else:
                        os.kill(pid, signal.SIGKILL)
                        self.fail("command did not finish on the controlling terminal")
                finally:
                    os.close(master)
                    _, status = os.waitpid(pid, 0)
                self.assertEqual(os.waitstatus_to_exitcode(status), 0, output)
                self.assertIn(b"read-ok", output)

    def test_plain_timeout(self):
        result = self.invoke("exec", *self.common, "--timeout-secs", "1", "--",
                             *self.shell("wait"), expected=124)
        self.assertEqual(result.stdout, "out\n")
        self.assertIn("timed out", result.stderr)

    def test_json_timeout(self):
        result = self.invoke("exec", *self.common, "--timeout-secs", "1", "--json", "--",
                             *self.shell("wait"), expected=124)
        report = json.loads(result.stdout)
        self.assertEqual(report["exit_code"], 124)
        self.assertEqual(report["status"], "fail")
        self.assertEqual(report["stdout_tail"], "out\n")
        self.assertIn("timed out", report["stderr_tail"])

    def test_json_parent_exit(self):
        result = self.invoke("exec", *self.common, "--timeout-secs", "1", "--json", "--",
                             *self.shell("exit 7"), expected=7)
        report = json.loads(result.stdout)
        self.assertEqual(report["exit_code"], 7)
        self.assertEqual(report["stderr_tail"], "err\n")

    def test_untimed_parent_exit(self):
        result = self.invoke("exec", *self.common, "--json", "--", *self.shell("exit 0"))
        self.assertEqual(json.loads(result.stdout)["stdout_tail"], "out\n")

    def test_escaped_writer_cannot_block_final_drain(self):
        result = self.invoke(
            "exec", *self.common, "--json", "--timeout-secs", "1", "--", *self.shell("wait", escaped=True),
            expected=124)
        self.assertIn("timed out", json.loads(result.stdout)["stderr_tail"])

    def test_full_pipes_and_tail(self):
        script = 'import os; os.write(1,b"x"*500000+b"out"); os.write(2,b"y"*500000+b"err")'
        result = self.invoke("exec", *self.common, "--timeout-secs", "2", "--json", "--",
                             sys.executable, "-c", script)
        report = json.loads(result.stdout)
        self.assertTrue(report["stdout_tail"].endswith("out"))
        self.assertTrue(report["stderr_tail"].endswith("err"))

    def tap(self, cmd, *, build=False, expected=0):
        target = {"name": "test", "cmd": cmd}
        cfg = {"defaults": {"timeout_secs": 1}, "target": [target]}
        if build:
            cfg["build"] = [{"name": "prepare", "cmd": cmd}]
            target.update(build="prepare", cmd=["true"])
        path = self.root / "tap.json"
        path.write_text(json.dumps(cfg))
        result = self.invoke("tap", "run", *self.common, "--json", "--no-cache", "--config", path,
                             "--build-dir", self.root / "build", expected=expected)
        return json.loads(result.stdout)

    def test_tap_external_cancellation_stops_all_command_groups(self):
        for phase in ("build", "discover", "target"):
            with self.subTest(phase=phase):
                scripts = []
                ready = []
                for index in range(2 if phase == "target" else 1):
                    path = self.root / f"pid-{phase}-{index}"
                    ready.append(path)
                    scripts.append({"name": f"test{index}", "cmd": [
                        "sh", "-c", 'sleep 8 & echo "$$ $!" > "$1"; wait', "fixture", str(path)]})
                config = {phase: scripts, "defaults": {"jobs": 2, "timeout_secs": 10}}
                if phase == "build":
                    config["target"] = [{"name": "test", "cmd": ["true"], "build": "test0"}]
                path = self.root / "cancel.json"
                path.write_text(json.dumps(config))
                with subprocess.Popen([GIV, "tap", "run", *self.common, "--json", "--no-cache",
                                       "--config", path], start_new_session=True, env=self.env,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
                    try:
                        deadline = time.monotonic() + 5
                        while not all(p.exists() and p.stat().st_size for p in ready):
                            self.assertIsNone(proc.poll())
                            self.assertLess(time.monotonic(), deadline)
                            time.sleep(0.01)
                        os.killpg(proc.pid, signal.SIGTERM)
                        proc.communicate(timeout=3)
                        self.assertNotEqual(proc.returncode, 0)
                        for p in ready:
                            for pid in map(int, p.read_text().split()):
                                stat = Path(f"/proc/{pid}/stat")
                                if stat.exists():
                                    self.assertIn(stat.read_text().split()[2], ("Z", "X"))
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                            proc.wait()
                        for p in ready:
                            if p.exists():
                                for pid in map(int, p.read_text().split()):
                                    try:
                                        owned, _ = os.waitpid(pid, os.WNOHANG)
                                        if not owned:
                                            os.kill(pid, signal.SIGKILL)
                                            os.waitpid(pid, 0)
                                    except ChildProcessError:
                                        pass

    def test_tap_target_timeout(self):
        report = self.tap(self.shell("wait"), expected=1)
        self.assertEqual(report["targets"][0]["exit_code"], 124)

    def test_tap_build_timeout(self):
        report = self.tap(self.shell("wait"), build=True, expected=1)
        self.assertEqual(report["builds"][0]["exit_code"], 124)
        self.assertIn("timed out", report["builds"][0]["stderr_tail"])

    def test_tap_build_parent_exit(self):
        report = self.tap(self.shell("exit 0"), build=True)
        self.assertTrue(report["ok"])
        self.assertEqual(report["builds"][0]["status"], "pass")


if __name__ == "__main__":
    GIV = Path(sys.argv.pop(1)).resolve()
    unittest.main(verbosity=2)
