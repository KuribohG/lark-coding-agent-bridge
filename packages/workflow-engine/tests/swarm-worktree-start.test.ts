import { randomUUID } from 'node:crypto';
import { access, mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import Database from 'better-sqlite3';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { callWorkflow, stopReasonOf, WorkflowRuntime, type WorkerRunner, type WorkerRunSpec, type WorkflowRoot, type WorkflowStopReason } from '../src';
import { WorkflowWorkspaces } from '../src/engine/workspaces';
import { workspaceCommand } from '../src/engine/workspace-process';
import type { WorkspaceBinding } from '../src/engine/workspace-types';
import { gate, writes } from './helpers/held-git';

const cleanup: Array<() => Promise<unknown>> = [];
afterEach(async () => { for (const close of cleanup.splice(0).reverse()) await close(); }, 30_000);
const exists = (path: string) => access(path).then(() => true, () => false);
async function git(cwd: string, ...argv: string[]) {
  const result = await workspaceCommand('git', argv, cwd, new AbortController().signal);
  if (result.code) throw new Error(result.stderr || result.stdout);
  return result.stdout.trim();
}

/** Turns that run until the workflow stops them: a member that has started is one whose spec is here. */
function standingRunner() {
  const specs: WorkerRunSpec[] = [];
  const active = new Map<string, () => void>();
  const runner: WorkerRunner = {
    async start(spec) {
      await spec.validateBeforeRun();
      specs.push(spec);
      let stopped: WorkflowStopReason | undefined;
      let end!: () => void;
      const ended = new Promise<void>(resolve => { end = resolve; });
      if (spec.memberKey) active.set(spec.memberKey, end);
      const abort = () => { stopped ??= stopReasonOf(spec.signal); end(); };
      spec.signal.addEventListener('abort', abort, { once: true });
      if (spec.signal.aborted) abort();
      return { runId: randomUUID(), result: ended.then(() => stopped === undefined ? 'completed' as const : 'stopped' as const),
        stop: async reason => { stopped ??= reason; end(); },
        waitForExit: async () => true, stopReason: () => stopped,
        async *events() {
          yield { type: 'session' as const, nativeSessionId: spec.resume?.id ?? 'native-' + randomUUID() };
          await ended;
          if (!stopped) {
            yield { type: 'final_text' as const, text: 'done' };
            yield { type: 'done' as const, normal: true };
          }
        } };
    },
  };
  return { runner, specs, finish(name: string) {
    const end = active.get(name);
    if (!end) throw new Error(`No active turn for ${name}`);
    active.delete(name);
    end();
  } };
}

async function harness() {
  const authorizeWorkspace = vi.fn(async () => {});
  const dir = await mkdtemp(join(tmpdir(), 'swarm-worktrees-'));
  cleanup.push(() => rm(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 }));
  const repo = join(dir, 'repo'); await mkdir(repo);
  await git(repo, 'init', '-b', 'main'); await git(repo, 'config', 'user.name', 'Test'); await git(repo, 'config', 'user.email', 'test@localhost');
  await git(repo, 'config', 'core.autocrlf', 'false');
  await writeFile(join(repo, 'README'), 'base\n'); await git(repo, 'add', '.'); await git(repo, 'commit', '-m', 'base');
  const root: WorkflowRoot = { scopeId: 'chat', profile: 'embedded', agentKind: 'custom-agent', cwdRealpath: repo,
    policyFingerprint: 'full', catalogBinding: 'main', modelSettings: {} };
  const fake = standingRunner(), held = gate(dir);
  const path = join(dir, 'workflows.sqlite');
  const create = () => new WorkflowRuntime({ path, resolveRoot: async () => root, wakeMain: async () => {}, authorizeWorkspace,
    retryDelaysMs: [20], runner: fake.runner, processes: held.processes });
  let runtime = create();
  await runtime.start();
  cleanup.push(() => runtime.close());
  const state = () => runtime.kernel.state(root.scopeId)!;
  const main = <T = unknown>(method: string, args: Record<string, unknown> = {}) => {
    const bound = runtime.bindMain(root.scopeId, runtime.kernel.state(root.scopeId) ? 'continue' : 'start');
    return (callWorkflow(method, { operationId: randomUUID(), ...args }, bound.env) as Promise<T>).finally(() => bound.release());
  };
  return {
    ...fake, held, dir, repo, state, main,
    /** Pause exactly one host operation so another request can change the swarm before it returns. */
    holdWorkspace(error?: Error) {
      let resume!: () => void;
      const released = new Promise<void>(resolve => { resume = resolve; });
      const started = new Promise<void>(resolve => {
        authorizeWorkspace.mockImplementationOnce(async () => { resolve(); await released; if (error) throw error; });
      });
      return { started, resume };
    },
    until: (check: () => void | Promise<void>, timeout = 10_000) => vi.waitFor(async () => { await runtime.tick(); await check(); }, { timeout, interval: 20 }),
    /** Lets the scheduler pass a few times, for what must not happen. */
    async settle() { for (let pass = 0; pass < 5; pass++) { await runtime.tick(); await new Promise(done => setTimeout(done, 30)); } },
    run: (script: string) => main('run_script', { goal: 'start before every worktree is written', plan: 'A swarm whose members have worktrees.', script }),
    member: (name: string) => state().swarms![0]!.members.find(member => member.name === name)!,
    started: (name: string) => fake.specs.filter(spec => spec.memberKey === name),
    worktrees() {
      const db = new Database(path + '.workspaces.sqlite', { readonly: true });
      try { return (db.prepare("SELECT data FROM workspace_records WHERE kind='workspace'").all() as Array<{ data: string }>).map(row => JSON.parse(row.data) as WorkspaceBinding); } finally { db.close(); }
    },
    stop: () => runtime.close(),
    resume: async () => { runtime = create(); await runtime.start(); },
  };
}

