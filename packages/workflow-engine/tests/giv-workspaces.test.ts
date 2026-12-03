import { randomUUID } from 'node:crypto';
import { existsSync } from 'node:fs';
import { access, mkdtemp, mkdir, readFile, readdir, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, describe, expect, it } from 'vitest';
import { WorkflowKernel } from '../src/engine/kernel';
import { workspaceCommand } from '../src/engine/workspace-process';
import { WorkflowWorkspaces, type WorkspacePlaces } from '../src/engine/workspaces';
import type { WorkspaceBinding, WorkspaceChange, WorkspaceLanding } from '../src/engine/workspace-types';

const closes: Array<() => Promise<unknown>> = [];
afterEach(async () => { for (const close of closes.splice(0).reverse()) await close(); });
const signal = () => new AbortController().signal;
const run = (command: string, argv: string[], cwd = tmpdir(), env = process.env) =>
  workspaceCommand(command, argv, cwd, signal(), 60_000, env).catch(() => ({ code: -1, stdout: '', stderr: '' }));
async function git(cwd: string, ...argv: string[]) {
  const result = await workspaceCommand('git', argv, cwd, signal());
  if (result.code) throw new Error(result.stderr || result.stdout);
  return result.stdout.trim();
}
const exists = (path: string) => access(path).then(() => true, () => false);
async function files(root: string, below = ''): Promise<string[]> {
  const found: string[] = [];
  for (const entry of await readdir(join(root, below), { withFileTypes: true }).catch(() => [])) {
    const path = join(below, entry.name);
    if (entry.isDirectory()) found.push(...await files(root, path)); else found.push(path);
  }
  return found;
}

const binary = process.env.WORKFLOW_GIV_COMMAND || fileURLToPath(new URL('../../../bin/giv', import.meta.url));
const mounts = process.platform === 'linux' && existsSync(binary) && existsSync('/dev/fuse')
  && (await run('fusermount3', ['--version'])).code === 0;

async function fixture(places: WorkspacePlaces = {}) {
  const dir = await mkdtemp(join(tmpdir(), 'workflow-giv-'));
  closes.push(() => rm(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 }));
  closes.push(async () => {
    await run('pkill', ['-9', '-f', `giv daemon .*${dir}/`]);
    const mounted = (await readFile('/proc/self/mountinfo', 'utf8')).split('\n').map(line => line.split(' ')[4] ?? '').filter(path => path.startsWith(dir + '/'));
    for (const path of mounted) await run('fusermount3', ['-u', '-z', path]);
  });
  const repo = join(dir, 'repo'); await mkdir(join(repo, 'src'), { recursive: true });
  await git(repo, 'init', '-b', 'main'); await git(repo, 'config', 'user.name', 'Source Author'); await git(repo, 'config', 'user.email', 'source@localhost');
  await writeFile(join(repo, 'shared.txt'), 'baseline\n'); await writeFile(join(repo, 'src/code.txt'), 'code\n'); await writeFile(join(repo, '.gitignore'), 'build/\n');
  await git(repo, 'add', '.'); await git(repo, 'commit', '-m', 'base');
  const base = await git(repo, 'rev-parse', 'HEAD');
  const root = { scopeId: 'scope', profile: 'test', agentKind: 'codex' as const, cwdRealpath: repo, policyFingerprint: 'full', catalogBinding: 'root', modelSettings: {} };
  const kernel = new WorkflowKernel(':memory:', { resolveRoot: async () => root, execute: async () => ({ status: 'completed' }), wakeMain: async () => {} });
  closes.push(() => kernel.close());
  await kernel.call({ kind: 'main', scopeId: 'scope', allowStart: true }, 'run_script', { operationId: 'start', goal: 'test', plan: 'test giv workspaces', script: 'return null;' });
  const state = kernel.state('scope')!;
  const open = () => { const manager = new WorkflowWorkspaces(join(dir, 'workspaces.sqlite'), join(dir, 'worktrees'), undefined, {}, places); closes.push(() => manager.close()); return manager; };
  const manager = open();
  const ctx = { state, signal: signal() };
  const op = <T>(kind: string, key: string, args: object = {}) => manager.perform(ctx, { kind, key, ...args }) as Promise<T>;
  const member = async (name: string) => {
    const ws = await op<WorkspaceBinding>('create', name, { isolation: 'giv' });
    const token = manager.begin(ws, name);
    const workerEnv = { ...process.env, ...(manager.workerEnv(ws) ?? {}) };
    const shimGit = async (...argv: string[]) => {
      const res = await workspaceCommand('git', argv, ws.path, signal(), 60_000, workerEnv);
      if (res.code) throw new Error(res.stderr || res.stdout);
      return res.stdout.trim();
    };
    const givCommit = async (message: string) => {
      const res = await workspaceCommand(binary, ['commit', '-m', message], ws.path, signal(), 60_000, workerEnv);
      if (res.code) throw new Error(res.stderr || res.stdout);
      return JSON.parse(res.stdout) as { change_id: string; commit_oid: string; tree_oid: string };
    };
    return {
      ws,
      workerEnv,
      shimGit,
      land: () => manager.land(ctx, { workspace: ws.id, taskId: name }),
      idle: () => manager.end(ws, token),
      own: async () => (await files(join(dir, 'worktrees', state.workflowId, `${ws.path.split('/').at(-2)}.state`, 'ws', ws.id, 'upper'))).sort(),
      commit: async (file: string, content: string) => {
        await writeFile(join(ws.path, file), content);
        const committed = await givCommit(file);
        return committed.commit_oid;
      },
    };
  };
  const configure = () => op<WorkspaceLanding>('landing', 'landing-' + randomUUID(), { checks: [{ argv: [process.execPath, '-e', 'process.exit(0)'] }] });
  return { dir, repo, base, root, state, manager, open, ctx, op, member, configure };
}

