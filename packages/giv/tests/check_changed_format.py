"""Check Rust formatting on changed lines, without rewriting existing sources.

Run from the repository with --base <commit> --candidate <commit or WORKTREE>.
WORKTREE includes tracked and untracked files, excluding Git-ignored files.
New paths (including renames) are checked in full. A configuration or edition
change also checks all Rust files in full. Exit 1 means formatting violations;
exit 2 means the check could not run. Rustup must already have toolchain 1.93.0.
"""

import argparse
from difflib import SequenceMatcher
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib

PACKAGE = "packages/giv/"
CONFIG = PACKAGE + "rustfmt.toml"
MANIFEST = PACKAGE + "Cargo.toml"
FORMATTER = ["rustup", "run", "1.93.0", "rustfmt"]


def run(command, *, cwd, data=None):
    result = subprocess.run(command, cwd=cwd, input=data, capture_output=True)
    if result.returncode:
        detail = result.stderr.decode("utf-8", errors="replace")[:4000]
        raise RuntimeError(f"{command!r} exited {result.returncode}: {detail}")
    return result.stdout


def git(repo, *args):
    return run(["git", *args], cwd=repo)


def revision(repo, ref):
    return (
        git(repo, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}")
        .decode()
        .strip()
    )


class Snapshot:
    def __init__(self, repo, ref):
        self.repo = repo
        self.ref = "WORKTREE" if ref == "WORKTREE" else revision(repo, ref)
        self.entries = {}
        if self.ref == "WORKTREE":
            names = git(
                repo,
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
                PACKAGE,
            )
            self.entries = {
                os.fsdecode(name): None for name in names.split(b"\0") if name
            }
        else:
            for entry in git(repo, "ls-tree", "-rz", self.ref, "--", PACKAGE).split(
                b"\0"
            ):
                if entry:
                    metadata, name = entry.split(b"\t", 1)
                    mode, kind, oid = metadata.split()
                    self.entries[os.fsdecode(name)] = (mode, kind, oid)

    def read(self, path):
        if path not in self.entries:
            return None
        if self.ref == "WORKTREE":
            source = self.repo / path
            if source.is_symlink():
                raise RuntimeError(f"cannot format symlink: {path}")
            try:
                return source.read_bytes()
            except FileNotFoundError:
                return None
        mode, kind, oid = self.entries[path]
        if kind != b"blob" or mode not in (b"100644", b"100755"):
            raise RuntimeError(f"not a regular source file: {path}")
        return git(self.repo, "cat-file", "blob", oid.decode())


def ranges(before, after, *, target):
    """Return half-open changed line ranges, retaining zero-length boundaries."""
    diff = SequenceMatcher(
        None,
        before.splitlines(keepends=True),
        after.splitlines(keepends=True),
        autojunk=False,
    )
    return [
        (j1, j2) if target else (i1, i2)
        for tag, i1, i2, j1, j2 in diff.get_opcodes()
        if tag != "equal"
    ]


def overlaps(left, right):
    # Deletions and formatting insertions refer to the gap between lines. Both
    # neighbors touch that gap, including the beginning/end of the file.
    a, b = left
    c, d = right
    if a == b:
        return c <= a <= d
    if c == d:
        return a <= c <= b
    return max(a, c) < min(b, d)


def edition(manifest):
    if manifest is None:
        return None
    return tomllib.loads(manifest.decode("utf-8"))["package"]["edition"]


def check(repo, base_ref, candidate_ref):
    base = Snapshot(repo, base_ref)
    candidate = Snapshot(repo, candidate_ref)
    config = candidate.read(CONFIG)
    current_edition = edition(candidate.read(MANIFEST))
    if config is None or current_edition not in ("2015", "2018", "2021", "2024"):
        raise RuntimeError(
            "candidate must contain rustfmt.toml and an explicit supported Cargo edition"
        )
    settings_changed = config != base.read(CONFIG) or current_edition != edition(
        base.read(MANIFEST)
    )
    version = run([*FORMATTER, "--version"], cwd=repo).decode().strip()
    report = {
        "base": base.ref,
        "candidate": candidate.ref,
        "worktree_head": revision(repo, "HEAD")
        if candidate.ref == "WORKTREE"
        else None,
        "formatter": version,
        "toolchain": "1.93.0",
        "edition": current_edition,
        "config_sha256": hashlib.sha256(config).hexdigest(),
        "settings_changed": settings_changed,
        "range_coordinates": "zero-based half-open candidate source lines; empty range is a boundary",
        "files": [],
    }
    with tempfile.TemporaryDirectory(prefix="giv-format-") as directory:
        config_path = Path(directory) / "rustfmt.toml"
        config_path.write_bytes(config)
        for path in sorted(name for name in candidate.entries if name.endswith(".rs")):
            source = candidate.read(path)
            if source is None:
                continue
            before = base.read(path)
            if before == source and not settings_changed:
                continue
            changed = ranges(before or b"", source, target=True)
            formatted = run(
                [
                    *FORMATTER,
                    "--emit",
                    "stdout",
                    "--edition",
                    current_edition,
                    "--config-path",
                    str(config_path),
                ],
                cwd=repo,
                data=source,
            )
            # Both lists use the unformatted candidate's line numbers. Never
            # compare baseline or formatted-output offsets against each other.
            formatting = ranges(source, formatted, target=False)
            whole_file = before is None or settings_changed
            violations = [
                span
                for span in formatting
                if whole_file or any(overlaps(span, edit) for edit in changed)
            ]
            report["files"].append(
                {
                    "path": path,
                    "source_sha256": hashlib.sha256(source).hexdigest(),
                    "whole_file": whole_file,
                    "changed_ranges": changed,
                    "format_ranges": formatting,
                    "violations": violations,
                }
            )
    report["passed"] = not any(file["violations"] for file in report["files"])
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True, help="baseline commit (must exist)")
    parser.add_argument(
        "--candidate", required=True, help="candidate commit or WORKTREE"
    )
    parser.add_argument(
        "--repo",
        type=Path,
        default=Path.cwd(),
        help="directory within the Git repository",
    )
    args = parser.parse_args()
    try:
        repo = Path(os.fsdecode(git(args.repo, "rev-parse", "--show-toplevel")).strip())
        if args.base == "WORKTREE":
            raise RuntimeError("base must be a commit, not WORKTREE")
        report = check(repo, args.base, args.candidate)
    except (OSError, RuntimeError, ValueError, KeyError) as error:
        print(json.dumps({"passed": False, "error": str(error)}, indent=2))
        return 2
    print(json.dumps(report, indent=2))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
