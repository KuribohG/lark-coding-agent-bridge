import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import { buildExecSandboxCommand } from '../../src/platform/exec-sandbox';
import { gitWritePaths, givWritePaths } from '../../src/workflows/bridge/runtime';

const launcher = fileURLToPath(new URL('../../bin/landlock-exec', import.meta.url));
const buildScript = fileURLToPath(new URL('../../native/build.mjs', import.meta.url));
const givBin = process.env.WORKFLOW_GIV_COMMAND || fileURLToPath(new URL('../../bin/giv', import.meta.url));
const givAvailable = process.platform === 'linux' && existsSync(givBin) && existsSync('/dev/fuse')
  && spawnSync('fusermount3', ['--version'], { stdio: 'ignore' }).status === 0;

/** Build on demand so `pnpm test` works on a fresh clone. */
function landlockAbi(): number {
  if (process.platform !== 'linux') return -1;
  if (!existsSync(launcher)) {
    try {
      execFileSync(process.execPath, [buildScript], { stdio: 'ignore' });
    } catch {
      return -1;
    }
  }
  if (!existsSync(launcher)) return -1;
  const result = spawnSync(launcher, ['--print-abi'], { encoding: 'utf8' });
  return result.status === 0 ? Number.parseInt(result.stdout.trim(), 10) : -1;
}

const abi = landlockAbi();

function run(rules: string[], command: string[]): ReturnType<typeof spawnSync> {
  return spawnSync(launcher, [...rules, '--', ...command], { encoding: 'utf8' });
}

