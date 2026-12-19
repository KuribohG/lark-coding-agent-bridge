#!/usr/bin/env python3
"""Cargo discovery adapter for Giv TAP's build-tool-neutral JSON protocol.

This file intentionally lives outside the TAP implementation. TAP owns target uniqueness, scheduling, traces and
caching; Cargo-specific manifest parsing stays in this project-side adapter.
"""

import json
import os
from pathlib import Path
import subprocess
import sys


def portable_path(raw: str) -> str:
    path = Path(raw)
    root = os.environ.get("GIV_WS_ROOT")
    if root:
        try:
            return "$GIV_WS_ROOT/" + path.resolve().relative_to(Path(root).resolve()).as_posix()
        except ValueError:
            pass
    return raw


def package_dir(manifest_path: str) -> str:
    manifest = Path(manifest_path).resolve()
    root = Path(os.environ.get("GIV_WS_ROOT", manifest.parent)).resolve()
    try:
        relative = manifest.parent.relative_to(root)
        return relative.as_posix() if relative.parts else "root"
    except ValueError:
        return manifest.parent.name or "root"


def main() -> int:
    cargo = os.environ.get("CARGO", "cargo")
    process = subprocess.run(
        [cargo, "test", "--no-run", "--message-format=json", *sys.argv[1:]],
        capture_output=True,
        text=True,
    )
    if process.stderr:
        sys.stderr.write(process.stderr)
    if process.returncode:
        return process.returncode

    targets = []
    seen = set()
    for line in process.stdout.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("reason") != "compiler-artifact":
            continue
        if not message.get("profile", {}).get("test"):
            continue
        executable = message.get("executable")
        if not isinstance(executable, str):
            continue
        command_path = portable_path(executable)
        if command_path in seen:
            continue
        seen.add(command_path)
        target_name = message.get("target", {}).get("name", "test")
        package = package_dir(message.get("manifest_path", ""))
        extra = [executable] if Path(executable).is_file() else []
        targets.append({
            "name": f"{package}/{target_name}",
            "cmd": [command_path],
            "extra_fingerprints": extra,
        })
    json.dump(targets, sys.stdout)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
