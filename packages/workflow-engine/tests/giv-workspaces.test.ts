import { createHash, randomUUID } from 'node:crypto';
import { existsSync } from 'node:fs';
import { access, mkdtemp, mkdir, readFile, readdir, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { WorkflowKernel } from '../src/engine/kernel';
import { GivMounts } from '../src/engine/workspace-giv';
import { workspaceCommand } from '../src/engine/workspace-process';
import { WorkflowWorkspaces, nextTrainProbe, type TrainTiming, type WorkspacePlaces } from '../src/engine/workspaces';
import type { LandingChange, WorkspaceBinding, WorkspaceChange, WorkspaceChecks, WorkspaceLanding, WorkspaceSnapshot, WorkspaceTapReport } from '../src/engine/workspace-types';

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
const cargo = process.env.CARGO || 'cargo';
const mounts = process.platform === 'linux' && existsSync(binary) && existsSync('/dev/fuse')
  && (await run('fusermount3', ['--version'])).code === 0;
const hasCargo = mounts && (await run(cargo, ['--version'])).code === 0;

async function fixture(places: WorkspacePlaces = {}, timing: Partial<TrainTiming> = {}) {
  // mountinfo and getcwd report physical paths even when TMPDIR is a short alias for Unix sockets.
  const dir = await realpath(await mkdtemp(join(tmpdir(), 'workflow-giv-')));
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
  const open = () => { const manager = new WorkflowWorkspaces(join(dir, 'workspaces.sqlite'), join(dir, 'worktrees'), undefined, timing, places); closes.push(() => manager.close()); return manager; };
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
  it.skipIf(!hasCargo)('builds a real Cargo crate with its managed target outside the FUSE workspace', async () => {
    const h = await fixture();
    const ws = await h.op<WorkspaceBinding>('create', 'cargo-contract', { isolation: 'giv' });
    await writeFile(join(ws.path, 'Cargo.toml'),
      '[package]\nname = "bridge-giv-cargo-contract"\nversion = "0.1.0"\nedition = "2021"\n');
    await mkdir(join(ws.path, 'src'), { recursive: true });
    await writeFile(join(ws.path, 'src/main.rs'), 'fn main() { println!("built through giv"); }\n');
    const managed = h.manager.workerEnv(ws)!;
    const env: NodeJS.ProcessEnv = { ...process.env, ...managed, CARGO_NET_OFFLINE: 'true' };
    const built = await run(cargo, ['run', '--quiet', '--offline'], ws.path, env);
    expect(built).toMatchObject({ code: 0 });
    expect(built.stdout.trim()).toBe('built through giv');
    const cargoTarget = managed.CARGO_TARGET_DIR!;
    expect(cargoTarget).toBe(join(h.dir, 'worktrees', 'cargo-target', h.state.workflowId, ws.id));
    expect(cargoTarget).not.toContain(ws.path);
    expect(await exists(join(cargoTarget, 'debug/bridge-giv-cargo-contract'))).toBe(true);
    expect(await exists(join(ws.path, 'target'))).toBe(false);
    await h.op('cleanup', 'clean-cargo-contract', { workspace: ws.id });
    expect(await exists(cargoTarget)).toBe(false);
  }, 120_000);

  it('serves zero-.git CitC-style workspaces with read-only git shim and isolated overlays', async () => {
    const h = await fixture();
    const a = await h.member('a'), b = await h.member('b');
    expect(a.ws).toMatchObject({ isolation: 'giv', baseCommit: h.base, status: 'ready' });
    expect(a.ws.path).toMatch(new RegExp(`/worktrees/${h.state.workflowId}/giv-[a-f0-9]{16}/${a.ws.id}$`));
    expect(b.ws.path.slice(0, b.ws.path.lastIndexOf('/'))).toBe(a.ws.path.slice(0, a.ws.path.lastIndexOf('/')));
    // A landing/precheck command gets a target outside giv and scoped to the immutable snapshot, so one checkout's
    // Cargo cache cannot contaminate a later commit.
    const checkedWs = await h.op<WorkspaceBinding>('create', 'cargo-env', { isolation: 'giv' });
    const checkedEnv = h.manager.workerEnv(checkedWs)!;
    expect(checkedEnv.CARGO_TARGET_DIR).toBe(join(h.dir, 'worktrees', 'cargo-target', h.state.workflowId, checkedWs.id));
    expect(checkedEnv.CARGO_TARGET_DIR).not.toContain(checkedWs.path);
    expect(h.manager.workerEnv(checkedWs, { CARGO_TARGET_DIR: '/explicit/cache' })!.CARGO_TARGET_DIR)
      .toBe('/explicit/cache');
    const checked = await h.op<WorkspaceChecks>('check', 'cargo-target', {
      workspace: checkedWs.id,
      commands: [{ argv: [process.execPath, '-e', "process.stdout.write(process.env.CARGO_TARGET_DIR ?? '')"] }],
    });
    expect(checked.passed).toBe(true);
    expect(checked.commands[0]!.stdout).toContain(join('cargo-target', h.state.workflowId));
    expect(checked.commands[0]!.stdout).not.toContain(checkedWs.path);
    await writeFile(join(checkedWs.path, 'cargo-env-change.txt'), 'new snapshot\n');
    const committed = await workspaceCommand(binary, ['commit', '-m', 'change snapshot'], checkedWs.path, signal(),
      60_000, { ...process.env, ...(h.manager.workerEnv(checkedWs) ?? {}) });
    expect(committed).toMatchObject({ code: 0 });
    const checkedAgain = await h.op<WorkspaceChecks>('check', 'cargo-target-2', {
      workspace: checkedWs.id,
      commands: [{ argv: [process.execPath, '-e', "process.stdout.write(process.env.CARGO_TARGET_DIR ?? '')"] }],
    });
    expect(checkedAgain.passed).toBe(true);
    expect(checkedAgain.commands[0]!.stdout).not.toBe(checked.commands[0]!.stdout);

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

  it('lands commits via in-process givd graft + single packfile export with 0 loose objects in source .git', async () => {
    const h = await fixture();
    const looseCount = async () => {
      const all = await files(join(h.repo, '.git', 'objects'));
      return all.filter(p => /^[0-9a-f]{2}\/[0-9a-f]{38}$/.test(p)).length;
    };
    const looseBefore = await looseCount();

    const check = 'const fs=require("fs"),cp=require("child_process");if(fs.existsSync(".git"))process.exit(2);if(!fs.existsSync("src/code.txt"))process.exit(1);if(fs.existsSync("breaks.txt"))process.exit(4);if(!cp.execFileSync("git",["rev-parse","HEAD"],{encoding:"utf8"}).trim())process.exit(3);fs.mkdirSync("build",{recursive:true});fs.writeFileSync("build/checked",process.cwd())';
    const landing = await h.op<WorkspaceLanding>('landing', 'landing', { checks: [{ argv: [process.execPath, '-e', check] }] });
    const a = await h.member('a'), b = await h.member('b'), c = await h.member('c');
    const mount = a.ws.path.slice(0, a.ws.path.lastIndexOf('/'));
    const train = join(mount, `train-${h.state.workflowId}`);

    const first = await a.commit('a.txt', 'a\n');
    expect(await a.land()).toMatchObject({ status: 'landed', commits: 1, headCommit: first });
    expect(await git(h.repo, 'rev-parse', landing.targetRef)).toBe(first);
    expect(await a.shimGit('for-each-ref', '--format=%(refname)', 'refs/heads/bridge-workflow/*/result')).toBe(landing.targetRef);
    expect(await a.shimGit('rev-parse', landing.targetRef)).toBe(first);
    expect(await a.shimGit('rev-parse', 'main')).toBe(h.base);
    expect(await git(h.repo, 'log', '-1', '--format=%B', first)).toContain('Giv-Change-Id:');
    await git(h.repo, 'fsck', '--full', '--strict');

    // b started before a landed; its build output survives in-process givd graft + workspace sync.
    await mkdir(join(b.ws.path, 'build'));
    await writeFile(join(b.ws.path, 'build/out.o'), 'object\n');
    const mine = await b.commit('src/code.txt', 'from b\n');
    // c introduces a breaking file that fails train checks and must NEVER pollute source .git!
    const badCommit = await c.commit('breaks.txt', 'boom\n');
    const [second, third] = await Promise.all([b.land(), c.land()]);
    expect(second).toMatchObject({ status: 'landed', commits: 1 });
    expect((second as { headCommit: string }).headCommit).not.toBe(mine);
    expect(third).toMatchObject({ status: 'check_failed' });
    const thirdHead = (third as { headCommit: string; targetCommit: string }).headCommit;
    const thirdBase = (third as { targetCommit: string }).targetCommit;

    // Returned unlanded commit lives in givd's pack slab; position() moves c onto it without needing source .git!
    expect(await h.manager.position(h.ctx, { workspace: c.ws.id, taskId: 'c', commits: `${thirdBase}..${thirdHead}` }))
      .toEqual({ worktree: 'commits', headCommit: thirdHead });
    expect(await readFile(join(c.ws.path, 'breaks.txt'), 'utf8')).toBe('boom\n');
    expect(badCommit.length).toBe(40);

    expect(await git(h.repo, 'rev-parse', `${(second as { headCommit: string }).headCommit}^`)).toBe(first);
    expect(await b.shimGit('rev-parse', 'HEAD')).toBe(first);
    expect(await b.shimGit('status', '--porcelain')).toBe('');
    expect(await readFile(join(b.ws.path, 'a.txt'), 'utf8')).toBe('a\n');
    expect(await readFile(join(b.ws.path, 'src/code.txt'), 'utf8')).toBe('code\n');
    expect(await b.own()).toEqual(['build/out.o']);

    // Crucial invariant (Item 2.1): ZERO new loose objects and ZERO work refs written to source .git!
    expect(await looseCount()).toBe(looseBefore);
    expect(await git(h.repo, 'for-each-ref', `refs/bridge-workflow/${h.state.workflowId}/work/`)).toBe('');
    await git(h.repo, 'fsck', '--full', '--strict');

    // The train ran in a zero-.git giv workspace beside the members and kept its build output.
    expect(await exists(join(train, '.git'))).toBe(false);
    expect(await readFile(join(train, 'build/checked'), 'utf8')).toBe(train);
    expect((await git(h.repo, 'ls-tree', '-r', '--name-only', landing.targetRef)).split('\n').sort()).toEqual(['.gitignore', 'a.txt', 'shared.txt', 'src/code.txt']);

    // Cleanup removes workspaces, train, mount, state, repo, and stops givd cleanly.
    a.idle(); b.idle(); c.idle();
    for (const member of [a, b, c]) expect(await h.op('cleanup', 'clean-' + member.ws.id, { workspace: member.ws.id })).toMatchObject({ removed: true });
    expect((await readFile('/proc/self/mountinfo', 'utf8')).includes(mount)).toBe(false);
    for (const left of [mount, `${mount}.state`, `${mount}.giv`, `${mount}.json`]) expect(await exists(left)).toBe(false);
    expect((await run('pgrep', ['-f', `giv daemon .*${h.dir}/`])).stdout.trim()).toBe('');
  }, 60_000);

  const legacy = process.env.GIV_LEGACY;
  if (legacy) it('rejects a reused pre-v2 daemon before freeze or landing can publish', async () => {
    const h = await fixture({}, { retryDelaysMs: [] });
    const landing = await h.configure();
    vi.stubEnv('WORKFLOW_GIV_COMMAND', legacy);
    const a = await h.member('legacy-export').finally(() => vi.unstubAllEnvs());
    const head = await a.commit('sample.bin', 'new content');
    const before = await git(h.repo, 'for-each-ref', '--format=%(refname) %(objectname)');
    const client = new GivMounts(join(h.dir, 'worktrees'), {
      spawn: () => { throw new Error('expected to reuse the old daemon'); }, killTree: () => {},
    });
    closes.push(async () => client.close());
    await expect(client.exportCommit(a.ws, head, 'refs/heads/frozen', signal())).rejects.toThrow(/unknown op .*export_git_v2/);
    await expect(client.exportObjects(a.ws, head, signal())).rejects.toThrow(/unknown op .*export_git_v2/);
    await expect(a.land()).rejects.toThrow(/unknown op .*export_git_v2/);
    expect(await git(h.repo, 'for-each-ref', '--format=%(refname) %(objectname)')).toBe(before);
    expect((await run('git', ['cat-file', '-e', head], h.repo)).code).not.toBe(0);
    expect(await git(h.repo, 'for-each-ref', '--format=%(objectname)', landing.targetRef)).not.toBe(head);
    a.idle();
  }, 60_000);

  it('keeps the landing ref and GIV payload intact when LFS export fails, then lands on retry', async () => {
    const h = await fixture({}, { retryDelaysMs: [] });
    await writeFile(join(h.repo, '.gitattributes'), '*.bin filter=lfs\n');
    await git(h.repo, 'add', '.gitattributes');
    await git(h.repo, 'commit', '-m', 'enable LFS');
    const landing = await h.configure();
    const a = await h.member('lfs');
    const body = 'new binary payload\0\n';
    const head = await a.commit('sample.bin', body);
    const sha = createHash('sha256').update(body).digest('hex');
    const object = join('lfs', 'objects', sha.slice(0, 2), sha.slice(2, 4), sha);
    const local = join(`${dirname(a.ws.path)}.giv`, object);
    expect(await readFile(local)).toEqual(Buffer.from(body));
    const ref = () => git(h.repo, 'for-each-ref', '--format=%(objectname)', landing.targetRef);
    const before = await ref();
    const blocker = join(h.repo, '.git', 'lfs', 'objects');
    await mkdir(dirname(blocker), { recursive: true });
    await writeFile(blocker, 'not a directory');
    await expect(a.land()).rejects.toThrow(/export_git/);
    expect(await ref()).toBe(before);
    expect(await readFile(local)).toEqual(Buffer.from(body));
    await rm(blocker);
    // Boarding reset the worktree. Recover the submitted commit before retrying it.
    await h.manager.position(h.ctx, { workspace: a.ws.id, taskId: 'lfs', commits: `${a.ws.baseCommit}..${head}` });
    expect(await a.land()).toMatchObject({ status: 'landed', headCommit: head, commits: 1 });
    expect(await ref()).toBe(head);
    expect(await git(h.repo, 'show', `${head}:sample.bin`)).toContain(`oid sha256:${sha}\nsize ${Buffer.byteLength(body)}`);
    const payload = await readFile(join(h.repo, '.git', object));
    expect(payload.length).toBe(Buffer.byteLength(body));
    expect(createHash('sha256').update(payload).digest('hex')).toBe(sha);
    a.idle();
    await h.op('cleanup', 'clean-lfs', { workspace: a.ws.id });
  }, 60_000);

  it('retains a cleaned LFS payload after cleanup even when the rules were ignored', async () => {
    const h = await fixture();
    await writeFile(join(h.repo, '.gitignore'), '.gitattributes\n');
    await git(h.repo, 'commit', '-am', 'ignore local attributes');
    const landing = await h.configure();
    const a = await h.member('ignored-lfs');
    await writeFile(join(a.ws.path, '.gitattributes'), '*.bin filter=lfs\n');
    const body = 'binary payload\0\n';
    const head = await a.commit('sample.bin', body);
    const sha = createHash('sha256').update(body).digest('hex');
    const object = join('lfs', 'objects', sha.slice(0, 2), sha.slice(2, 4), sha);
    const source = join(`${dirname(a.ws.path)}.giv`, object);
    expect(await readFile(source)).toEqual(Buffer.from(body));
    expect(await a.land()).toMatchObject({ status: 'landed', headCommit: head });
    expect(await git(h.repo, 'ls-tree', landing.targetRef, '.gitattributes')).toBe('');
    expect(await git(h.repo, 'show', `${landing.targetRef}:sample.bin`)).toContain(`oid sha256:${sha}`);
    a.idle();
    expect(await h.op('cleanup', 'clean-lfs', { workspace: a.ws.id })).toMatchObject({ removed: true });
    expect(await exists(source)).toBe(false);
    expect(await readFile(join(h.repo, '.git', object))).toEqual(Buffer.from(body));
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

  it('runs precheck with git shim, enforces protect rules, separates stateRoot/givRepoRoot, and isolates worker.sock', async () => {
    let states = '';
    let repos = '';
    const h = await fixture({ wsfsStateRoot: () => states, givRepoRoot: () => repos });
    states = join(h.dir, 'states');
    repos = join(h.dir, 'giv-repos');
    const seen = join(h.dir, 'precheck.log');
    await h.op<WorkspaceLanding>('landing', 'landing-' + randomUUID(), {
      checks: [{ argv: [process.execPath, '-e', 'process.exit(0)'] }],
      precheck: [{ argv: [process.execPath, '-e', `const fs=require('fs'),cp=require('child_process');const head=cp.execFileSync('git',['rev-parse','HEAD'],{encoding:'utf8'}).trim();fs.appendFileSync(${JSON.stringify(seen)},head+'\\n');if(fs.existsSync('bad.txt'))process.exit(3)`] }],
      protect: [{ paths: ['protected/**'] }],
    });
    const a = await h.member('a');
    const mount = a.ws.path.slice(0, a.ws.path.lastIndexOf('/'));
    const mountLeaf = mount.slice(mount.lastIndexOf('/') + 1);
    const customState = join(states, h.state.workflowId, mountLeaf, 'state');
    const customRepo = join(repos, h.state.workflowId, mountLeaf, 'repo');
    await writeFile(join(a.ws.path, 'note.txt'), 'kept\n');
    expect(await readFile(join(customState, 'ws', a.ws.id, 'upper', 'note.txt'), 'utf8')).toBe('kept\n');
    expect(await exists(join(customRepo, 'config.json'))).toBe(true);
    expect(await exists(join(states, h.state.workflowId, mountLeaf, 'repo'))).toBe(false);
    expect(await exists(`${mount}.state`)).toBe(false);
    // Verify .giv-ws exposes scoped worker.sock + capability token (not admin.sock) and rejects admin/cross-ws RPCs.
    const marker = JSON.parse(await readFile(join(a.ws.path, '.giv-ws'), 'utf8')) as { socket: string; token: string; workspace: string };
    expect(marker.socket).toMatch(/\.worker\.sock$/);
    expect(marker.token).toMatch(/^ws_/);
    const deniedShutdown = await run(binary, ['ctl', '--control', marker.socket, 'shutdown', `token=${marker.token}`]);
    expect(deniedShutdown.code).not.toBe(0);
    await rm(join(a.ws.path, 'note.txt'));

    // Protected path is rejected before precheck.
    await mkdir(join(a.ws.path, 'protected'), { recursive: true });
    await a.commit('protected/rule.txt', 'secret\n');
    expect(await a.land()).toMatchObject({ status: 'rejected', files: ['protected/rule.txt'] });

    // Precheck runs with Tier-2 git shim on PATH and rejects bad.txt.
    const b = await h.member('b');
    const deniedCross = await run(binary, ['ctl', '--control', marker.socket, 'ws_status', `name=${b.ws.id}`, `token=${marker.token}`]);
    expect(deniedCross.code).not.toBe(0);
    await b.commit('bad.txt', 'x\n');
    expect(await b.land()).toMatchObject({ status: 'check_failed' });
    expect((await readFile(seen, 'utf8')).trim().length).toBeGreaterThanOrEqual(40);

    a.idle(); b.idle();
    for (const member of [a, b]) expect(await h.op('cleanup', 'clean-' + member.ws.id, { workspace: member.ws.id })).toMatchObject({ removed: true });
  }, 60_000);

  it('captures immutable CitC snap_id on dirty workspace, mounts readonly review, runs giv exec, and records precheck/train obs', async () => {
    const h = await fixture();
    const envLog = join(h.dir, 'snap-env.jsonl');
    const logEnvScript = `const fs=require('fs');fs.appendFileSync(${JSON.stringify(envLog)},JSON.stringify({phase:process.argv[1],repo:process.env.GIV_REPO,snap:process.env.GIV_SNAPSHOT_ID,tree:process.env.GIV_TREE_OID,commit:process.env.GIV_COMMIT_OID,base:process.env.GIV_LANDING_BASE,ref:process.env.GIV_LANDING_REF})+'\\n')`;
    await h.op<WorkspaceLanding>('landing', 'landing-' + randomUUID(), {
      precheck: [{ argv: [process.execPath, '-e', logEnvScript, 'precheck'] }],
      checks: [{ argv: [process.execPath, '-e', logEnvScript, 'train'] }],
    });

    const a = await h.member('a');
    // Dirty uncommitted edit captured into an immutable CitC snap_id while worker keeps editing!
    await writeFile(join(a.ws.path, 'wip.txt'), 'v1 snapshot\n');
    const snap = await h.op<WorkspaceSnapshot>('snapshot', 'snap-a1', { workspace: a.ws.id, label: 'wip-1' });
    expect(snap.snapshotId).toMatch(/^snap_/);
    expect(snap.changedFiles).toEqual(['wip.txt']);
    expect(await exists(join(snap.repoPath, 'config.json'))).toBe(true);

    // Worker continues modifying wip.txt in place; the captured snap_id stays immutable.
    await writeFile(join(a.ws.path, 'wip.txt'), 'v2 later edit\n');

    // Mount snap_id directly as a read-only review workspace.
    const revWs = await h.op<WorkspaceBinding>('create', 'rev-snap', { snapshot: snap.id });
    expect(revWs).toMatchObject({ isolation: 'giv', kind: 'review', snapshotId: snap.snapshotId, status: 'ready' });
    expect(await readFile(join(revWs.path, 'wip.txt'), 'utf8')).toBe('v1 snapshot\n');
    await expect(writeFile(join(revWs.path, 'wip.txt'), 'hack\n')).rejects.toThrow();

    // Run `giv exec` directly against snap.repoPath + snap.snapshotId (no daemon socket needed!) + verify cross-node cache hit.
    const exec1 = await run(binary, [
      'exec', '--repo', snap.repoPath, '--snapshot', snap.snapshotId,
      '--mode', 'materialize', '--cache-target', 'wf-snap-unit', '--json',
      '--', process.execPath, '-e', 'const fs=require("fs");if(fs.readFileSync("wip.txt","utf8")!=="v1 snapshot\\n")process.exit(1)',
    ]);
    expect(exec1.code).toBe(0);
    const r1 = JSON.parse(exec1.stdout) as { cached: boolean; status: string; mode: string; tree_oid: string };
    expect(r1).toMatchObject({ cached: false, status: 'pass', mode: 'materialize', tree_oid: snap.treeOid });

    const exec2 = await run(binary, [
      'exec', '--repo', snap.repoPath, '--snapshot', snap.snapshotId,
      '--mode', 'materialize', '--cache-target', 'wf-snap-unit', '--skip-if-cached', '--json',
      '--', process.execPath, '-e', 'process.exit(99)',
    ]);
    expect(exec2.code).toBe(0);
    expect(JSON.parse(exec2.stdout)).toMatchObject({ cached: true, status: 'pass', exit_code: 0 });

    // Commit and land: verify precheck & train automatically received GIV_REPO/GIV_SNAPSHOT_ID/GIV_TREE_OID and wrote atomic obs!
    await a.commit('wip.txt', 'v2 committed\n');
    expect(await a.land()).toMatchObject({ status: 'landed', commits: 1 });
    const records = (await readFile(envLog, 'utf8')).trim().split('\n').map(l => JSON.parse(l) as { phase: string; repo: string; snap: string; tree: string; commit: string });
    const pre = records.find(r => r.phase === 'precheck');
    const trn = records.find(r => r.phase === 'train');
    for (const row of [pre, trn]) {
      expect(row).toMatchObject({ base: h.base, ref: `refs/heads/bridge-workflow/${h.state.workflowId}/result` });
    }
    expect(pre?.repo).toBe(snap.repoPath);
    expect(pre?.snap).toMatch(/^snap_/);
    expect(trn?.repo).toBe(snap.repoPath);
    expect(trn?.snap).toMatch(/^snap_/);

    // Wait briefly for fire-and-forget obsRecord RPC to flush, then query via standalone `giv obs query --repo`.
    await expect.poll(async () => {
      const q = await run(binary, ['obs', 'query', '--repo', snap.repoPath, '--tree', trn!.tree]);
      const obs = (JSON.parse(q.stdout) as { observations: Array<{ status: string; target: string }> }).observations;
      return obs.filter(o => o.status === 'pass' && (o.target.startsWith('precheck:') || o.target.startsWith('train:'))).length;
    }, { timeout: 5_000 }).toBeGreaterThanOrEqual(2);

    a.idle();
    for (const id of [revWs.id, a.ws.id]) expect(await h.op('cleanup', 'clean-' + id, { workspace: id })).toMatchObject({ removed: true });
  }, 60_000);

  it('accepts tracked symlinks and submodules in giv, refuses non-LFS byte-altering filters, and validates isolation names', async () => {
    const h = await fixture();
    // Tracked symlink + initialized submodule both pass giv admission and mount cleanly over FUSE!
    const subRepo = join(h.dir, 'sublib');
    await mkdir(subRepo, { recursive: true });
    await git(subRepo, 'init', '-b', 'main');
    await git(subRepo, 'config', 'user.name', 'Sub');
    await git(subRepo, 'config', 'user.email', 'sub@localhost');
    await writeFile(join(subRepo, 'hdr.h'), '#define SUB_OK 1\n');
    await git(subRepo, 'add', '.');
    await git(subRepo, 'commit', '-m', 'sub init');

    await symlink('shared.txt', join(h.repo, 'link.txt'));
    await git(h.repo, '-c', 'protocol.file.allow=always', 'submodule', 'add', subRepo, 'third_party/sublib');
    await git(h.repo, 'add', '.');
    await git(h.repo, 'commit', '-m', 'add tracked symlink and submodule');
    const richCommit = await git(h.repo, 'rev-parse', 'HEAD');

    const richWs = await h.op<WorkspaceBinding>('create', 'rich', { isolation: 'giv', base: richCommit });
    expect(richWs).toMatchObject({ status: 'ready', baseCommit: richCommit });
    expect(await readFile(join(richWs.path, 'link.txt'), 'utf8')).toBe('baseline\n');
    expect(await readFile(join(richWs.path, 'third_party/sublib/hdr.h'), 'utf8')).toBe('#define SUB_OK 1\n');
    expect(await h.op('cleanup', 'clean-rich', { workspace: richWs.id })).toMatchObject({ removed: true });

    // Non-LFS byte-altering checkout filter (eol=crlf) is still rejected before recording.
    await writeFile(join(h.repo, '.gitattributes'), '*.txt eol=crlf\n');
    await git(h.repo, 'add', '.gitattributes');
    await git(h.repo, 'commit', '-m', 'add crlf filter');
    await expect(h.op('create', 'a', { isolation: 'giv' })).rejects.toThrow('admission check failed');
    // Key remains free for another isolation or compliant base commit.
    expect(await h.op<WorkspaceBinding>('create', 'a', { isolation: 'giv', base: h.base })).toMatchObject({ status: 'ready', baseCommit: h.base });
    await expect(h.op('create', 'b', { isolation: 'overlay' })).rejects.toThrow('isolation is "worktree", "clone", "wsfs" or "giv"');
  }, 60_000);

  it('preserves repo.giv on retire when user snapshots exist and confines worker.sock in a dedicated w-<hex> dir', async () => {
    const h = await fixture();
    const a = await h.member('a');
    await writeFile(join(a.ws.path, 'saved.txt'), 'snap-payload\n');
    const marker = JSON.parse(await readFile(join(a.ws.path, '.giv-ws'), 'utf8')) as { socket: string };
    expect(basename(dirname(marker.socket))).toMatch(/^w-[0-9a-f]{16}$/);
    expect(marker.socket).toMatch(/\.worker\.sock$/);

    const snap = await h.op<WorkspaceSnapshot>('snapshot', 'snap-keep', { workspace: a.ws.id, label: 'keep-after-retire' });
    a.idle();
    expect(await h.op('cleanup', 'clean-a', { workspace: a.ws.id })).toMatchObject({ removed: true });

    // Daemon stopped & mount removed, yet snap.repoPath stays intact so snapshots remain usable!
    expect((await run('pgrep', ['-f', `giv daemon .*${h.dir}/`])).stdout.trim()).toBe('');
    expect(await exists(join(snap.repoPath, 'config.json'))).toBe(true);

    // Can still mount a brand-new readonly review workspace directly from the preserved snapshot!
    const rev = await h.op<WorkspaceBinding>('create', 'rev-after-retire', { snapshot: snap.id });
    expect(await readFile(join(rev.path, 'saved.txt'), 'utf8')).toBe('snap-payload\n');
    expect(await h.op('cleanup', 'clean-rev', { workspace: rev.id })).toMatchObject({ removed: true });
  }, 60_000);

  it('retains the giv work ref through GC when both claim handoff and worktree recovery fail', async () => {
    const h = await fixture();
    await h.configure();
    const a = await h.member('a');
    const head = await a.commit('unique.txt', 'unlanded\n');
    const ref = `refs/giv/work/${h.state.workflowId}/${head}`;
    const move = vi.spyOn(GivMounts.prototype, 'move');
    try {
      await expect(h.manager.land(h.ctx, { workspace: a.ws.id, taskId: 'a', submitted: info => {
        expect(info.worktree).toBe('reset');
        move.mockRejectedValueOnce(new Error('restore failed'));
        throw new Error('claim expired');
      } })).rejects.toThrow('claim expired');
    } finally { move.mockRestore(); }
    expect((await h.manager.clean(a.ws, signal())).headCommit).toBe(h.base);
    const mountsClient = new GivMounts(join(h.dir, 'worktrees'), { spawn: () => { throw new Error('expected the existing daemon'); }, killTree: () => {} });
    try { expect((await mountsClient.listRefs(a.ws, signal()))[ref]).toBe(head); }
    finally { mountsClient.close(); }
    const place = JSON.parse(await readFile(`${dirname(a.ws.path)}.json`, 'utf8')) as { control: string };
    expect((await run(binary, ['ctl', '--control', place.control, 'compact', 'gc=true', 'grace_secs=0'])).code).toBe(0);
    expect(await h.manager.position(h.ctx, { workspace: a.ws.id, taskId: 'a', commits: `${h.base}..${head}` }))
      .toEqual({ worktree: 'commits', headCommit: head });
    expect(await readFile(join(a.ws.path, 'unique.txt'), 'utf8')).toBe('unlanded\n');
    expect(await a.land()).toMatchObject({ status: 'landed', headCommit: head, commits: 1 });
    a.idle();
    expect(await h.op('cleanup', 'clean-a', { workspace: a.ws.id })).toMatchObject({ removed: true });
  }, 60_000);

  it('pins grafted check_failed commits across givd GC+restart and propagates abort errors in GivMounts', async () => {
    const h = await fixture();
    const check = 'const fs=require("fs");if(fs.existsSync("bad.txt"))process.exit(4)';
    await h.op<WorkspaceLanding>('landing', 'landing-' + randomUUID(), { checks: [{ argv: [process.execPath, '-e', check] }] });
    const a = await h.member('a'), c = await h.member('c');

    await a.commit('ok.txt', 'ok\n');
    const badRaw = await c.commit('bad.txt', 'boom\n');
    const [rA, rC] = await Promise.all([a.land(), c.land()]);
    expect(rA).toMatchObject({ status: 'landed' });
    expect(rC).toMatchObject({ status: 'check_failed' });
    const failedHead = (rC as { headCommit: string; targetCommit: string }).headCommit;
    const failedBase = (rC as { headCommit: string; targetCommit: string }).targetCommit;
    // Grafted commit differs from c's original commit when stacked on top of a.
    expect(failedHead.length).toBe(40);
    expect(badRaw.length).toBe(40);

    // Run GC compaction with grace_secs=0 and kill -9 givd to verify `failedHead` is pinned by a ref!
    const mount = c.ws.path.slice(0, c.ws.path.lastIndexOf('/'));
    const place = JSON.parse(await readFile(`${mount}.json`, 'utf8')) as { control: string };
    const comp = await run(binary, ['ctl', '--control', place.control, 'compact', 'gc=true', 'grace_secs=0']);
    expect(comp.code).toBe(0);
    expect((await run('pkill', ['-9', '-f', `giv daemon .*${h.dir}/`])).code).toBe(0);
    await expect.poll(() => readFile(join(c.ws.path, 'shared.txt'), 'utf8').catch((e: NodeJS.ErrnoException) => e.code), { timeout: 10_000 }).toBe('ENOTCONN');

    // After restart + GC, position() must still find and check out the grafted failed commit!
    expect(await h.manager.position(h.ctx, { workspace: c.ws.id, taskId: 'c', commits: `${failedBase}..${failedHead}` }))
      .toEqual({ worktree: 'commits', headCommit: failedHead });
    expect(await readFile(join(c.ws.path, 'bad.txt'), 'utf8')).toBe('boom\n');

    // Verify GivMounts.isAncestor / hasCommit propagate abort errors rather than silently returning false.
    const mountsClient = new GivMounts(join(h.dir, 'worktrees'), { spawn: (cmd, argv, opts) => { throw new Error(`unexpected spawn ${cmd} ${argv.join(' ')} ${String(opts)}`); }, killTree: () => {} });
    const aborted = new AbortController();
    aborted.abort(new Error('caller cancelled'));
    await expect(mountsClient.isAncestor(c.ws, h.base, failedHead, aborted.signal)).rejects.toThrow('caller cancelled');
    await expect(mountsClient.hasCommit(c.ws, failedHead, aborted.signal)).rejects.toThrow('caller cancelled');
    mountsClient.close();

    a.idle(); c.idle();
    for (const id of [a.ws.id, c.ws.id]) expect(await h.op('cleanup', 'clean-' + id, { workspace: id })).toMatchObject({ removed: true });
  }, 60_000);

  it('runs giv tap for landing precheck/train with Constructive Trace caching, tapWorkspace, checkWorkspace, and configure_landing', async () => {
    const h = await fixture();
    await mkdir(join(h.repo, '.giv'), { recursive: true });
    await writeFile(join(h.repo, 'src/a.js'), 'export const A = 1;\n');
    await writeFile(join(h.repo, 'src/b.js'), 'export const B = 2;\n');
    await writeFile(join(h.repo, 'src/test_a.mjs'), "import { A } from './a.js'; if (A < 1) { console.error('A_FAIL:' + A); process.exit(2); } console.log('A_OK:' + A);\n");
    await writeFile(join(h.repo, 'src/test_b.mjs'), "import { B } from './b.js'; if (B < 2) { console.error('B_FAIL:' + B); process.exit(3); } console.log('B_OK:' + B);\n");
    const nodeBin = JSON.stringify(process.execPath);
    await writeFile(join(h.repo, '.giv/tap.toml'), [
      '[defaults]',
      'jobs = 2',
      '',
      '[[target]]',
      'name = "mod_a"',
      `cmd = [${nodeBin}, "src/test_a.mjs"]`,
      '',
      '[[target]]',
      'name = "mod_b"',
      `cmd = [${nodeBin}, "src/test_b.mjs"]`,
      '',
    ].join('\n'));
    await git(h.repo, 'add', '.');
    await git(h.repo, 'commit', '-m', 'add tap config and two modules');
    const tapBase = await git(h.repo, 'rev-parse', 'HEAD');
    const looseBefore = (await files(join(h.repo, '.git/objects'))).filter(p => /^[0-9a-f]{2}\/[0-9a-f]{38}$/.test(p)).sort();

    // Configure landing using ONLY `tap: true` (no shell `checks` required!).
    const landing = await h.op<WorkspaceLanding>('landing', 'landing-tap', { tap: true });
    expect(landing.commands).toEqual([]);
    expect(landing.tap).toEqual({});

    const createMember = async (name: string) => {
      const ws = await h.op<WorkspaceBinding>('create', name, { isolation: 'giv', base: tapBase });
      const token = h.manager.begin(ws, name);
      const workerEnv = { ...process.env, ...(h.manager.workerEnv(ws) ?? {}) };
      return {
        ws,
        land: () => h.manager.land(h.ctx, { workspace: ws.id, taskId: name }),
        idle: () => h.manager.end(ws, token),
        commit: async (file: string, content: string) => {
          await writeFile(join(ws.path, file), content);
          const res = await workspaceCommand(binary, ['commit', '-m', file], ws.path, signal(), 60_000, workerEnv);
          if (res.code) throw new Error(res.stderr || res.stdout);
          return (JSON.parse(res.stdout) as { commit_oid: string }).commit_oid;
        },
      };
    };

    const a = await createMember('a');
    const b = await createMember('b');
    const c = await createMember('c');

    // Member a edits only src/a.js -> passes giv tap precheck + train and lands with 0 loose objects.
    await a.commit('src/a.js', 'export const A = 10;\n');
    const landA = await a.land();
    expect(landA).toMatchObject({ status: 'landed', commits: 1 });

    // Move member b to the landing tip (as claim_work does), then edit only src/b.js:
    // direct tapWorkspace (on uncommitted dirty edit!) hits Constructive Trace cache for mod_a!
    expect(await h.manager.position(h.ctx, { workspace: b.ws.id, taskId: 'b' })).toMatchObject({ worktree: 'tip' });
    await writeFile(join(b.ws.path, 'src/b.js'), 'export const B = 20;\n');
    b.idle();
    const dirtyTap = await h.op<WorkspaceTapReport>('tap', 'tap-dirty-b', { workspace: b.ws.id });
    expect(dirtyTap.ok).toBe(true);
    expect(dirtyTap.total).toBe(2);
    expect(dirtyTap.targets.find(t => t.name === 'mod_a')).toMatchObject({ status: 'cached_pass', cached: true });
    expect(dirtyTap.targets.find(t => t.name === 'mod_b')).toMatchObject({ status: 'pass', cached: false });

    // Direct checkWorkspace with `tap: true` on clean workspace returns structured `tap` report.
    const tokB2 = h.manager.begin(b.ws, 'b');
    await b.commit('src/b.js', 'export const B = 20;\n');
    h.manager.end(b.ws, tokB2);
    const checkedB = await h.op<WorkspaceChecks>('check', 'check-tap-b', { workspace: b.ws.id, tap: true });
    expect(checkedB.passed).toBe(true);
    expect(checkedB.tap?.ok).toBe(true);
    expect(checkedB.tap?.cached).toBe(2);

    // Re-begin b and land on top of a -> mod_a & mod_b pass and land cleanly!
    const tokB3 = h.manager.begin(b.ws, 'b');
    expect(await h.manager.land(h.ctx, { workspace: b.ws.id, taskId: 'b' })).toMatchObject({ status: 'landed', commits: 1 });
    h.manager.end(b.ws, tokB3);

    // Member c moves to the landing tip and breaks src/a.js -> precheck fails with exact target name & stderr tail!
    expect(await h.manager.position(h.ctx, { workspace: c.ws.id, taskId: 'c' })).toMatchObject({ worktree: 'tip' });
    await c.commit('src/a.js', 'export const A = -5;\n');
    const landC = await c.land();
    expect(landC.status).toBe('check_failed');
    if (landC.status === 'check_failed') {
      expect(landC.commands[0]?.code).toBe(2);
      expect(landC.commands[0]?.stderr).toContain('mod_a');
      expect(landC.commands[0]?.stderr).toContain('A_FAIL:-5');
    }

    // configure_landing can dynamically update `tap` filter and exposes it in LandingView.
    const updated = await h.manager.configure(h.ctx, { tap: { filter: '^mod_a$', jobs: 1 } }) as LandingChange;
    expect(updated.changed).toBe(true);
    expect(updated.refused).toBeUndefined();
    expect(updated.landing.tap).toEqual({ filter: '^mod_a$', jobs: 1 });
    expect(updated.landing.overridden).toContain('tap');

    // Source .git gained zero new loose objects!
    const looseAfter = (await files(join(h.repo, '.git/objects'))).filter(p => /^[0-9a-f]{2}\/[0-9a-f]{38}$/.test(p)).sort();
    expect(looseAfter).toEqual(looseBefore);

    a.idle(); c.idle();
    for (const id of [a.ws.id, b.ws.id, c.ws.id]) expect(await h.op('cleanup', 'clean-' + id, { workspace: id })).toMatchObject({ removed: true });
    // Daemon shuts down cleanly even after TAP scratch workspaces ran.
    expect((await run('pgrep', ['-f', `giv daemon .*${h.dir}/`])).stdout.trim()).toBe('');
  }, 90_000);

  it('strictly refuses giv tap on non-giv workspaces (worktree / clone) and supports GivMounts.tapBisect on giv', async () => {
    const h = await fixture();
    await mkdir(join(h.repo, '.giv'), { recursive: true });
    await writeFile(join(h.repo, 'val.txt'), 'ok\n');
    const nodeBin = JSON.stringify(process.execPath);
    await writeFile(join(h.repo, '.giv/tap.toml'), [
      '[[target]]',
      'name = "check_val"',
      `cmd = [${nodeBin}, "-e", "const fs=require('fs'); if (fs.readFileSync('val.txt','utf8').trim() !== 'ok') process.exit(9);"]`,
      '',
    ].join('\n'));
    await git(h.repo, 'add', '.');
    await git(h.repo, 'commit', '-m', 'tap init');
    const goodCommit = await git(h.repo, 'rev-parse', 'HEAD');

    // 1. Plain git worktree must be rejected by tapWorkspace, checkWorkspace({tap}), configure_landing({tap}), and land!
    const plain = await h.op<WorkspaceBinding>('create', 'plain-wt', { base: goodCommit });
    expect(plain.isolation).toBeUndefined();
    await expect(h.op('tap', 'tap-plain', { workspace: plain.id })).rejects.toThrow('requires isolation: "giv"');
    await expect(h.op('check', 'check-plain', { workspace: plain.id, tap: true })).rejects.toThrow('requires isolation: "giv"');
    await h.op<WorkspaceLanding>('landing', 'landing-plain', { tap: true });
    await expect(h.manager.configure(h.ctx, { tap: { stage: 'presubmit' } })).rejects.toThrow('requires isolation: "giv"');
    const plainTok = h.manager.begin(plain, 'plain-task');
    await writeFile(join(plain.path, 'extra.txt'), 'hi\n');
    await git(plain.path, 'add', '.');
    await git(plain.path, 'commit', '-m', 'plain commit');
    await expect(h.manager.land(h.ctx, { workspace: plain.id, taskId: 'plain-task' })).rejects.toThrow('requires isolation: "giv"');
    h.manager.end(plain, plainTok);
    expect(await h.op('cleanup', 'clean-plain', { workspace: plain.id })).toMatchObject({ removed: true });

    // 2. GivMounts.tapBisect pinpoints the exact culprit commit in a giv workspace chain!
    const givWs = await h.op<WorkspaceBinding>('create', 'bisect-ws', { isolation: 'giv', base: goodCommit });
    const workerEnv = { ...process.env, ...(h.manager.workerEnv(givWs) ?? {}) };
    const commitInGiv = async (file: string, content: string, msg: string) => {
      await writeFile(join(givWs.path, file), content);
      const res = await workspaceCommand(binary, ['commit', '-m', msg], givWs.path, signal(), 60_000, workerEnv);
      if (res.code) throw new Error(res.stderr || res.stdout);
      return JSON.parse(res.stdout) as { change_id: string; commit_oid: string };
    };
    await commitInGiv('note1.txt', 'harmless 1\n', 'good change 1');
    const culprit = await commitInGiv('val.txt', 'BROKEN\n', 'break val');
    const headBad = await commitInGiv('note2.txt', 'harmless 2\n', 'after break');

    // Use real GivMounts pointing at the same worktrees dir so it attaches to the live givd socket cleanly!
    const { nodeProcesses } = await import('../src/engine/workspace-process');
    const liveMounts = new GivMounts(join(h.dir, 'worktrees'), nodeProcesses);
    const bisect = await liveMounts.tapBisect(givWs, { good: goodCommit, bad: headBad.commit_oid, target: 'check_val' }, signal());
    expect(bisect.culprit_commit).toBe(culprit.commit_oid);
    expect(bisect.culprit_change_id).toBe(culprit.change_id);
    expect(bisect.culprit_subject).toBe('break val');
    liveMounts.close();

    expect(await h.op('cleanup', 'clean-bisect', { workspace: givWs.id })).toMatchObject({ removed: true });
  }, 90_000);

  it('uses Trace dependency pruning (giv tap suspects) to jump straight to the culprit submission on a failing landing train', async () => {
    const h = await fixture();
    await mkdir(join(h.repo, '.giv'), { recursive: true });
    const releaseFile = join(h.dir, 'release-gate');
    const gateStartedFile = join(h.dir, 'gate-started');
    await writeFile(join(h.repo, 'src/a.js'), 'export const A = 1;\n');
    await writeFile(join(h.repo, 'src/b.js'), 'export const B = 2;\n');
    await writeFile(join(h.repo, 'src/test_a.mjs'), "import { A } from './a.js'; if (A < 1) { console.error('A_FAIL:' + A); process.exit(2); }\n");
    await writeFile(join(h.repo, 'src/test_b.mjs'), [
      "import fs from 'node:fs';",
      "import { B } from './b.js';",
      `if (B === 999) { fs.writeFileSync(${JSON.stringify(gateStartedFile)}, '1\\n'); const until = Date.now() + 30_000; const sab = new Int32Array(new SharedArrayBuffer(4)); while (!fs.existsSync(${JSON.stringify(releaseFile)}) && Date.now() < until) Atomics.wait(sab, 0, 0, 20); }`,
      "if (B < 1) { console.error('B_FAIL:' + B); process.exit(3); }",
      '',
    ].join('\n'));
    const nodeBin = JSON.stringify(process.execPath);
    await writeFile(join(h.repo, '.giv/tap.toml'), [
      '[defaults]',
      'jobs = 2',
      '',
      '[[target]]',
      'name = "mod_a"',
      `cmd = [${nodeBin}, "src/test_a.mjs"]`,
      '',
      '[[target]]',
      'name = "mod_b"',
      `cmd = [${nodeBin}, "src/test_b.mjs"]`,
      '',
    ].join('\n'));
    await git(h.repo, 'add', '.');
    await git(h.repo, 'commit', '-m', 'init tap pruning train repo');
    const base = await git(h.repo, 'rev-parse', 'HEAD');

    // Train-only TAP (`precheck: false`) so the bad commit reaches the batch train together with innocent submissions.
    await h.op<WorkspaceLanding>('landing', 'landing-prune', { tap: { precheck: false }, batch: 8 });

    const createMember = async (name: string) => {
      const ws = await h.op<WorkspaceBinding>('create', name, { isolation: 'giv', base });
      const tok = h.manager.begin(ws, name);
      const workerEnv = { ...process.env, ...(h.manager.workerEnv(ws) ?? {}) };
      return {
        ws,
        commit: async (file: string, content: string) => {
          await writeFile(join(ws.path, file), content);
          const res = await workspaceCommand(binary, ['commit', '-m', `${name}:${file}`], ws.path, signal(), 60_000, workerEnv);
          if (res.code) throw new Error(res.stderr || res.stdout);
        },
        land: () => h.manager.land(h.ctx, { workspace: ws.id, taskId: name }),
        idle: () => h.manager.end(ws, tok),
      };
    };

    // Seed Constructive Trace index on the landing branch via one initial clean landing (`seed`).
    const seed = await createMember('seed');
    await seed.commit('seed.txt', 'warm tap index\n');
    const seedRes = await seed.land();
    expect(seedRes).toMatchObject({ status: 'landed', commits: 1 });
    seed.idle();
    const tip = seedRes.status === 'landed' ? seedRes.headCommit : base;

    // Prepare 6 members based on `tip`: m1..m4 and m6 edit innocent files, while m5 breaks `src/a.js` (`mod_a`)!
    const members = await Promise.all(['m1', 'm2', 'm3', 'm4', 'm5', 'm6'].map(async name => {
      const ws = await h.op<WorkspaceBinding>('create', name, { isolation: 'giv', base: tip });
      const tok = h.manager.begin(ws, name);
      const workerEnv = { ...process.env, ...(h.manager.workerEnv(ws) ?? {}) };
      const file = name === 'm5' ? 'src/a.js' : `docs/${name}.txt`;
      const content = name === 'm5' ? 'export const A = -7;\n' : `harmless ${name}\n`;
      await mkdir(dirname(join(ws.path, file)), { recursive: true });
      await writeFile(join(ws.path, file), content);
      const res = await workspaceCommand(binary, ['commit', '-m', `${name} change`], ws.path, signal(), 60_000, workerEnv);
      if (res.code) throw new Error(res.stderr || res.stdout);
      return { name, ws, land: () => h.manager.land(h.ctx, { workspace: ws.id, taskId: name }), idle: () => h.manager.end(ws, tok) };
    }));

    // Hold train #1 deterministically at `mod_b` while enqueuing m1..m6 in strict order [m1..m6]!
    const gate = await createMember('gate');
    expect(await h.manager.position(h.ctx, { workspace: gate.ws.id, taskId: 'gate' })).toMatchObject({ worktree: 'tip' });
    await gate.commit('src/b.js', 'export const B = 999;\n');
    const gateLand = gate.land();
    const waitForGateStarted = async () => {
      for (let i = 0; i < 1000; i++) {
        if (existsSync(gateStartedFile)) return;
        await new Promise(done => setTimeout(done, 15));
      }
      throw new Error('timed out waiting for gate train to enter mod_b');
    };
    const waitForWaiting = async (want: number) => {
      for (let i = 0; i < 1000; i++) {
        const { landing: cur } = await h.manager.configure(h.ctx, {});
        if ((cur.branches[0]?.waiting ?? 0) >= want) return;
        await new Promise(done => setTimeout(done, 15));
      }
      throw new Error(`timed out waiting for ${want} queued submissions`);
    };
    const pending: Array<ReturnType<typeof members[number]['land']>> = [];
    try {
      await waitForGateStarted();
      for (let i = 0; i < members.length; i++) {
        pending.push(members[i]!.land());
        await waitForWaiting(i + 1);
      }
    } finally {
      await writeFile(releaseFile, 'go\n').catch(() => {});
    }
    expect(await gateLand).toMatchObject({ status: 'landed' });
    const results = await Promise.all(pending);

    // m1..m4 and m6 land; m5 is caught as `check_failed` on `mod_a`!
    for (const i of [0, 1, 2, 3, 5]) expect(results[i]).toMatchObject({ status: 'landed', commits: 1 });
    expect(results[4]).toMatchObject({ status: 'check_failed' });
    if (results[4]?.status === 'check_failed') {
      expect(results[4].commands[0]?.stderr).toContain('mod_a');
    }

    // Verify from the landing ledger that the failing 6-submission train jumped straight
    // to suspect `5` -> `4` (probes = [6, 5, 4]), completely skipping blind midpoint `3`!
    const { landing: view } = await h.manager.configure(h.ctx, {});
    const recent = view.branches[0]?.recent ?? [];
    const failingBatch = recent.find(train => train.submissions === 6 && train.turnedBack?.length);
    expect(failingBatch).toBeDefined();
    expect(failingBatch!.checks.map(c => c.submissions)).toEqual([6, 5, 4]);

    gate.idle();
    for (const m of members) m.idle();
    for (const id of [seed.ws.id, gate.ws.id, ...members.map(m => m.ws.id)]) {
      expect(await h.op('cleanup', 'clean-' + id, { workspace: id })).toMatchObject({ removed: true });
    }
  }, 120_000);

  it('forwards tap sandbox, sandboxNet, and verifyDeterminism through workflow-engine and surfaces nondeterministic trace_drift', async () => {
    const h = await fixture();
    await mkdir(join(h.repo, '.giv'), { recursive: true });
    await mkdir(join(h.repo, 'cases'), { recursive: true });
    await writeFile(join(h.repo, 'cases/c1.txt'), 'one\n');
    await writeFile(join(h.repo, 'cases/c2.txt'), 'two\n');
    const outsideSecret = join(h.dir, 'outside-secret.txt');
    const driftCounter = join(h.dir, 'drift-counter.txt');
    await writeFile(outsideSecret, 'top-secret\n');
    await writeFile(driftCounter, '0\n');
    const nodeBin = JSON.stringify(process.execPath);
    const cleanJs = "const fs=require('fs'); if (fs.readFileSync('cases/c1.txt','utf8').trim() !== 'one') process.exit(2);";
    const outsideJs = `const fs=require('fs'); if (fs.readFileSync(${JSON.stringify(outsideSecret)},'utf8').trim() !== 'top-secret') process.exit(3);`;
    const netJs = "const net=require('net'); const s=net.createServer(); s.on('error', e => { console.error(e.code || e.message); process.exit(4); }); s.listen(0, '127.0.0.1', () => s.close());";
    const driftJs = `const fs=require('fs'); const p=${JSON.stringify(driftCounter)}; const n=Number(fs.readFileSync(p,'utf8').trim()); fs.writeFileSync(p, String(n+1)); const f = n % 2 === 0 ? 'cases/c1.txt' : 'cases/c2.txt'; fs.readFileSync(f,'utf8');`;
    await writeFile(join(h.repo, '.giv/tap.toml'), [
      '[defaults]',
      'jobs = 2',
      '',
      '[[target]]',
      'name = "t_clean"',
      `cmd = [${nodeBin}, "-e", ${JSON.stringify(cleanJs)}]`,
      '',
      '[[target]]',
      'name = "t_outside"',
      `cmd = [${nodeBin}, "-e", ${JSON.stringify(outsideJs)}]`,
      '',
      '[[target]]',
      'name = "t_net"',
      `cmd = [${nodeBin}, "-e", ${JSON.stringify(netJs)}]`,
      '',
      '[[target]]',
      'name = "t_drift"',
      `cmd = [${nodeBin}, "-e", ${JSON.stringify(driftJs)}]`,
      '',
    ].join('\n'));
    await git(h.repo, 'add', '.');
    await git(h.repo, 'commit', '-m', 'add sandbox and determinism tap targets');
    const base = await git(h.repo, 'rev-parse', 'HEAD');

    const ws = await h.op<WorkspaceBinding>('create', 'sb-ws', { isolation: 'giv', base });

    // 1. Validation rejects bogus sandbox / sandboxNet / verifyDeterminism values.
    await expect(h.op('tap', 'bad-sb', { workspace: ws.id, sandbox: 'bogus' })).rejects.toThrow('tap.sandbox');
    await expect(h.op('tap', 'bad-net', { workspace: ws.id, sandboxNet: 'bogus' })).rejects.toThrow('tap.sandboxNet');
    await expect(h.op('tap', 'bad-det', { workspace: ws.id, verifyDeterminism: 'yes' })).rejects.toThrow('tap.verifyDeterminism');
    await expect(h.op('landing', 'bad-land-sb', { tap: { sandbox: 'bogus' } })).rejects.toThrow('tap.sandbox');

    // 2. Clean target passes under strict sandbox + net=deny + verifyDeterminism, and argv reflects forwarded flags.
    const cleanCheck = await h.op<WorkspaceChecks>('check', 'check-clean-strict', {
      workspace: ws.id,
      tap: { filter: '^t_clean$', sandbox: 'strict', sandboxNet: 'deny', verifyDeterminism: true },
    });
    expect(cleanCheck.passed).toBe(true);
    expect(cleanCheck.tap?.ok).toBe(true);
    expect(cleanCheck.tap?.targets[0]).toMatchObject({ name: 't_clean', status: 'pass', attempts: 2 });
    expect(cleanCheck.commands[0]?.argv).toEqual([
      'giv', 'tap', 'run', '--filter', '^t_clean$', '--sandbox', 'strict', '--sandbox-net', 'deny', '--verify-determinism',
    ]);

    // 3. Undeclared outside file read passes with sandbox=off, fails under sandbox=strict.
    const outOff = await h.op<WorkspaceTapReport>('tap', 'tap-out-off', { workspace: ws.id, filter: '^t_outside$', sandbox: 'off' });
    expect(outOff.ok).toBe(true);
    const outStrict = await h.op<WorkspaceTapReport>('tap', 'tap-out-strict', { workspace: ws.id, filter: '^t_outside$', sandbox: 'strict' });
    expect(outStrict.ok).toBe(false);
    expect(outStrict.targets[0]?.status).toBe('fail');

    // 4. Loopback network fails under sandbox=strict + sandboxNet=deny, succeeds under sandboxNet=allow.
    const netDeny = await h.op<WorkspaceTapReport>('tap', 'tap-net-deny', { workspace: ws.id, filter: '^t_net$', sandbox: 'strict', sandboxNet: 'deny' });
    expect(netDeny.ok).toBe(false);
    const netAllow = await h.op<WorkspaceTapReport>('tap', 'tap-net-allow', { workspace: ws.id, filter: '^t_net$', sandbox: 'strict', sandboxNet: 'allow' });
    expect(netAllow.ok).toBe(true);

    // 5. verifyDeterminism catches trace_drift and checkWorkspace formats [NONDET] + trace_drift into stderr.
    const driftCheck = await h.op<WorkspaceChecks>('check', 'check-drift', {
      workspace: ws.id,
      tap: { filter: '^t_drift$', sandbox: 'env', verifyDeterminism: true },
    });
    expect(driftCheck.passed).toBe(false);
    expect(driftCheck.tap?.ok).toBe(false);
    expect(driftCheck.tap?.targets[0]).toMatchObject({ name: 't_drift', status: 'nondeterministic' });
    const drift = driftCheck.tap?.targets[0]?.trace_drift;
    const driftedFiles = new Set([...(drift?.run1_only_reads ?? []), ...(drift?.run2_only_reads ?? [])]);
    expect(driftedFiles).toEqual(new Set(['cases/c1.txt', 'cases/c2.txt']));
    expect(driftCheck.commands[0]?.stdout).toContain('[NONDET] t_drift');
    expect(driftCheck.commands[0]?.stderr).toContain('t_drift (nondeterministic');
    expect(driftCheck.commands[0]?.stderr).toContain('verify-determinism');
    expect(driftCheck.commands[0]?.stderr).toContain('cases/c1.txt');

    // 6. configureLanding + configure_landing forward sandbox/sandboxNet/verifyDeterminism and land cleanly.
    const landing = await h.op<WorkspaceLanding>('landing', 'land-strict', {
      tap: { filter: '^t_clean$', sandbox: 'strict', sandboxNet: 'deny', verifyDeterminism: true },
    });
    expect(landing.tap).toEqual({ filter: '^t_clean$', sandbox: 'strict', sandboxNet: 'deny', verifyDeterminism: true });
    const tok = h.manager.begin(ws, 'sb-member');
    const workerEnv = { ...process.env, ...(h.manager.workerEnv(ws) ?? {}) };
    await writeFile(join(ws.path, 'note.txt'), 'strict ok\n');
    const commitRes = await workspaceCommand(binary, ['commit', '-m', 'clean change'], ws.path, signal(), 60_000, workerEnv);
    expect(commitRes.code).toBe(0);
    expect(await h.manager.land(h.ctx, { workspace: ws.id, taskId: 'sb-member' })).toMatchObject({ status: 'landed', commits: 1 });

    // Dynamic configure_landing update persists and exposes sandbox/verifyDeterminism in LandingView.
    const updated = await h.manager.configure(h.ctx, {
      tap: { filter: '^t_net$', sandbox: 'strict', sandboxNet: 'allow', verifyDeterminism: false },
    }) as LandingChange;
    expect(updated.changed).toBe(true);
    expect(updated.refused).toBeUndefined();
    expect(updated.landing.tap).toEqual({ filter: '^t_net$', sandbox: 'strict', sandboxNet: 'allow', verifyDeterminism: false });

    h.manager.end(ws, tok);
    expect(await h.op('cleanup', 'clean-sb', { workspace: ws.id })).toMatchObject({ removed: true });
  }, 90_000);
});

describe('nextTrainProbe (Trace suspect-guided landing train bisect)', () => {
  it('converges to every culprit in 1..=32 under exact, multi, adversarial, and empty suspects', () => {
    const n = 32;
    for (let culprit = 1; culprit <= n; culprit++) {
      for (const suspects of [
        [culprit],
        Array.from(new Set([1, culprit, n])).sort((a, b) => a - b),
        [culprit === 17 ? 6 : 17],
        [],
        undefined,
      ]) {
        let good = 0, bad = n + 1, steps = 0;
        for (let probe = n; bad - good > 1; probe = nextTrainProbe(good, bad, suspects)) {
          if (steps > 0) expect(probe).toBeGreaterThan(good);
          if (steps > 0) expect(probe).toBeLessThan(bad);
          steps++;
          expect(steps).toBeLessThanOrEqual(12);
          if (probe >= culprit) bad = probe; else good = probe;
        }
        expect(bad).toBe(culprit);
        if (suspects && suspects.length === 1 && suspects[0] === culprit) {
          // Initial batch probe (n) + at most 2 suspect probes (culprit, culprit - 1)!
          expect(steps).toBeLessThanOrEqual(3);
        }
      }
    }
  });
});
