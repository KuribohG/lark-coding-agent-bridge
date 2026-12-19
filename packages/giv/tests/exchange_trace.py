"""Generate TLA replay traces from the real Giv fallback-exchange daemon."""

import argparse
import ctypes
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from durability import mounted
from reliability import GIV
from transactions import Repo

if not __debug__:
    raise RuntimeError("run without -O")


def exchange(a, b):
    libc = ctypes.CDLL(None, use_errno=True)
    rc = libc.renameat2(-100, os.fsencode(a), -100, os.fsencode(b), 2)
    return rc, ctypes.get_errno()


def compile_library(root):
    library = root / "model-trace-barrier.so"
    source = Path(__file__).with_name("model_trace_barrier.c")
    command = [
        "cc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror",
        str(source), "-o", str(library), "-ldl",
    ]
    subprocess.run(command, check=True)
    return library


def seed(root, kind, env):
    repo = Repo(root)
    with mounted(root, env):
        ws = repo.create("w", "topic")
        if kind == "files":
            (ws / "a").write_text("source")
            (ws / "b").write_text("target")
        elif kind == "directories":
            for name in ("a", "b"):
                (ws / name).mkdir()
                (ws / name / "file").write_text(name)
        elif kind == "symlink":
            (ws / "a").symlink_to("source-link")
            (ws / "b").write_text("target")
        else:
            raise AssertionError(kind)
        (ws / "unrelated").write_text("keep")
    state = repo.state / "w"
    assert (state / "upper/a").lstat()
    assert (state / "upper/b").lstat()
    return repo


def trace_env(base, library, state, ipc, crash_at=0):
    env = dict(base)
    env.update(
        LD_PRELOAD=str(library),
        GIV_BARRIER_NO_EXCHANGE="1",
        GIV_TLA_TRACE_ROOT=str(state),
        GIV_TLA_TRACE_DIR=str(ipc),
        GIV_TLA_TRACE_CRASH_AT=str(crash_at),
    )
    return env


def wait_blocked(ipc, last):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        request = blocked_request(ipc, last)
        if request:
            return request
        time.sleep(0.005)
    raise AssertionError("timed out waiting for traced exchange syscall")


def blocked_request(ipc, last):
    blocked = ipc / "blocked"
    if not blocked.exists():
        return None
    try:
        lines = blocked.read_text().splitlines()
        seq = int(lines[0])
        if seq > last and len(lines) >= 3:
            return seq, lines[1], lines[2]
    except (OSError, ValueError, IndexError):
        pass
    return None


def release(ipc, seq):
    (ipc / "release").write_text(str(seq))


class Observer:
    def __init__(self, state):
        self.state = state / "w"
        self.upper = self.state / "upper"
        self.source = (self.upper / "a").lstat().st_ino
        self.target = (self.upper / "b").lstat().st_ino
        assert self.source != self.target

    def identity(self, path):
        try:
            stat = path.lstat()
        except FileNotFoundError:
            stat = None
        if stat is None:
            return 0
        if stat.st_ino == self.source:
            return 1
        if stat.st_ino == self.target:
            return 2
        raise AssertionError(f"unexpected inode at {path}: {stat.st_ino}")

    def layout(self):
        return {
            "src": self.identity(self.upper / "a"),
            "dst": self.identity(self.upper / "b"),
            "hold": self.identity(self.state / "exchange-data"),
        }

    def view(self, phase, plan):
        layout = self.layout()
        return {
            "visible": layout,
            "durable": dict(layout),
            "journal": (self.state / "exchange.json").is_file(),
            "phase": phase,
            "plan": plan,
        }


PLANS = ("from", "to", "kept", "finish")


def plan_for(kind, path, root):
    state = root / "state/ws/w"
    if kind == "rename" and path == str(state / "exchange-data"):
        return "from"
    if kind == "rename" and path == str(state / "upper/a"):
        return "to"
    if kind == "rename" and path == str(state / "upper/b"):
        return "kept"
    if kind == "unlink" and path == str(state / "exchange.json"):
        return "finish"
    raise AssertionError((kind, path))


def trace_name(kind, writeback, stage):
    outcome = "success" if stage == 0 else f"crash-{stage}"
    return f"exchange/{kind}/wb-{writeback}/{outcome}"


