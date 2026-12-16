"""Compare Git's index, worktree and committed tree after staging transitions."""

import re

ADD = (
    ("ordinary", "absent"),
    ("absent",),
    ("src", "absent"),
    ("*.c",),
    (":(glob)*.c",),
    (":(glob)src/*.c",),
    (":(literal)*.c",),
    (":(icase)ORDINARY",),
    (".", ":!src"),
    (":!src",),
    ("old",),
    ("-u", "new"),
    ("-u", "ordinary", "new"),
    ("-u", "docs"),
    ("-u", "docs/*.txt"),
    ("-u", "ordinary", "absent"),
    ("-u", "*.c"),
    ("-u", "src"),
    ("-A", "*.c"),
    (":(top)src",),
    (":(exclude)src",),
    ("ignored.tmp",),
    ("*.tmp",),
    ("-f", "*.tmp"),
    ("-f", "build"),
    ("-f", "."),
    ("-N", "*.c"),
    ("-N", "new"),
    ("-u", "."),
    ("--", "."),
    ("ordinary/", "src"),
    ("--dry-run", "absent"),
    ("--", "missing", "ordinary"),
    ("src/../ordinary",),
    ("src/", "ordinary"),
    ("src/", "old"),
    ("src", "new"),
    ("src", "*.tmp"),
    ("old", "*.c"),
    ("old", "*.no"),
    ("-A",),
    ("-A", ":!new"),
    ("ordinary", "old"),
    ("src", "ordinary", ":!ordinary"),
    ("new", "ignored.tmp"),
    (":(literal)ordinary", "src", "absent"),
)

AFTER_DELETE = (
    ("add", "-u"),
    ("add", "-u", "ordinary"),
    ("add", "-u", "new", "ordinary"),
    ("add", "-u", "new"),
    ("add", "-u", "."),
    ("add", "-A"),
    ("add", "-N", "ordinary"),
    ("add", "-N", "new"),
    ("add", "."),
    ("add", "ordinary"),
    ("add", "ordinary", "new"),
    ("add", "-u", "absent"),
    ("add", "-u", "src"),
    ("add", "new"),
    ("add", "-A", ":!new"),
    ("add", "--", "ordinary"),
    ("commit", "-am", "tracked changes"),
    ("reset", "--hard"),
    ("reset", "--mixed"),
    ("restore", "--staged", "ordinary"),
    ("restore", "--staged", "."),
    ("restore", "-SW", "."),
    ("stash", "push"),
    ("stash", "push", "-u"),
)


def compare(root, seed, git, shim, run, ws):
    version = run(root, git, "--version").stdout
    match = re.search(rb"git version (\d+)\.(\d+)", version)
    assert match, version
    legacy_update = tuple(map(int, match.groups())) < (2, 45)

    def outcome(w, exe, cmd, after_delete):
        def query(*args):
            return run(w, exe, *args).stdout

        if after_delete:
            (w / "ordinary").unlink()
            (w / "new").write_text("staged")
            (w / "old").write_text("edit")
            query("add", "-A")
            (w / "ordinary").write_text("replacement")
            (w / "new").write_text("later")
            (w / "old").write_text("a\nb\nc\n")
        else:
            (w / "build").mkdir()
            for p in (
                "ordinary",
                "src/main.c",
                "src/b.c",
                "new",
                "ignored.tmp",
                "build/tmp",
            ):
                (w / p).write_text("change")
        # Git before 2.45 sometimes accepted an untracked -u path and even
        # staged the other paths. Require modern Git's failure and unchanged
        # index on those hosts too, using the untouched reference checkout.
        untracked = "ordinary" if after_delete else "new"
        if (
            legacy_update
            and exe == git
            and cmd[:2] == ("add", "-u")
            and untracked in cmd[2:]
        ):
            failed = True
        else:
            failed = bool(run(w, exe, *cmd, check=False).returncode)
        index = sorted(query("ls-files", "-s").splitlines())
        files = tuple(
            (w / p).read_bytes() if (w / p).exists() else None
            for p in ("ordinary", "new", "old")
        )
        tree = (
            sorted(query("ls-tree", "-r", "HEAD").splitlines())
            if after_delete
            else None
        )
        return failed, index, files, tree

    commands = [("add", *args) for args in ADD] + list(AFTER_DELETE)
    for i, cmd in enumerate(commands):
        name = f"stage-parity-{i}"
        ref = root / name
        run(root, git, "clone", "-q", seed, ref)
        w = ws(name, "human=true", "branch=" + name)
        expected = outcome(ref, git, cmd, i >= len(ADD))
        actual = outcome(w, shim, cmd, i >= len(ADD))
        for field, got, want in zip(
            ("failure", "index", "files", "tree"), actual, expected
        ):
            assert got == want, (i, cmd, field, version, got, want)
