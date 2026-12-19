"""Exercise real Cargo through Giv instead of testing only file-system primitives.

Run with GIV=/absolute/path/to/giv and cargo on PATH. This covers the contracts that separate command tests missed:

* Cargo's target directory may live outside a Giv mount without rename/EIO failures.
* A changed source file synchronized into another workspace gets an mtime newer than the reused artifact, so Cargo
  rebuilds it instead of accepting a stale binary as Fresh.
* An ignored Cargo config is preserved across sync, is reported by ``giv status``, and is still what Cargo reads.
* A small concurrent group of real Cargo builds can use the default target directory inside separate Giv workspaces.
"""

import concurrent.futures
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


GIV = Path(os.environ["GIV"]).resolve(strict=True)
GIT = Path(shutil.which("git") or "")
CARGO = Path(shutil.which(os.environ.get("CARGO", "cargo")) or "")
if not GIT.is_file() or not CARGO.is_file():
    raise RuntimeError("cargo_contract.py requires git and cargo")
ADAPTER = Path(__file__).resolve().parent.parent / "contrib/giv-tap-cargo-discover.py"


def run(cwd: Path, *argv: object, env: dict[str, str] | None = None, timeout: int = 180):
    completed = subprocess.run(
        [str(arg) for arg in argv],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if completed.returncode:
        raise AssertionError(
            f"{argv} exited {completed.returncode}\nstdout:\n{completed.stdout[-2000:]}\nstderr:\n{completed.stderr[-4000:]}"
        )
    return completed


def wait_for(ok, what: str, timeout: float = 20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if ok():
            return
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {what}")


def main() -> None:
    root = Path(tempfile.mkdtemp(prefix="giv-cargo-contract-"))
    mount = root / "mount"
    state = root / "state"
    control = root / "control.sock"
    worker_control = root / "worker.sock"
    seed = root / "seed"
    repo = root / "repo.giv"
    log = (root / "givd.log").open("w")
    daemon = None
    try:
        mount.mkdir()
        seed.mkdir()
        run(seed, GIT, "init", "-q", "-b", "main")
        run(seed, GIT, "config", "user.name", "Cargo Contract")
        run(seed, GIT, "config", "user.email", "cargo@example.org")
        (seed / ".gitignore").write_text("target/\n.cargo/\n")
        (seed / "src").mkdir()
        (seed / "Cargo.toml").write_text(
            '[package]\nname = "giv-cargo-contract"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        (seed / "src/main.rs").write_text(
            'fn main() { println!("version=one"); }\n#[test]\nfn works() { assert_eq!(1, 1); }\n'
        )
        run(seed, CARGO, "generate-lockfile", "--offline")
        shutil.copyfile(ADAPTER, seed / "tap-cargo-discover.py")
        (seed / ".giv-tap.toml").write_text(
            '[defaults]\n'
            'hermetic = true\n'
            'trace_reads = false\n'
            'writable = true\n\n'
            '[[discover]]\n'
            'name = "rust"\n'
            'cmd = ["python3", "tap-cargo-discover.py", "--locked"]\n'
            'env = { CARGO_TARGET_DIR = "${GIV_TAP_BUILD_DIR}/cargo" }\n'
            'inputs = ["Cargo.toml", "src"]\n'
        )
        run(seed, GIT, "add", ".")
        run(seed, GIT, "commit", "-q", "-m", "initial Rust crate")
        run(root, GIV, "init", "--from-git", seed, "--ref", "main", "--copy", repo)
        daemon = subprocess.Popen(
            [
                str(GIV),
                "daemon",
                "--repo",
                str(repo),
                "--state",
                str(state),
                "--control",
                str(control),
                "--worker-control",
                str(worker_control),
                "--threads",
                "16",
                str(mount),
            ],
            stdout=log,
            stderr=log,
        )
        wait_for(lambda: control.is_socket() and mount.is_mount(), "givd mount")
        run(root, GIV, "ctl", "--control", control, "stat")

        # Two workspaces and one reused target outside Giv model a cached build followed by synchronized source.
        run(root, GIV, "ctl", "--control", control, "ws_create", "name=writer", "base=main")
        run(root, GIV, "ctl", "--control", control, "ws_create", "name=reader", "base=main")
        writer, reader = mount / "writer", mount / "reader"
        target = root / "target-outside"
        cargo_env = {**os.environ, "CARGO_TARGET_DIR": str(target), "CARGO_NET_OFFLINE": "true"}
        first = run(reader, CARGO, "run", "--quiet", "--offline", env=cargo_env)
        assert first.stdout.strip() == "version=one", first
        binary = target / "debug/giv-cargo-contract"
        binary_mtime = binary.stat().st_mtime_ns
        original_source_mtime = (reader / "src/main.rs").stat().st_mtime_ns

        # The changed source is deliberately stamped older than the cached binary. Sync changes content, not timestamps;
        # Giv must therefore advance this changed path's timestamp before handing the tree to an incremental builder.
        (writer / "src/main.rs").write_text(
            'fn main() { println!("version=two"); }\n#[test]\nfn works() { assert_eq!(1, 1); }\n'
        )
        os.utime(writer / "src/main.rs", ns=(original_source_mtime, original_source_mtime))
        committed = json.loads(run(writer, GIV, "commit", "-m", "cargo version two").stdout)
        # Leave a measurable gap for coarser timestamp grains before sync materializes the changed path.
        time.sleep(0.05)
        run(
            root,
            GIV,
            "sync",
            "--control",
            control,
            "--ws",
            "reader",
            committed["commit_oid"],
            "--mode",
            "reset",
        )
        synchronized = reader / "src/main.rs"
        assert "version=two" in synchronized.read_text()
        assert synchronized.stat().st_mtime_ns > binary_mtime, (
            synchronized.stat().st_mtime_ns,
            binary_mtime,
        )
        second = run(reader, CARGO, "run", "--quiet", "--offline", env=cargo_env)
        assert second.stdout.strip() == "version=two", second

        # TAP consumes the neutral JSON discovery protocol. Cargo-specific parsing lives in the project-side adapter,
        # not in TAP, and the adapter supplies stable package-qualified identities.
        tap = json.loads(
            run(
                root,
                GIV,
                "tap",
                "run",
                "--repo",
                repo,
                "--daemon-socket",
                control,
                "--rev",
                committed["commit_oid"],
                "--json",
            ).stdout
        )
        assert tap["ok"] is True and tap["total"] == 1, tap
        assert tap["targets"][0]["name"] == "rust:root/giv-cargo-contract", tap

        # The ignored file remains local, is reported, and really changes Cargo's effective configuration.
        (reader / ".cargo").mkdir()
        (reader / ".cargo/config.toml").write_text('[build]\ntarget-dir = "build/cargo"\n')
        status = json.loads(run(reader, GIV, "status", "--json").stdout)
        assert status["ignored_build_config"] == [".cargo/config.toml"], status
        metadata = json.loads(
            run(reader, CARGO, "metadata", "--format-version=1", "--no-deps", "--offline").stdout
        )
        assert Path(metadata["target_directory"]) == reader / "build/cargo", metadata

        # A small real build fan-out uses Cargo's default target inside each Giv mount. It complements unit tests with
        # archive/rename/linker traffic while remaining small enough for normal CI.
        workspaces = []
        for index in range(4):
            name = f"inside-{index}"
            run(root, GIV, "ctl", "--control", control, "ws_create", f"name={name}", "base=main")
            workspaces.append(mount / name)
        inside_env = {key: value for key, value in os.environ.items() if key != "CARGO_TARGET_DIR"}
        inside_env.update(CARGO_NET_OFFLINE="true", CARGO_BUILD_JOBS="1")

        def build_inside(path: Path):
            built = run(path, CARGO, "build", "--offline", env=inside_env, timeout=300)
            ran = run(path, "target/debug/giv-cargo-contract", env=inside_env, timeout=30)
            assert ran.stdout.strip() == "version=one", ran
            return built

        with concurrent.futures.ThreadPoolExecutor(max_workers=len(workspaces)) as pool:
            list(pool.map(build_inside, workspaces))

        # The project-side adapter must provide distinct identities when two Cargo packages expose the same test target
        # name; TAP itself only consumes the neutral JSON protocol and rejects collisions generically.
        adapter_ws = root / "adapter-ws"
        (adapter_ws).mkdir()
        (adapter_ws / "Cargo.toml").write_text(
            '[workspace]\nmembers = ["a", "b"]\nresolver = "2"\n'
        )
        for package in ("a", "b"):
            crate = adapter_ws / package
            (crate / "src").mkdir(parents=True)
            (crate / "Cargo.toml").write_text(
                f'[package]\nname = "{package}"\nversion = "0.1.0"\nedition = "2021"\n'
                '[[bin]]\nname = "same-test"\npath = "src/main.rs"\n'
            )
            (crate / "src/main.rs").write_text(
                f'fn main() {{}}\n#[test]\nfn works() {{ assert_eq!({package!r}, {package!r}); }}\n'
            )
        adapter_env = {
            **os.environ,
            "GIV_WS_ROOT": str(adapter_ws),
            "CARGO_TARGET_DIR": str(root / "adapter-target"),
            "CARGO_NET_OFFLINE": "true",
        }
        discovered = json.loads(
            run(adapter_ws, "python3", ADAPTER, "--offline", env=adapter_env).stdout
        )
        assert sorted(target["name"] for target in discovered) == [
            "a/same-test",
            "b/same-test",
        ], discovered
    finally:
        if daemon is not None:
            try:
                run(root, GIV, "ctl", "--control", control, "shutdown", timeout=10)
            except Exception:
                daemon.terminate()
            try:
                daemon.wait(timeout=10)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait(timeout=10)
        if mount.is_mount():
            subprocess.run(
                [shutil.which("fusermount3") or "fusermount3", "-u", "-z", str(mount)],
                capture_output=True,
                check=False,
            )
        log.close()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