def recover_daemon(root, env, observer, completed, steps):
    mount, control = root / "mount", root / "ctl"
    daemon = subprocess.Popen(
        [
            GIV, "daemon", "--repo", root / "repo", "--state", root / "state",
            "--control", control, "--threads", "8", mount,
        ],
        env=env,
    )
    try:
        ipc = Path(env["GIV_TLA_TRACE_DIR"])
        last = 0
        recovery_barriers = 0
        expected = PLANS[completed:]
        deadline = time.monotonic() + 20
        while not (mount.is_mount() and control.is_socket()):
            assert daemon.poll() is None, f"recovery daemon exited with {daemon.returncode}"
            assert time.monotonic() < deadline, "recovery mount did not become ready"
            request = blocked_request(ipc, last)
            if request:
                seq, syscall, path = request
                last = seq
                plan = plan_for(syscall, path, root)
                assert recovery_barriers < len(expected), (plan, expected)
                assert plan == expected[recovery_barriers], (plan, expected)
                op = "replan" if recovery_barriers == 0 else "next_ready"
                steps.append({"op": op, "view": observer.view("ready", plan)})
                release(ipc, seq)
                recovery_barriers += 1
            time.sleep(0.005)
        assert recovery_barriers == len(expected), (recovery_barriers, expected)
        return recovery_barriers
    finally:
        if daemon.poll() is None:
            daemon.kill()
        daemon.wait(timeout=10)
        subprocess.run(
            ["fusermount3", "-uz", str(mount)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        assert not mount.is_mount()


def run_scenario(root, library, kind, writeback, crash_stage):
    base_env = dict(os.environ, GIV_WRITEBACK=str(writeback))
    repo = seed(root, kind, base_env)
    state = repo.state / "w"
    observer = Observer(repo.state)
    ipc = root / "trace-ipc"
    ipc.mkdir()
    steps = []

    with ThreadPoolExecutor(1) as pool:
        with mounted(root, trace_env(base_env, library, state, ipc, crash_stage)):
            future = pool.submit(exchange, repo.mount / "w/a", repo.mount / "w/b")
            last = 0
            completed = 0
            crashed = False
            while completed < len(PLANS):
                seq, syscall, path = wait_blocked(ipc, last)
                last = seq
                plan = plan_for(syscall, path, root)
                assert plan == PLANS[completed], (plan, completed, PLANS)
                op = "first_ready" if completed == 0 else "next_ready"
                steps.append({"op": op, "view": observer.view("ready", plan)})
                if crash_stage and seq == crash_stage:
                    steps.append({"op": "crash", "view": observer.view("crashed", "none")})
                    crashed = True
                    break
                release(ipc, seq)
                completed += 1

            if not crashed:
                rc, error = future.result(timeout=20)
                assert rc == 0, (rc, error)
            else:
                rc, error = future.result(timeout=20)
                assert rc != 0 and error, (rc, error)

    if crashed:
        steps.append({"op": "restart", "view": observer.view("running", "none")})
        shutil.rmtree(ipc)
        ipc.mkdir()
        recover_daemon(
            root,
            trace_env(base_env, library, state, ipc, 0),
            observer,
            completed,
            steps,
        )

    assert not (state / "exchange.json").exists()
    assert not (state / "exchange-data").exists()
    steps.append({"op": "finish", "view": observer.view("done", "none")})
    assert observer.layout() == {"src": 2, "dst": 1, "hold": 0}
    return {"name": trace_name(kind, writeback, crash_stage), "steps": steps}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trace-dir", type=Path, required=True)
    args = parser.parse_args()
    args.trace_dir.mkdir(parents=True, exist_ok=True)

    traces = []
    with tempfile.TemporaryDirectory(prefix="giv-tla-trace-") as directory:
        root = Path(directory)
        library = compile_library(root)
        for writeback in (0, 1):
            for kind in ("files", "directories", "symlink"):
                for stage in (0, 1, 2, 3, 4):
                    case = root / f"case-{writeback}-{kind}-{stage}"
                    case.mkdir()
                    trace = run_scenario(case, library, kind, writeback, stage)
                    traces.append(trace)
                    joined = ",".join(step["op"] for step in trace["steps"])
                    print(f"{trace['name']}: {len(trace['steps'])} snapshots: {joined}", flush=True)

    output = args.trace_dir / "traces.json"
    output.write_text(json.dumps(traces, indent=2))
    print(f"Wrote {len(traces)} traces to {output}", flush=True)


if __name__ == "__main__":
    main()