/** A swarm of one member with a worktree and three items to claim. */
const oneMember = `const ws = await createWorkspace({key:"w0"});
  for (const n of [0, 1, 2]) await enqueueWork({key:"item-" + n, title:"Item " + n, input:n});
  return await swarm("Claim and finish the queued work", {key:"crew", maxTurns:4, members:[{name:"w0", queue:"default", workspace: ws.id}]});`;

describe('a swarm whose worktrees are still being written', () => {
  it('separates managing a landing queue from submitting a worktree and explains a failed precheck on demand', async () => {
    const h = await harness();
    const checks = JSON.stringify([{ argv: [process.execPath, '-e', 'process.exit(0)'] }]);
    const precheck = JSON.stringify([{ argv: [process.execPath, '-e', 'process.exit(1)'] }]);
    await h.run(`await configureLanding({key:"land", checks:${checks}, precheck:${precheck}});
      const ws = await createWorkspace({key:"work"});
      await enqueueWork({key:"item", title:"Build", input:1});
      return await swarm("Build", {key:"crew",lead:{name:"lead"},members:[{name:"ql",leads:["default"]},{name:"dev",workspace:ws.id}]});`);
    await h.until(() => expect(h.specs).toHaveLength(3));
    for (const name of ['lead', 'ql']) {
      const prompt = h.started(name)[0]!.systemPrompt;
      expect(prompt).toContain('expedite_work(');
      expect(prompt).toContain('withdraw_work(');
      expect(prompt).not.toContain('submit_work(');
      expect(prompt).not.toContain('Landing branch:');
    }
    const dev = h.started('dev')[0]!;
    expect(dev.systemPrompt).toContain('submit_work({result?,waitSeconds?})');
    expect(dev.systemPrompt).not.toContain('If targetCommit fails by itself');
    const grant = await callWorkflow('claim_work', {}, dev.env);
    expect(grant).not.toHaveProperty('hint');
    const cwd = dev.workspace!.path;
    await writeFile(join(cwd, 'fix'), 'change\n');
    await git(cwd, 'add', 'fix');
    await git(cwd, '-c', 'user.name=Test', '-c', 'user.email=test@localhost', 'commit', '-m', 'item');
    const submit = () => callWorkflow('submit_work', { operationId: 'submit' }, dev.env);
    const report = await submit();
    expect(report).toMatchObject({ status: 'check_failed', hint: expect.stringContaining('If targetCommit fails by itself') });
    expect(await submit()).toEqual(report);
    expect(h.state().workQueue!.items[0]!.status).toBe('claimed');
  }, 30_000);

  it('starts with the members whose worktrees are ready and wakes each other member when its own is', async () => {
    const h = await harness();
    // The files of every worktree but the first to be written are held back.
    let first: string | undefined;
    h.held.hold((args, cwd) => writes(args, cwd) && cwd !== (first ??= cwd));
    await h.run(`const spaces = [];
      for (const n of [0, 1, 2]) spaces.push(await createWorkspace({key:"w" + n}));
      for (const n of [0, 1, 2]) await enqueueWork({key:"item-" + n, title:"Item " + n, input:n});
      return await swarm("Claim and finish the queued work", {key:"crew", maxTurns:4,
        members: spaces.map((space, n) => ({name:"w" + n, queue:"default", workspace: space.id}))});`);
    await h.until(() => expect(h.specs).toHaveLength(1));
    await h.settle();
    expect(h.specs.map(spec => spec.memberKey)).toEqual(['w0']);
    expect(h.specs[0]!.systemPrompt).toContain('Managed worktree:');
    expect(h.specs[0]!.systemPrompt).not.toContain('Landing code:');
    expect(h.state().swarms![0]).toMatchObject({ status: 'running' });
    expect(h.state().swarms![0]!.members.map(member => member.stopped)).toEqual([undefined, undefined, undefined]);
    // The work goes to who can do it: a member that has not been woken has claimed nothing.
    const grant = await callWorkflow('claim_work', { operationId: 'claim-1' }, h.specs[0]!.env) as { item: { key: string } };
    expect(grant.item.key).toMatch(/^item-/);
    expect(h.worktrees().map(ws => ws.status).sort()).toEqual(['preparing', 'preparing', 'ready']);

    await h.held.release();
    await h.until(() => expect(h.specs.map(spec => spec.memberKey).sort()).toEqual(['w0', 'w1', 'w2']));
    for (const spec of h.specs) expect(await exists(join(spec.workspace!.path, 'README'))).toBe(true);
    expect(new Set(h.specs.map(spec => spec.workspace!.path)).size).toBe(3);
    expect(h.worktrees().map(ws => ws.status)).toEqual(['ready', 'ready', 'ready']);
  }, 30_000);

  it('checks the full staffing change before creating or removing any worktree', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    const add = { add: ['spare'], like: 'w0', queue: 'other', workspace: true };
    await expect(h.main('staff_swarm', { ...add, under: 'w0' })).rejects.toThrow('under names the lead');
    expect(h.worktrees()).toHaveLength(1);
    expect(h.member('spare')).toBeUndefined();

    const added = await h.main<{ workspaces: Array<{ workspace: string }> }>('staff_swarm', add);
    const made = () => h.worktrees().find(ws => ws.id === added.workspaces[0]!.workspace)!;
    await h.until(() => expect(made().status).toBe('ready'));
    await h.main('staff_swarm', { retire: ['spare'] });
    const cleanup = { cleanup: ['spare'] };
    await expect(h.main('staff_swarm', { ...cleanup, revive: ['ghost'] })).rejects.toThrow('Unknown swarm member: ghost');
    expect(made().status).toBe('ready');
    expect(await exists(join(made().path, '.git'))).toBe(true);
    expect(h.member('spare').cleaned).toBeFalsy();
    const op = { ...cleanup, ...add, add: ['next'], maxTurns: 7, operationId: randomUUID() };
    const done = await h.main('staff_swarm', op);
    expect(done).toMatchObject({ cleaned: ['spare'], added: ['next'], maxTurns: 7 });
    expect(await h.main('staff_swarm', op)).toEqual(done);
    expect(h.worktrees()).toHaveLength(3);
    expect(made().status).toBe('removed');
    expect(h.member('spare').cleaned).toBe(true);
  }, 30_000);

  it('replaces a stale worktree while keeping the member identity, mailbox and queue', async () => {
    const h = await harness();
    await h.run(`const ws = await createWorkspace({key:"w0"});
      await enqueueWork({key:"seed", title:"Seed", input:1});
      return await swarm("Inspect the repository", {key:"crew",lead:{name:"lead"},
        members:[{name:"w0",queue:"default",workspace:ws.id}]});`);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    const worker = h.started('w0')[0]!;
    const grant = await callWorkflow('claim_work', { operationId: randomUUID() }, worker.env) as { claimId: string; generation: number };
    await callWorkflow('complete_work', { operationId: randomUUID(), claimId: grant.claimId, generation: grant.generation, result: 'inspected' }, worker.env);
    h.finish('w0');
    await h.until(() => expect(h.member('w0').taskId === undefined || h.state().tasks.find(task => task.taskId === h.member('w0').taskId)?.status === 'result_ready').toBe(true));
    const before = h.member('w0').workspace!;

    const changed = await h.main<{ replaced: string[]; workspaces: Array<{ name: string; workspace: string }> }>(
      'staff_swarm', { replace: ['w0'], workspace: true, brief: 'Use the fresh tree for a clean checkout.' },
    );
    const after = changed.workspaces[0]!.workspace;
    expect(changed.replaced).toEqual(['w0']);
    expect(after).not.toBe(before);
    expect(h.member('w0')).toMatchObject({ workspace: after, queue: 'default', sessions: 2, takeover: { workspaceChanged: true } });
    await h.until(() => expect(h.worktrees().find(ws => ws.id === after)?.status).toBe('ready'));
    const fresh = h.worktrees().find(ws => ws.id === after)!;
    expect(h.worktrees().find(ws => ws.id === before)?.status).toBe('ready');
    expect(await exists(join(fresh.path, 'README'))).toBe(true);
  }, 30_000);

  it('validates a lead request before allowing the host to allocate a worktree', async () => {
    const h = await harness();
    await h.run('const ws = await createWorkspace({key:"w0", wait:true});'
      + 'return await swarm("Plan", {key:"crew",lead:{name:"boss"},members:[{name:"w0",queue:"default",workspace:ws.id}]});');
    await h.until(() => expect(h.started('boss')).toHaveLength(1));
    const call = (input: Record<string, unknown>) => callWorkflow('staff_swarm',
      { operationId: randomUUID(), add: ['spare'], workspace: true, ...input }, h.started('boss')[0]!.env);
    await expect(call({ leads: 'other' })).rejects.toThrow('Only the main agent');
    expect(h.worktrees()).toHaveLength(1);
    expect(await call({ queue: 'other' })).toMatchObject({ added: ['spare'] });
    expect(h.worktrees()).toHaveLength(2);
  }, 30_000);

  it('keeps cleanup scoped to the members retired when the staffing request began', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    const add = { workspace: true, like: 'w0', queue: 'other' };
    await h.main('staff_swarm', { ...add, add: ['first', 'later'] });
    await h.until(() => expect(h.worktrees().filter(ws => ws.status === 'ready')).toHaveLength(3));
    await h.main('staff_swarm', { retire: ['first'] });
    const { started, resume } = h.holdWorkspace();
    const change = h.main('staff_swarm', { ...add, add: ['next'], cleanup: 'retired' });
    await started;
    try { await h.main('staff_swarm', { retire: ['later'] }); } finally { resume(); }
    expect(await change).toMatchObject({ cleaned: ['first'], added: ['next'] });
    expect(h.member('first').cleaned).toBe(true);
    expect(h.member('later').cleaned).toBeFalsy();
    const later = h.worktrees().find(ws => ws.id === h.member('later').workspace)!;
    expect(later.status).toBe('ready');
    expect(await exists(join(later.path, '.git'))).toBe(true);
  }, 30_000);

  it('keeps the original retired worktrees across a partial failure, restart and retry', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    await h.main('staff_swarm', { add: ['first', 'second', 'later'], workspace: true, like: 'w0', queue: 'other' });
    await h.until(() => expect(h.worktrees().filter(ws => ws.status === 'ready')).toHaveLength(4));
    await h.main('staff_swarm', { retire: ['first', 'second'] });
    const second = h.worktrees().find(ws => ws.id === h.member('second').workspace)!;
    const later = h.worktrees().find(ws => ws.id === h.member('later').workspace)!;
    h.held.fail(args => args.includes('unlock') && args.includes(second.path));
    const request = { operationId: randomUUID(), cleanup: 'retired', maxTurns: 9 };
    await expect(h.main('staff_swarm', request)).rejects.toThrow('Cannot unlock worktree');
    expect(h.member('first').cleaned).toBe(true);
    await h.main('staff_swarm', { retire: ['later'] });
    h.held.fail(() => false);
    await h.stop();
    await h.resume();
    await h.until(() => expect(h.started('w0')).toHaveLength(2));

    const result = await h.main('staff_swarm', request);
    expect(result).toMatchObject({ cleaned: ['second'], maxTurns: 9 });
    expect(await h.main('staff_swarm', request)).toEqual(result);
    expect(h.member('later').workspace).toBe(later.id);
    expect(await exists(join(later.path, '.git'))).toBe(true);
    expect(await h.main('staff_swarm', { cleanup: 'retired' })).toMatchObject({ cleaned: ['later'] });
  }, 30_000);

  it('binds even an empty lead cleanup before creation and scopes the ID to its caller', async () => {
    const h = await harness();
    await h.run('const ws = await createWorkspace({key:"w0", wait:true});'
      + 'return await swarm("Plan", {key:"crew",lead:{name:"boss"},members:[{name:"w0",queue:"default",workspace:ws.id}]});');
    await h.until(() => expect(h.started('boss')).toHaveLength(1));
    const operationId = randomUUID();
    const request = { operationId, cleanup: 'retired', add: ['next'], queue: 'other', workspace: true, like: 'w0' };
    const lead = () => callWorkflow('staff_swarm', request, h.started('boss')[0]!.env);
    const { started, resume } = h.holdWorkspace(new Error('creation refused'));
    const refused = expect(lead()).rejects.toThrow('creation refused');
    await started;
    resume();
    await refused;
    await expect(callWorkflow('staff_swarm', { ...request, add: ['other'] }, h.started('boss')[0]!.env))
      .rejects.toThrow('Mailbox operation ID conflict');
    await h.main('staff_swarm', { operationId, retire: ['w0'] });
    const reply = await lead();
    expect(reply).toMatchObject({ cleaned: [], added: ['next'] });
    expect(await lead()).toEqual(reply);
    expect(h.member('w0').workspace).toBeDefined();
    expect(h.worktrees().every(ws => ws.status !== 'removed')).toBe(true);
  }, 30_000);

  it('reserves the cleanup ID only after preflight and rejects a changed retry before Git runs', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    await h.main('staff_swarm', { add: ['spare'], workspace: true, like: 'w0', queue: 'other' });
    await h.until(() => expect(h.worktrees().filter(ws => ws.status === 'ready')).toHaveLength(2));
    await h.main('staff_swarm', { retire: ['spare'] });
    const request = { operationId: randomUUID(), cleanup: 'retired' };
    await expect(h.main('staff_swarm', { ...request, revive: ['ghost'] })).rejects.toThrow('Unknown swarm member');
    await expect(h.main('staff_swarm', { ...request, add: ['new'], workspace: { invalid: true } })).rejects.toThrow('workspace is true');
    h.held.fail(args => args.includes('unlock'));
    await expect(h.main('staff_swarm', request)).rejects.toThrow('Cannot unlock worktree');
    h.held.fail(() => false);
    await expect(h.main('staff_swarm', { ...request, cleanup: ['spare'] })).rejects.toThrow('operationId conflict');
    expect(h.member('spare').cleaned).toBeFalsy();
    expect(await h.main('staff_swarm', request)).toMatchObject({ cleaned: ['spare'] });
  }, 30_000);

  it('records each completed cleanup when a sibling fails, and retries only what is left', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    await h.main('staff_swarm', { add: ['first', 'second'], workspace: true, like: 'w0', queue: 'other' });
    await h.until(() => expect(h.worktrees().filter(ws => ws.status === 'ready')).toHaveLength(3));
    await h.main('staff_swarm', { retire: ['first', 'second'] });
    const first = h.worktrees().find(ws => ws.id === h.member('first').workspace)!;
    const second = h.worktrees().find(ws => ws.id === h.member('second').workspace)!;
    h.held.fail(args => args.includes('unlock') && args.includes(second.path));
    const request = { cleanup: ['first', 'second'], operationId: randomUUID(), maxTurns: 9 };
    await expect(h.main('staff_swarm', request)).rejects.toThrow('Cannot unlock worktree');
    await h.until(() => expect(h.worktrees().find(ws => ws.id === first.id)?.status).toBe('removed'));
    expect(h.member('first').cleaned).toBe(true);
    expect(h.member('second').workspace).toBe(second.id);
    expect(h.state().swarms![0]!.maxTurns).toBe(4);
    expect(await exists(first.path)).toBe(false);
    expect(await exists(join(second.path, '.git'))).toBe(true);

    h.held.fail(() => false);
    const result = await h.main('staff_swarm', request);
    expect(result).toMatchObject({ cleaned: ['second'], maxTurns: 9 });
    expect(await h.main('staff_swarm', request)).toEqual(result);
    expect(h.member('second').cleaned).toBe(true);
    expect(h.held.ran.filter(args => args.includes('remove') && args.includes(first.path))).toHaveLength(1);
  }, 30_000);

  it('honors a durable removal even if the host fails before acknowledging it', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    await h.main('staff_swarm', { add: ['gone'], like: 'w0', queue: 'other', workspace: true });
    await h.until(() => expect(h.worktrees().filter(ws => ws.status === 'ready')).toHaveLength(2));
    await h.main('staff_swarm', { retire: ['gone'] });
    const perform = WorkflowWorkspaces.prototype.perform;
    const host = vi.spyOn(WorkflowWorkspaces.prototype, 'perform').mockImplementationOnce(async function (this: WorkflowWorkspaces, ctx, input) {
      await perform.call(this, ctx, input);
      throw new Error('lost acknowledgement');
    });
    try {
      await expect(h.main('staff_swarm', { cleanup: ['gone'] })).rejects.toThrow('lost acknowledgement');
    } finally { host.mockRestore(); }
    expect(h.member('gone').cleaned).toBe(true);
    expect(await h.main('staff_swarm', { cleanup: ['gone'] })).toMatchObject({ cleaned: [] });
  }, 30_000);

  it('keeps a completed removal when a concurrent addition invalidates the final staffing change', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    await h.main('staff_swarm', { add: ['gone'], like: 'w0', queue: 'other', workspace: true });
    await h.until(() => expect(h.worktrees().filter(ws => ws.status === 'ready')).toHaveLength(2));
    await h.main('staff_swarm', { retire: ['gone'] });
    const { started, resume } = h.holdWorkspace();
    const change = expect(h.main('staff_swarm', { cleanup: ['gone'], add: ['next'], queue: 'other', maxTurns: 9 }))
      .rejects.toThrow('Member name is already used');
    await started;
    try { await h.main('staff_swarm', { add: ['next'], queue: 'other' }); } finally { resume(); }
    await change;
    expect(h.member('gone').cleaned).toBe(true);
    expect(h.state().swarms![0]!.maxTurns).toBe(4);
    expect(h.worktrees().filter(ws => ws.status === 'removed')).toHaveLength(1);
  }, 30_000);

  it('holds a failed member during cleanup and releases it if the host refuses removal', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    h.held.fail(args => args.includes('read-tree'));
    await h.main('staff_swarm', { add: ['failed'], like: 'w0', workspace: true });
    await h.until(() => expect(h.member('failed').stopped).toBe('failed'));
    h.held.fail(() => false);
    const { started, resume } = h.holdWorkspace(new Error('removal refused'));
    const removal = expect(h.main('staff_swarm', { cleanup: ['failed'] })).rejects.toThrow('removal refused');
    await started;
    try {
      for (const action of ['revive', 'replace', 'cleanup']) {
        await expect(h.main('staff_swarm', { [action]: ['failed'] })).rejects.toThrow('worktree is being cleaned');
      }
      await expect(h.main('staff_swarm', { cleanup: ['failed'], add: ['unused'], like: 'w0', workspace: true }))
        .rejects.toThrow('worktree is being cleaned');
      expect(h.worktrees()).toHaveLength(2);
      expect(h.member('failed').stopped).toBe('failed');
    } finally { resume(); }
    await removal;
    expect(h.member('failed').cleaned).toBeFalsy();
    await h.main('staff_swarm', { revive: ['failed'] });
    await h.until(() => expect(h.started('failed')).toHaveLength(1));
  }, 30_000);

  it('recovers a confirmed removal across a restart without touching other retired worktrees', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    await h.main('staff_swarm', { add: ['gone', 'kept'], workspace: true, like: 'w0', queue: 'other' });
    await h.until(() => expect(h.worktrees().filter(ws => ws.status === 'ready')).toHaveLength(3));
    await h.main('staff_swarm', { retire: ['gone', 'kept'] });
    const before = h.state();
    const gone = h.member('gone').workspace!;
    const kept = h.worktrees().find(ws => ws.id === h.member('kept').workspace)!;
    await h.stop();
    // The host persisted a removal, then the controller died before it could record the member event.
    const host = new WorkflowWorkspaces(join(h.dir, 'workflows.sqlite.workspaces.sqlite'), join(h.dir, 'worktrees'));
    try {
      await host.perform({ state: before, signal: new AbortController().signal },
        { kind: 'cleanup', key: `staff/cleanup/${before.swarms![0]!.id}/gone`, workspace: gone });
      expect(host.removed(before.root, before.workflowId, gone)).toBe(true);
      expect(host.removed(before.root, randomUUID(), gone)).toBe(false);
      expect(host.removed({ ...before.root, policyFingerprint: 'changed' }, before.workflowId, gone)).toBe(false);
      expect(host.removed(before.root, before.workflowId, randomUUID())).toBe(false);
    } finally { await host.close(); }
    await h.resume();
    await h.until(() => expect(h.started('w0')).toHaveLength(2));
    expect(h.member('gone').cleaned).toBe(true);
    expect(h.member('gone').workspace).toBeUndefined();
    expect(h.member('kept').workspace).toBe(kept.id);
    expect(await exists(join(kept.path, '.git'))).toBe(true);
    expect(await h.main('staff_swarm', { cleanup: ['gone'] })).toMatchObject({ cleaned: [] });
  }, 30_000);

  it('adds members at once and wakes each when its worktree is ready', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    h.held.hold(writes);
    const added = await h.main<{ added: string[]; workspaces: Array<{ name: string; workspace: string }> }>('staff_swarm', { add: ['w1', 'w2'], like: 'w0', workspace: true });
    expect(added).toMatchObject({ added: ['w1', 'w2'], workspaces: [{ name: 'w1' }, { name: 'w2' }] });
    expect(h.member('w1')).toMatchObject({ workspace: added.workspaces[0]!.workspace, queue: 'default' });
    await h.settle();
    expect(h.specs.map(spec => spec.memberKey)).toEqual(['w0']);
    expect(h.member('w1').stopped).toBeUndefined();
    await h.held.release();
    await h.until(() => expect(h.specs.map(spec => spec.memberKey).sort()).toEqual(['w0', 'w1', 'w2']));
    expect(h.started('w1')[0]!.workspace).toMatchObject({ id: added.workspaces[0]!.workspace });
  }, 30_000);

  it('stops a member whose worktree could not be written, and writes it again when the member is revived', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    let full = true;
    h.held.fail(args => full && args.includes('read-tree'));
    await h.main('staff_swarm', { add: ['w1'], like: 'w0', workspace: true });
    await h.until(() => expect(h.member('w1')).toMatchObject({ stopped: 'failed', detail: expect.stringMatching(/^its worktree could not be prepared: Git read-tree failed: no space left on device/) }));
    await h.settle();
    expect(h.started('w1')).toHaveLength(0);
    // The swarm goes on with the member it has.
    expect(h.state().swarms![0]).toMatchObject({ status: 'running' });
    full = false;
    await h.main('staff_swarm', { revive: ['w1'] });
    await h.until(() => expect(h.started('w1')).toHaveLength(1));
    expect(await exists(join(h.started('w1')[0]!.workspace!.path, 'README'))).toBe(true);
  }, 30_000);

  it('removes what was made of a worktree when its member is given up before it is ready', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    h.held.hold(writes);
    const added = await h.main<{ workspaces: Array<{ workspace: string }> }>('staff_swarm', { add: ['w1'], like: 'w0', workspace: true });
    const made = () => h.worktrees().find(ws => ws.id === added.workspaces[0]!.workspace)!;
    await h.until(async () => expect(await exists(join(made().path, '.git'))).toBe(true));
    await h.main('staff_swarm', { retire: ['w1'] });
    expect(await h.main('staff_swarm', { cleanup: ['w1'] })).toMatchObject({ cleaned: ['w1'] });
    expect(made().status).toBe('removed');
    expect(await exists(made().path)).toBe(false);
    await h.held.release();
    await h.settle();
    expect(h.started('w1')).toHaveLength(0);
  }, 30_000);

  it('writes the worktree of a waiting member after a restart, and stops writing it when the workflow is cancelled', async () => {
    const h = await harness();
    await h.run(oneMember);
    await h.until(() => expect(h.started('w0')).toHaveLength(1));
    h.held.hold(writes);
    const added = await h.main<{ workspaces: Array<{ workspace: string }> }>('staff_swarm', { add: ['w1', 'w2'], like: 'w0', workspace: true });
    const made = (index: number) => h.worktrees().find(ws => ws.id === added.workspaces[index]!.workspace)!;
    await h.until(async () => expect(await exists(join(made(0).path, '.git'))).toBe(true));
    await h.stop();
    expect(made(0).status).toBe('preparing');
    // Held again after the restart: only the first of the two is let through.
    h.held.hold((args, cwd) => writes(args, cwd) && cwd !== made(0).path);
    await h.resume();
    await h.until(() => expect(h.started('w1')).toHaveLength(1));
    expect(made(0).status).toBe('ready');
    expect(made(1).status).toBe('preparing');
    expect(h.started('w2')).toHaveLength(0);

    await h.main('cancel_workflow', { workflowId: h.state().workflowId, expectedStateVersion: h.state().stateVersion });
    await h.settle();
    await h.held.release();
    await new Promise(done => setTimeout(done, 300));
    expect(made(1).status).toBe('preparing');
    expect(await exists(join(made(1).path, 'README'))).toBe(false);
  }, 30_000);

  it('makes a script turn in a worktree that is still being prepared wait for it', async () => {
    const h = await harness(); h.held.hold(writes);
    await h.run('const ws = await createWorkspace({key:"w"}); return await agent("work", {key:"turn", workspace: ws.id});');
    await h.until(() => expect(h.worktrees()).toHaveLength(1));
    await h.settle();
    expect(h.specs).toHaveLength(0);
    expect(h.state().tasks).toHaveLength(0);
    await h.held.release();
    await h.until(() => expect(h.specs).toHaveLength(1));
    expect(await exists(join(h.specs[0]!.workspace!.path, 'README'))).toBe(true);
  }, 30_000);

  it.each([
    ['the member that has work', 'w3', `await enqueueWork({key:"item", title:"Item", input:1, assignee:"w3"});
      return await swarm("Claim and finish the queued work", {key:"crew", maxTurns:4, members: spaces.map((space, n) => ({name:"w" + n, queue:"default", workspace: space.id}))});`],
    ['the lead, who plans before anyone has work', 'w3', `return await swarm("Plan the work and hand it out", {key:"crew", maxTurns:4, lead:{name:"w3", workspace: spaces[3].id},
        members: spaces.slice(0, 3).map((space, n) => ({name:"w" + n, workspace: space.id}))});`],
  ])('gives the next worktree to %s, ahead of the members with nothing to do yet', async (_who, wanted, rest) => {
    const h = await harness();
    // A repository's worktrees are registered one at a time: while the first registration is held, the others wait their turn.
    const adds = () => h.held.ran.filter(args => args.includes('worktree') && args.includes('add'));
    let held: readonly string[] | undefined;
    h.held.hold(args => args.includes('worktree') && args.includes('add') && (held ??= args) === args);
    await h.run(`const spaces = [];
      for (const n of [0, 1, 2, 3]) spaces.push(await createWorkspace({key:"w" + n}));
      ${rest}`);
    await h.until(() => expect(h.state().swarms?.[0]?.members).toHaveLength(4));
    await h.settle();
    expect(adds()).toHaveLength(1);
    await h.held.release();
    await h.until(() => expect(h.started(wanted)).toHaveLength(1));
    await h.until(() => expect(adds()).toHaveLength(4));
    const made = h.worktrees();
    // The second to be registered is the last that was asked for: the one with something to do.
    expect(made.find(ws => adds()[1]!.includes(ws.path))!.id).toBe(h.member(wanted).workspace);
  }, 30_000);

  it('answers a script before the files are written, unless the script asks to wait for them', async () => {
    const h = await harness(); h.held.hold(writes);
    // What each creation answered is in the key of the item the script enqueues after it; the turn keeps the script running.
    await h.run(`const quick = await createWorkspace({key:"quick"});
      await enqueueWork({key:"quick-" + quick.status, title:"Quick", input:1});
      const waited = await createWorkspace({key:"waited", wait:true});
      await enqueueWork({key:"waited-" + waited.status, title:"Waited", input:2});
      return await agent("hold", {key:"hold"});`);
    const items = () => (h.state().workQueue?.items ?? []).map(item => item.key);
    await h.until(() => expect(items()).toEqual(['quick-preparing']));
    await h.settle();
    expect(items()).toEqual(['quick-preparing']);
    await h.held.release();
    await h.until(() => expect(items()).toEqual(['quick-preparing', 'waited-ready']));
  }, 30_000);
});