describe.skipIf(!mounts)('giv workspaces', () => {
  it('serves zero-.git CitC-style workspaces with read-only git shim and isolated overlays', async () => {
    const h = await fixture();
    const a = await h.member('a'), b = await h.member('b');
    expect(a.ws).toMatchObject({ isolation: 'giv', baseCommit: h.base, status: 'ready' });
    expect(a.ws.path).toMatch(new RegExp(`/worktrees/${h.state.workflowId}/giv-[a-f0-9]{16}/${a.ws.id}$`));
    expect(b.ws.path.slice(0, b.ws.path.lastIndexOf('/'))).toBe(a.ws.path.slice(0, a.ws.path.lastIndexOf('/')));

    // Zero .git in workspace; hidden .giv-ws is readable on direct lookup and omitted from readdir.
    expect(await exists(join(a.ws.path, '.git'))).toBe(false);
    expect((await readdir(a.ws.path))).not.toContain('.giv-ws');
    expect(await exists(join(a.ws.path, '.giv-ws'))).toBe(true);

    // Lower tree reads cleanly with 0 files copied into upper.
    expect(await readFile(join(a.ws.path, 'src/code.txt'), 'utf8')).toBe('code\n');
    expect(await a.own()).toEqual([]);

    // Tier-2 read-only git shim works seamlessly via manager.workerEnv(ws).
    expect(await a.shimGit('rev-parse', 'HEAD')).toBe(h.base);
    expect(await a.shimGit('rev-parse', '--show-toplevel')).toBe(a.ws.path);
    expect(await a.shimGit('rev-parse', '--git-common-dir')).toBe(join(h.repo, '.git'));
    expect(await a.shimGit('status', '--porcelain')).toBe('');
    expect(await a.shimGit('count-objects', '-v')).toContain('count: 0');
    expect(await a.shimGit('grep', '-l', 'baseline')).toBe('shared.txt');

    // Mutating git commands exit with code 2.
    const blocked = await run('git', ['commit', '-m', 'nope'], a.ws.path, a.workerEnv);
    expect(blocked.code).toBe(2);

    // Edits and ignored build outputs stay isolated per workspace.
    await writeFile(join(a.ws.path, 'src/code.txt'), 'changed\n');
    await mkdir(join(a.ws.path, 'build'));
    await writeFile(join(a.ws.path, 'build/out.o'), 'obj\n');
    expect(await a.shimGit('status', '--porcelain')).toBe('M src/code.txt');
    expect(await a.own()).toEqual(['build/out.o', 'src/code.txt']);
    expect(await readFile(join(b.ws.path, 'src/code.txt'), 'utf8')).toBe('code\n');
    expect(await readFile(join(h.repo, 'src/code.txt'), 'utf8')).toBe('code\n');
  }, 60_000);

  it('lands commits via packfile export, runs zero-.git giv train, and preserves build outputs', async () => {
    const h = await fixture();
    const check = 'const fs=require("fs"),cp=require("child_process");if(fs.existsSync(".git"))process.exit(2);if(!fs.existsSync("src/code.txt"))process.exit(1);if(!cp.execFileSync("git",["rev-parse","HEAD"],{encoding:"utf8"}).trim())process.exit(3);fs.mkdirSync("build",{recursive:true});fs.writeFileSync("build/checked",process.cwd())';
    const landing = await h.op<WorkspaceLanding>('landing', 'landing', { checks: [{ argv: [process.execPath, '-e', check] }] });
    const a = await h.member('a'), b = await h.member('b');
    const mount = a.ws.path.slice(0, a.ws.path.lastIndexOf('/'));
    const train = join(mount, `train-${h.state.workflowId}`);

    const first = await a.commit('a.txt', 'a\n');
    expect(await a.land()).toMatchObject({ status: 'landed', commits: 1, headCommit: first });
    expect(await git(h.repo, 'rev-parse', landing.targetRef)).toBe(first);
    expect(await git(h.repo, 'log', '-1', '--format=%B', first)).toContain('Giv-Change-Id:');
    await git(h.repo, 'fsck', '--full', '--strict');

    // b started before a landed; its build output survives landing & workspace sync.
    await mkdir(join(b.ws.path, 'build'));
    await writeFile(join(b.ws.path, 'build/out.o'), 'object\n');
    const mine = await b.commit('src/code.txt', 'from b\n');
    const second = await b.land() as { status: string; headCommit: string };
    expect(second).toMatchObject({ status: 'landed', commits: 1 });
    expect(second.headCommit).not.toBe(mine);
    expect(await git(h.repo, 'rev-parse', `${second.headCommit}^`)).toBe(first);
    expect(await b.shimGit('rev-parse', 'HEAD')).toBe(first);
    expect(await b.shimGit('status', '--porcelain')).toBe('');
    expect(await readFile(join(b.ws.path, 'a.txt'), 'utf8')).toBe('a\n');
    expect(await readFile(join(b.ws.path, 'src/code.txt'), 'utf8')).toBe('code\n');
    expect(await b.own()).toEqual(['build/out.o']);

    // The train ran in a zero-.git giv workspace beside the members and kept its build output.
    expect(await exists(join(train, '.git'))).toBe(false);
    expect(await readFile(join(train, 'build/checked'), 'utf8')).toBe(train);
    expect((await git(h.repo, 'ls-tree', '-r', '--name-only', landing.targetRef)).split('\n').sort()).toEqual(['.gitignore', 'a.txt', 'shared.txt', 'src/code.txt']);

    // Cleanup removes workspaces, train, mount, state, repo, and stops givd cleanly.
    a.idle(); b.idle();
    for (const member of [a, b]) expect(await h.op('cleanup', 'clean-' + member.ws.id, { workspace: member.ws.id })).toMatchObject({ removed: true });
    expect((await readFile('/proc/self/mountinfo', 'utf8')).includes(mount)).toBe(false);
    for (const left of [mount, `${mount}.state`, `${mount}.giv`, `${mount}.json`]) expect(await exists(left)).toBe(false);
    expect((await run('pgrep', ['-f', `giv daemon .*${h.dir}/`])).stdout.trim()).toBe('');
  }, 60_000);

  it('freezes changes, detects conflicts, and positions workspaces cleanly', async () => {
    const h = await fixture();
    const landing = await h.configure();
    const a = await h.member('a'), b = await h.member('b');

    // Freeze works on a clean giv workspace and exports the change commit to the source repo.
    const aCommit = await a.commit('shared.txt', 'from a\n');
    a.idle();
    const frozen = await h.op<WorkspaceChange>('freeze', 'freeze-a', { workspace: a.ws.id });
    expect(frozen).toMatchObject({ workspaceId: a.ws.id, baseCommit: h.base, headCommit: aCommit, files: ['shared.txt'] });
    expect(await git(h.repo, 'rev-parse', `refs/bridge-workflow/${h.state.workflowId}/changes/${frozen.id}`)).toBe(aCommit);

    // Land a and verify conflict on b.
    const aTok = h.manager.begin(a.ws, 'a');
    expect(await h.manager.land(h.ctx, { workspace: a.ws.id, taskId: 'a' })).toMatchObject({ status: 'landed' });
    const bMine = await b.commit('shared.txt', 'from b\n');
    expect(await b.land()).toMatchObject({ status: 'conflict' });
    expect(await b.shimGit('rev-parse', 'HEAD')).toBe(bMine);
    expect(await readFile(join(b.ws.path, 'shared.txt'), 'utf8')).toBe('from b\n');

    // Position moves a clean workspace to the landing branch tip; leaves one with unsubmitted commits alone.
    expect(await h.manager.position(h.ctx, { workspace: b.ws.id, taskId: 'b' })).toMatchObject({ worktree: 'kept', headCommit: bMine });
    const c = await h.member('c');
    const tip = await git(h.repo, 'rev-parse', landing.targetRef);
    expect(await h.manager.position(h.ctx, { workspace: c.ws.id, taskId: 'c' })).toEqual({ worktree: 'tip', headCommit: tip });
    expect(await readFile(join(c.ws.path, 'shared.txt'), 'utf8')).toBe('from a\n');

    h.manager.end(a.ws, aTok); b.idle(); c.idle();
    for (const id of [a.ws.id, b.ws.id, c.ws.id]) expect(await h.op('cleanup', 'clean-' + id, { workspace: id })).toMatchObject({ removed: true });
  }, 60_000);

  it('recovers uncommitted edits after givd is killed with SIGKILL', async () => {
    const h = await fixture();
    const a = await h.member('a');
    await writeFile(join(a.ws.path, 'draft.txt'), 'survives kill -9\n');
    expect((await run('pkill', ['-9', '-f', `giv daemon .*${h.dir}/`])).code).toBe(0);
    await expect.poll(() => readFile(join(a.ws.path, 'draft.txt'), 'utf8').catch((error: NodeJS.ErrnoException) => error.code), { timeout: 10_000 }).toBe('ENOTCONN');
    const again = h.open();
    expect(await again.binding(h.root, h.state.workflowId, a.ws.id, signal())).toMatchObject({ id: a.ws.id, status: 'ready' });
    expect(await readFile(join(a.ws.path, 'draft.txt'), 'utf8')).toBe('survives kill -9\n');
    expect(await a.shimGit('status', '--porcelain')).toBe('?? draft.txt');
  }, 60_000);

  it('runs precheck with git shim, enforces protect rules, and honors custom stateRoot', async () => {
    let states = '';
    const h = await fixture({ wsfsStateRoot: () => states });
    states = join(h.dir, 'states');
    const seen = join(h.dir, 'precheck.log');
    await h.op<WorkspaceLanding>('landing', 'landing-' + randomUUID(), {
      checks: [{ argv: [process.execPath, '-e', 'process.exit(0)'] }],
      precheck: [{ argv: [process.execPath, '-e', `const fs=require('fs'),cp=require('child_process');const head=cp.execFileSync('git',['rev-parse','HEAD'],{encoding:'utf8'}).trim();fs.appendFileSync(${JSON.stringify(seen)},head+'\\n');if(fs.existsSync('bad.txt'))process.exit(3)`] }],
      protect: [{ paths: ['protected/**'] }],
    });
    const a = await h.member('a');
    const mount = a.ws.path.slice(0, a.ws.path.lastIndexOf('/'));
    const customState = join(states, h.state.workflowId, mount.slice(mount.lastIndexOf('/') + 1), 'state');
    await writeFile(join(a.ws.path, 'note.txt'), 'kept\n');
    expect(await readFile(join(customState, 'ws', a.ws.id, 'upper', 'note.txt'), 'utf8')).toBe('kept\n');
    expect(await exists(`${mount}.state`)).toBe(false);
    await rm(join(a.ws.path, 'note.txt'));

    // Protected path is rejected before precheck.
    await mkdir(join(a.ws.path, 'protected'), { recursive: true });
    await a.commit('protected/rule.txt', 'secret\n');
    expect(await a.land()).toMatchObject({ status: 'rejected', files: ['protected/rule.txt'] });

    // Precheck runs with Tier-2 git shim on PATH and rejects bad.txt.
    const b = await h.member('b');
    await b.commit('bad.txt', 'x\n');
    expect(await b.land()).toMatchObject({ status: 'check_failed' });
    expect((await readFile(seen, 'utf8')).trim().length).toBeGreaterThanOrEqual(40);

    a.idle(); b.idle();
    for (const member of [a, b]) expect(await h.op('cleanup', 'clean-' + member.ws.id, { workspace: member.ws.id })).toMatchObject({ removed: true });
  }, 60_000);

  it('refuses non-compliant repositories before recording and validates isolation names', async () => {
    const h = await fixture();
    await symlink('shared.txt', join(h.repo, 'link.txt'));
    await git(h.repo, 'add', 'link.txt');
    await git(h.repo, 'commit', '-m', 'add tracked symlink');
    await expect(h.op('create', 'a', { isolation: 'giv' })).rejects.toThrow('admission check failed');
    // Key remains free for another isolation or compliant base commit.
    expect(await h.op<WorkspaceBinding>('create', 'a', { isolation: 'giv', base: h.base })).toMatchObject({ status: 'ready', baseCommit: h.base });
    await expect(h.op('create', 'b', { isolation: 'overlay' })).rejects.toThrow('isolation is "worktree", "clone", "wsfs" or "giv"');
  }, 60_000);
});
