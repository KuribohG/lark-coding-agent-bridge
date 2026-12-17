"""Compare index object specifications with Git, including all conflict stages."""
import argparse
import hashlib
import json
from pathlib import Path
import tarfile
import tempfile

from durability import mounted
from reliability import GIT, GIV, run


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--artifact-dir', type=Path)
    args = parser.parse_args()
    if args.artifact_dir:
        args.artifact_dir.mkdir(parents=True, exist_ok=True)
    records = []
    differences = []
    restarts = 0
    with tempfile.TemporaryDirectory(prefix='io-') as td:
        root = Path(td)
        seed = root / 'seed'
        run(root, GIT, 'init', '-q', '-b', 'main', seed)
        (seed / 'f').write_text('base\n')
        (seed / 'gone').write_text('deleted\n')
        (seed / 'dir').mkdir()
        (seed / 'dir/q').write_text('original q\n')
        run(seed, GIT, 'add', '-A')
        run(seed, GIT, 'commit', '-qm', 'base')
        run(root, GIV, 'init', '--from-git', seed, '--ref', 'main', '--copy', root / 'repo')
        ref = root / 'reference'
        run(root, GIT, 'clone', '-q', seed, ref)
        (root / 'mount').mkdir()
        shim = root / 'git'
        shim.symlink_to(GIV)
        pair = [(ref, GIT), (root / 'mount/case', shim)]

        def compare(label, specs, subdir=''):
            for spec in specs:
                for cmd in [('show', spec), ('cat-file', '-p', spec),
                            ('cat-file', '-t', spec), ('cat-file', '-s', spec),
                            ('rev-parse', '--verify', spec)]:
                    results = [run(p / subdir, e, *cmd, check=False) for p, e in pair]
                    observed = [{'exit': r.returncode, 'stdout': r.stdout.hex(),
                                 'stderr': r.stderr.decode(errors='backslashreplace')} for r in results]
                    record = {'phase': label, 'cwd': subdir, 'command': cmd, 'results': observed}
                    records.append(record)
                    # Error wording is not a contract; status and successful bytes are.
                    if results[0].returncode != results[1].returncode or (
                        not results[0].returncode and results[0].stdout != results[1].stdout
                    ):
                        differences.append(record)

        try:
            with mounted(root):
                run(root, GIV, 'ctl', '--control', root / 'ctl', 'ws_create',
                    'name=case', 'branch=case', 'human=true')
                for p, e in pair:
                    (p / 'f').write_text('indexed\n')
                    (p / 'dir/q').write_text('indexed q\n')
                    (p / 'link').symlink_to('f')
                    (p / 'colon:name').write_text('colon\n')
                    run(p, e, 'add', '-A')
                    (p / 'f').write_text('later\n')
                    run(p, e, 'rm', 'gone')
                    (p / 'intent').write_text('intent local\n')
                    run(p, e, 'add', '-N', 'intent')
                specs = [':f', ':0:f', ':dir/q', ':link', ':colon:name', ':intent',
                         ':gone', ':missing', ':dir', ':1:f', 'HEAD:f']
                compare('staged', specs)
                compare('relative', [':./q', ':0:./q', ':../f', ':0:../f'], 'dir')
                for p, e in pair:
                    run(p, e, 'reset', '--hard')
                    (p / 'f').write_text('staged\n')
                    run(p, e, 'add', 'f')
                    (p / 'f').write_text('later\n')
                    run(p, e, 'stash', 'push', '--keep-index')
                    assert run(p, e, 'stash', 'pop', '--index', check=False).returncode == 1
                compare('conflict', [':f', ':0:f', ':1:f', ':2:f', ':3:f'])
            with mounted(root):
                restarts += 1
                compare('conflict-restart', [':f', ':0:f', ':1:f', ':2:f', ':3:f'])
        finally:
            if args.artifact_dir:
                (args.artifact_dir / 'queries.json').write_text(json.dumps(records, indent=2))
                (args.artifact_dir / 'differences.json').write_text(json.dumps(differences, indent=2))
                with tarfile.open(args.artifact_dir / 'raw.tar.gz', 'w:gz') as tf:
                    for part in ['seed', 'reference', 'repo', 'state']:
                        tf.add(root / part, arcname=part)
    summary = {'queries': len(records), 'differences': len(differences), 'restarts': restarts,
               'binary_sha256': hashlib.sha256(GIV.read_bytes()).hexdigest()}
    if args.artifact_dir:
        (args.artifact_dir / 'summary.json').write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary), flush=True)
    assert not differences, differences


if __name__ == '__main__':
    main()
