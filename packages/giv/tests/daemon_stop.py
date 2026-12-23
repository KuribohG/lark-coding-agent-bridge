"""Exercise the Linux human CLI against disposable, process-backed control sockets.

Run with GIV=/absolute/path/to/giv python3 tests/daemon_stop.py.
Append "live" to run the stop/ensure test on an isolated FUSE mount.
Set GIV_TEST_MOUNT_PARENT if the system disallows mounting under TMPDIR.
"""

from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import unittest


def peer(mode):
    listener = socket.socket(socket.AF_UNIX)
    listener.bind("control.sock")
    listener.listen()
    listener.settimeout(6)
    print("ready", flush=True)
    conn, _ = listener.accept()
    conn.settimeout(6)
    wire = conn.makefile("rb")
    assert json.loads(wire.readline())["op"] == "stat"
    if mode == "stat-drop":
        return
    if mode == "stat-error":
        conn.sendall(b'{"ok":false,"error":"stat refused"}\n')
        return
    if mode == "replace":
        # A second connect here would target an unrelated daemon.
        os.unlink("control.sock")
        replacement = socket.socket(socket.AF_UNIX)
        replacement.bind("control.sock")
        replacement.listen()
        replacement.settimeout(4)
    conn.sendall(b'{"ok":true,"workspaces":0}\n')
    line = wire.readline()
    if not line:
        # Also recognize clients that open a second connection for shutdown.
        conn, _ = (replacement if mode == "replace" else listener).accept()
        conn.settimeout(4)
        line = conn.makefile("rb").readline()
        if mode == "replace":
            Path("wrong-instance").touch()
    assert json.loads(line)["op"] == "shutdown"
    if mode == "shutdown-drop":
        return
    if mode == "reject":
        conn.sendall(b'{"ok":false,"error":"shutdown refused"}\n')
        return
    if mode == "replace":
        replacement.close()
    conn.sendall(b'{"ok":true}\n')
    wire.close()
    conn.close()
    listener.close()
    os.unlink("control.sock")
    print("accepted", flush=True)
    # No socket, mount or lock remains. The original process is still alive.
    sys.stdin.readline()


class Stop(unittest.TestCase):
    def setUp(self):
        self.giv = str(Path(os.environ["GIV"]).resolve(strict=True))
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.root = Path(root.name)
        self.env = dict(os.environ, HOME=root.name, GIV_HOME=root.name)
        entry = dict(slug="fixture", git_repo=root.name, repo_dir=root.name,
                     state_dir=root.name, mount=str(self.root / "mount"),
                     control="control.sock", default_ws="w", created_at=0)
        (self.root / "registry.json").write_text(json.dumps({"entries": {"fixture": entry}}))

    @contextmanager
    def server(self, mode):
        with subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "peer", mode],
                              cwd=self.root, env=self.env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as proc:
            try:
                self.assertEqual(proc.stdout.readline().strip(), "ready")
                yield proc
            finally:
                proc.stdin.close()
                try:
                    proc.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
                self.assertEqual(proc.returncode, 0)

    def cli(self, action="stop"):
        return subprocess.run([self.giv, "daemon", action, "fixture"], cwd=self.root, env=self.env,
                              capture_output=True, text=True, timeout=10)

    def test_errors_are_not_success(self):
        for mode, message in [("stat-drop", "cannot determine"), ("stat-error", "stat refused"),
                              ("shutdown-drop", "shutdown request failed"), ("reject", "shutdown refused")]:
            with self.subTest(mode=mode), self.server(mode):
                result = self.cli()
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(message, result.stderr)
                self.assertNotIn("stopped", result.stdout)
            (self.root / "control.sock").unlink()

    def test_missing_socket_requires_released_locks(self):
        for lock in ("control.lock", ".giv-state.lock"):
            with (self.root / lock).open("w") as held:
                fcntl.flock(held, fcntl.LOCK_EX)
                result = self.cli()
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("unknown", result.stderr)
                self.assertIn("unknown", self.cli("status").stdout)
        self.assertIn("already stopped", self.cli().stdout)

    def test_waits_for_original_peer_even_after_unlink(self):
        for mode in ("delay", "replace"):
            with self.subTest(mode=mode), self.server(mode) as server:
                with subprocess.Popen([self.giv, "daemon", "stop", "fixture"], cwd=self.root,
                                      env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                      text=True) as stop:
                    try:
                        self.assertEqual(server.stdout.readline().strip(), "accepted")
                        self.assertFalse((self.root / "wrong-instance").exists())
                        with self.assertRaises(subprocess.TimeoutExpired):
                            stop.wait(timeout=0.2)
                    finally:
                        server.stdin.close()
                    out, err = stop.communicate(timeout=5)
                    self.assertEqual(stop.returncode, 0, err)
                    self.assertIn("fixture: stopped", out)


def live():
    giv = str(Path(os.environ["GIV"]).resolve(strict=True))
    with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory(
        dir=os.environ.get("GIV_TEST_MOUNT_PARENT")
    ) as mnt:
        root, mount = Path(tmp), Path(mnt)
        env = dict(os.environ, GIV_HOME=tmp, HOME=tmp, GIV_AUTO_SNAP_SECS="0",
                   GIT_AUTHOR_NAME="fixture", GIT_AUTHOR_EMAIL="test@example.invalid",
                   GIT_COMMITTER_NAME="fixture", GIT_COMMITTER_EMAIL="test@example.invalid")

        def run(*args, check=True):
            proc = subprocess.run(args, cwd=root, env=env, timeout=50, check=check,
                                  text=True, stdout=subprocess.PIPE)
            print(*args[1:], proc.stdout.strip(), flush=True)
            return proc.stdout.strip()

        run("git", "init", "-q", "-b", "main", "seed")
        (root / "seed/file").write_text("test")
        run("git", "-C", "seed", "add", "file")
        run("git", "-C", "seed", "commit", "-qm", "seed")
        run(giv, "init", "--copy", "--from-git", root / "seed", "--ref", "main", root / "repo")
        entry = dict(slug="fixture", git_repo=str(root / "seed"), repo_dir=str(root / "repo"),
                     state_dir=str(root / "state"), mount=mnt, control="ctl.sock",
                     default_ws="w", created_at=0)
        (root / "registry.json").write_text(json.dumps({"entries": {"fixture": entry}}))
        try:
            for attempt in range(2):
                assert "started" in run(giv, "daemon", "ensure", "fixture")
                assert mount.is_mount()
                if attempt == 0:
                    run(giv, "ctl", "--control", "ctl.sock", "ws_create", "name=w", "base=main")
                assert (mount / "w/file").read_text() == "test"
                assert run(giv, "daemon", "stop", "fixture") == "fixture: stopped"
                assert not mount.is_mount() and not (root / "ctl.sock").exists()
            assert "already stopped" in run(giv, "daemon", "stop", "fixture")
        finally:
            if (root / "ctl.sock").exists():
                run(giv, "daemon", "stop", "fixture", check=False)
            if mount.is_mount():
                run("fusermount3", "-uz", mount, check=False)
            assert not mount.is_mount()


if __name__ == "__main__":
    if sys.argv[1:2] == ["peer"]:
        peer(sys.argv[2])
    elif sys.argv[1:] == ["live"]:
        live()
    else:
        unittest.main()