describe.skipIf(process.platform !== 'linux')('landlock-exec', () => {
  it('reports the kernel Landlock ABI', () => {
    expect(abi).toBeGreaterThanOrEqual(0);
  });

  it.skipIf(abi < 1)('allows writes under --rw and denies them elsewhere', () => {
    const writable = mkdtempSync(join(tmpdir(), 'll-rw-'));
    const denied = mkdtempSync(join(tmpdir(), 'll-deny-'));
    try {
      const allowed = run(['--ro', '/', '--rw', writable, '--rw', '/dev'],
        ['/bin/sh', '-c', `printf ok > ${writable}/file && cat ${writable}/file`]);
      expect(allowed.status).toBe(0);
      expect(readFileSync(join(writable, 'file'), 'utf8')).toBe('ok');

      const blocked = run(['--ro', '/', '--rw', writable, '--rw', '/dev'],
        ['/bin/sh', '-c', `printf no > ${denied}/file`]);
      expect(blocked.status).not.toBe(0);
      expect(existsSync(join(denied, 'file'))).toBe(false);
    } finally {
      rmSync(writable, { recursive: true, force: true });
      rmSync(denied, { recursive: true, force: true });
    }
  });

  it.skipIf(abi < 1)('denies TCP only when --no-tcp is set', () => {
    const script = [
      'import socket',
      's = socket.socket(); s.settimeout(1)',
      'try:',
      '    s.connect(("127.0.0.1", 1))',
      '    print("connected")',
      'except OSError as error:',
      '    print(type(error).__name__)',
    ].join('\n');
    const python = ['/usr/bin/env', 'python3', '-I', '-c', script];
    expect(run(['--ro', '/', '--rw', '/dev', '--no-tcp'], python).stdout).toContain('PermissionError');
    expect(run(['--ro', '/', '--rw', '/dev'], python).stdout).toContain('ConnectionRefusedError');
  });

  it.skipIf(abi < 1)('passes argv, env and the exit status through', () => {
    const result = spawnSync(launcher, ['--ro', '/', '--rw', '/dev', '--', '/bin/sh', '-c', 'exit 7'], {
      encoding: 'utf8',
      env: { ...process.env, LL_PASSTHROUGH: 'yes' },
    });
    expect(result.status).toBe(7);

    expect(run(['--ro', '/', '--rw', '/dev'], ['/bin/echo', 'a', 'b']).stdout).toBe('a b\n');
    const envRun = spawnSync(launcher, ['--ro', '/', '--rw', '/dev', '--', '/bin/sh', '-c', 'printf "%s" "$LL_PASSTHROUGH"'], {
      encoding: 'utf8',
      env: { ...process.env, LL_PASSTHROUGH: 'yes' },
    });
    expect(envRun.stdout).toBe('yes');
  });

  it.skipIf(abi < 1)('skips rules for paths that do not exist', () => {
    const result = run(['--ro', '/', '--ro', '/nonexistent-rule', '--rw', '/dev'], ['/bin/true']);
    expect(result.status).toBe(0);
  });

  it.skipIf(abi < 1)('lets a confined workflow worker commit in its linked worktree, and write nowhere else of the repository', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'll-git-'));
    try {
      const repo = join(dir, 'repo'), tree = join(dir, 'tree'), other = join(dir, 'other'), scratch = join(dir, 'scratch');
      const identity = { GIT_AUTHOR_NAME: 't', GIT_AUTHOR_EMAIL: 't@localhost', GIT_COMMITTER_NAME: 't', GIT_COMMITTER_EMAIL: 't@localhost' };
      const git = (cwd: string, ...argv: string[]) => execFileSync('git', argv, { cwd, encoding: 'utf8', env: { ...process.env, ...identity } }).trim();
      mkdirSync(repo); mkdirSync(scratch);
      git(repo, 'init', '-b', 'main'); writeFileSync(join(repo, 'file'), 'base\n'); git(repo, 'add', '.'); git(repo, 'commit', '-m', 'base');
      git(repo, 'worktree', 'add', '--detach', tree); git(repo, 'worktree', 'add', '--detach', other);
      // What the bridge gives a worker that is not a lead: its worktree, its scratch directory, and what a commit writes.
      const settings = { enabled: true, requireLandlock: true, allowTcp: true, readWrite: await gitWritePaths(tree), readOnly: [] };
      const env = { ...process.env, ...identity, TMPDIR: scratch };
      const inside = (script: string) => {
        const wrapped = buildExecSandboxCommand('/bin/sh', ['-c', script], { settings, cwd: tree, env, home: join(dir, 'home'), launcher });
        expect(wrapped.sandboxed).toBe(true);
        return spawnSync(wrapped.command, wrapped.args, { cwd: tree, env, encoding: 'utf8' });
      };
      expect(inside('echo changed > file && git commit -q -am change && mkdir build && echo o > "$TMPDIR/note"').status).toBe(0);
      expect(git(tree, 'log', '--format=%s', '-1')).toBe('change');
      // The shared config, the refs, the main checkout and another member's worktree stay as they are.
      for (const script of ['git config core.bare true', 'git switch -q -c topic', `echo x > ${repo}/file`, `echo x > ${other}/file`,
        `git -C ${other} commit -q --allow-empty -m theirs`, `echo x > ${dir}/elsewhere`]) {
        expect(inside(script).status, script).not.toBe(0);
      }
      expect(git(repo, 'config', '--get', 'core.bare')).toBe('false');
      expect(readFileSync(join(other, 'file'), 'utf8')).toBe('base\n');
      expect(git(other, 'log', '--format=%s', '-1')).toBe('base');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('discovers only the scoped worker socket from .giv-ws for giv workspaces', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'll-giv-'));
    try {
      expect(await givWritePaths(dir)).toEqual([]);
      writeFileSync(join(dir, '.giv-ws'), JSON.stringify({
        socket: '/tmp/bridge-giv-1000/abc.worker.sock',
        workspace: 'w1',
        repo: '/hf3fs/repo.giv',
        token: 'ws_deadbeef',
      }));
      expect(await givWritePaths(dir)).toEqual(['/tmp/bridge-giv-1000/abc.worker.sock']);
      // Dedicated per-mount w-<hex> worker socket directory is opened as a directory so workers survive givd restarts.
      writeFileSync(join(dir, '.giv-ws'), JSON.stringify({
        socket: '/tmp/bridge-giv-1000/w-0123456789abcdef/0123456789abcdef.worker.sock',
        workspace: 'w1',
        repo: '/hf3fs/repo.giv',
        token: 'ws_deadbeef',
      }));
      expect(await givWritePaths(dir)).toEqual(['/tmp/bridge-giv-1000/w-0123456789abcdef']);
      // Relative socket paths are rejected.
      writeFileSync(join(dir, '.giv-ws'), JSON.stringify({ socket: '../escape.sock' }));
      expect(await givWritePaths(dir)).toEqual([]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it.skipIf(abi < 1 || !givAvailable)('confines a live giv workspace worker under Landlock with only worker.sock open', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'll-giv-live-'));
    const adminSock = join(dir, 'admin.sock');
    const workerSock = join(dir, 'worker.sock');
    const mnt = join(dir, 'mnt');
    let daemon: ReturnType<typeof spawn> | undefined;
    try {
      const repo = join(dir, 'repo'), givRepo = join(dir, 'repo.giv'), state = join(dir, 'state'), scratch = join(dir, 'scratch');
      const identity = { GIT_AUTHOR_NAME: 't', GIT_AUTHOR_EMAIL: 't@localhost', GIT_COMMITTER_NAME: 't', GIT_COMMITTER_EMAIL: 't@localhost' };
      mkdirSync(repo); mkdirSync(state); mkdirSync(mnt); mkdirSync(scratch);
      const git = (...argv: string[]) => execFileSync('git', argv, { cwd: repo, encoding: 'utf8', env: { ...process.env, ...identity } }).trim();
      git('init', '-b', 'main'); writeFileSync(join(repo, 'file.txt'), 'base\n'); git('add', '.'); git('commit', '-m', 'base');
      execFileSync(givBin, ['init', '--from-git', repo, '--ref', 'HEAD', '--skip-admission', givRepo], { stdio: 'ignore' });
      daemon = spawn(givBin, ['daemon', '--repo', givRepo, '--state', state, '--control', adminSock, '--worker-control', workerSock, '--threads', '4', mnt], { stdio: 'ignore' });
      for (let i = 0; i < 100; i++) {
        if (existsSync(adminSock) && spawnSync(givBin, ['ctl', '--control', adminSock, 'stat'], { stdio: 'ignore' }).status === 0) break;
        await new Promise(r => setTimeout(r, 50));
      }
      execFileSync(givBin, ['ctl', '--control', adminSock, 'ws_create', 'name=w1', 'base=main'], { stdio: 'ignore' });
      execFileSync(givBin, ['ctl', '--control', adminSock, 'ws_create', 'name=w2', 'base=main'], { stdio: 'ignore' });
      const ws1 = join(mnt, 'w1'), ws2 = join(mnt, 'w2');
      const writePaths = await givWritePaths(ws1);
      expect(writePaths).toEqual([workerSock]);
      const marker = JSON.parse(readFileSync(join(ws1, '.giv-ws'), 'utf8')) as { token: string };
      const settings = { enabled: true, requireLandlock: true, allowTcp: true, readWrite: writePaths, readOnly: [] };
      const shimDir = join(dirname(givBin), 'giv-shim');
      const env = { ...process.env, TMPDIR: scratch, PATH: `${shimDir}${delimiter}${dirname(givBin)}${delimiter}${process.env.PATH ?? ''}` };
      const inside = (script: string) => {
        const wrapped = buildExecSandboxCommand('/bin/sh', ['-c', script], { settings, cwd: ws1, env, home: join(dir, 'home'), launcher });
        expect(wrapped.sandboxed).toBe(true);
        return spawnSync(wrapped.command, wrapped.args, { cwd: ws1, env, encoding: 'utf8' });
      };
      // Worker can edit, run giv status/commit, and run read-only git shim inside Landlock!
      expect(inside('echo hi > file.txt && giv status && giv commit -m "sandbox commit" && git status --porcelain').status).toBe(0);
      // Worker CANNOT write outside ws1 (source repo, repo.giv, other workspace, parent dir) OR run admin/cross-ws ops on worker.sock!
      for (const script of [
        `echo x > ${repo}/file.txt`,
        `echo x > ${givRepo}/hack`,
        `echo x > ${ws2}/file.txt`,
        `echo x > ${dir}/outside`,
        `giv ctl --control ${workerSock} shutdown token=${marker.token}`,
        `giv ctl --control ${workerSock} ws_status name=w2 token=${marker.token}`,
      ]) {
        expect(inside(script).status, script).not.toBe(0);
      }
      expect(readFileSync(join(ws2, 'file.txt'), 'utf8')).toBe('base\n');
    } finally {
      if (existsSync(adminSock)) spawnSync(givBin, ['ctl', '--control', adminSock, 'shutdown'], { stdio: 'ignore' });
      daemon?.kill('SIGTERM');
      spawnSync('fusermount3', ['-u', '-z', mnt], { stdio: 'ignore' });
      rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);

  it('fails with 125 when --require is set and the kernel has no Landlock', () => {
    if (abi !== 0) return; // Only meaningful on kernels without Landlock.
    const result = run(['--ro', '/', '--require'], ['/bin/true']);
    expect(result.status).toBe(125);
  });
});
