"""Git export publication contracts on disposable GIV mounts and Git repositories."""

import hashlib
from pathlib import Path
import tempfile

from transactions import GIT, GIV, Repo, mounted, run


def quoted_attributes(root):
    repo = Repo(root)
    seed = root / "seed"
    rules = br'''"data/a b.bin" filter=lfs
"data/q\"uote.bin" filter=lfs
"data/o\143tal.bin" filter=lfs
"data/*.dat" filter=lfs
"data/no way.dat" -filter
"data/off.dat" !filter
"data/yes.dat" -filter
"data/yes.dat" filter=lfs
'''
    (seed / ".gitattributes").write_bytes(rules + b'"data/skip ident this.bin" diff\n')
    names = ["a b.bin", 'q"uote.bin', "octal.bin", "new.dat", "no way.dat",
             "off.dat", "yes.dat", "sub/new.dat", "skip ident this.bin"]
    with mounted(root):
        ws = repo.create("w", "topic")
        (ws / ".gitattributes").write_bytes(rules)
        (ws / "data/sub").mkdir(parents=True)
        for name in names:
            (ws / "data" / name).write_bytes(name.encode())
        repo.git(ws, "add", "-A")
        repo.git(ws, "commit", "-m", "root attributes")
        for name in names:
            path = "data/" + name
            expected = run(seed, GIT, "check-attr", "-z", "filter", "--", path).stdout.split(b"\0")[2]
            blob = repo.git(ws, "show", "HEAD:" + path)
            payload = name.encode()
            if expected == b"lfs":
                assert hashlib.sha256(payload).hexdigest().encode() in blob, (name, blob)
            else:
                assert blob == payload, (name, blob)
    run(seed, GIT, "add", ".gitattributes")
    run(seed, GIT, "commit", "-qm", "attributes")
    run(root, GIV, "check-git", seed)


if __name__ == "__main__":
    for case in (quoted_attributes,):
        with tempfile.TemporaryDirectory() as directory:
            case(Path(directory))
