import { mkdir, realpath } from 'node:fs/promises';
import { join, parse } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  createConversationRuntime,
  type ConversationRuntime,
  type ConversationRuntimeOptions,
} from '../../../src/runtime/conversation';
import { RunRejected } from '../../../src/runtime/errors';
import { ProcessPool } from '../../../src/runtime/process-pool';
import type { RunOutputPlugin } from '../../../src/runtime/run-output';
import type { AgentEvent } from '../../../src/agent/types';
import type { RunProfileConfig } from '../../../src/config/profile-schema';
import { FakeAgentAdapter } from '../../helpers/fake-agent';
import { createTmpProfile } from '../../helpers/tmp-profile';
import { FixedExecutionController } from '../../helpers/fixed-execution';

// A host embedding conversations never initializes the Lark SDK.
vi.mock('@larksuite/channel', () => { throw new Error('Host conversations imported the Lark SDK'); });

const cleanups: (() => Promise<void>)[] = [];
afterEach(async () => { for (const cleanup of cleanups.splice(0).reverse()) await cleanup(); });

function config(workspace: string): RunProfileConfig {
  return {
    agentKind: 'claude', preferences: { maxConcurrentRuns: 1 },
    workspaces: { default: workspace }, permissions: { defaultAccess: 'read-only', maxAccess: 'workspace' },
    access: { allowedUsers: [], allowedChats: [], admins: [], requireMentionInGroup: false },
    attachments: { maxCount: 0, maxBytes: 0, maxFileBytes: 0, imageMaxBytes: 0, cacheTtlMs: 0, cacheMaxBytes: 0 },
  };
}
const alice = { actorId: 'host', conversationId: 'alice' };
const bob = { actorId: 'host', conversationId: 'bob' };
const answered = (sessionId: string): AgentEvent[] => [
  { type: 'system', sessionId }, { type: 'final_text', content: 'ok' }, { type: 'done', terminationReason: 'normal' },
];
const drain: RunOutputPlugin = { id: 'drain', async render(context) { for await (const _event of context.events) { /* consume */ } } };

async function harness(extra: Partial<ConversationRuntimeOptions> = {}, events: AgentEvent[][] = []) {
  const tmp = await createTmpProfile('bridge-conversation-host-'); cleanups.push(tmp.cleanup);
  const agent = new FakeAgentAdapter({ id: 'claude', events });
  const base = config(tmp.workspace);
  const options: ConversationRuntimeOptions = { execution: new FixedExecutionController(agent, base), config: base,
    namespace: 'assistant', channelId: 'dashboard', stateDir: tmp.profile, authorize: async () => true, ...extra };
  const runtime = await createConversationRuntime(options); cleanups.push(() => runtime.close());
  return { tmp, agent, runtime, base };
}
async function run(runtime: ConversationRuntime, who = alice) {
  const result = await runtime.start({ ...who, prompt: 'hello' }, drain);
  if (!result.ok) throw new Error(result.rejectReason.code);
  await result.done; await result.execution.result;
}

describe('host-owned conversations', () => {
  async function wakeHarness() {
    const h = await harness({ workflows: true }, [answered('root'), answered('root')]);
    await run(h.runtime);
    const host = h.runtime['workflows']!;
    const workflows = host.current!;
    const scopeId = h.runtime.scopeKey(alice);
    const state = () => workflows.kernel.state(scopeId)!;
    const start = () => workflows.kernel.call({ kind: 'main', scopeId, allowStart: true }, 'run_script', {
      operationId: 'start', goal: 'Wake on completion', plan: 'Return a result.', script: 'return 42;',
    });
    let now = Date.now();
    vi.spyOn(Date, 'now').mockImplementation(() => now);
    const tick = async (ms: number) => {
      now += ms;
      await workflows.tick();
      await host['deps'].turns.settled();
    };
    cleanups.push(async () => { vi.restoreAllMocks(); });
    const originalDispatch = host['deps'].frontend.dispatch;
    const dispatch = vi.spyOn(host['deps'].frontend, 'dispatch');
    const prepare = vi.spyOn(h.agent, 'prepareRun');
    const raise = async () => {
      await start();
      await vi.waitFor(() => expect(dispatch).toHaveBeenCalledOnce());
      await host['deps'].turns.settled();
      expect(state().events).toHaveLength(1);
    };
    return { ...h, workflows, scopeId, state, tick, raise, dispatch, originalDispatch, prepare };
  }

  it('retries a rejected workflow wake after backoff without another notice', async () => {
    const h = await wakeHarness();
    h.prepare.mockRejectedValueOnce(new RunRejected('pool-full', 'full'));
    await h.raise();
    expect(h.state().events[0]).toMatchObject({ notified: false, acknowledged: false });
    await h.tick(999);
    expect(h.dispatch).toHaveBeenCalledOnce();
    await h.tick(1);
    expect(h.dispatch).toHaveBeenCalledTimes(2);
    expect(h.agent.runOptions).toHaveLength(2);
    expect(h.agent.runOptions[1]!.prompt).toContain(h.state().events[0]!.id);
    expect(h.state().events[0]!.notified).toBe(true);
  });

  it('bounds failed attempts for the same workflow notice and leaves it available in status', async () => {
    const h = await wakeHarness();
    h.prepare.mockRejectedValue(new Error('preparation failed'));
    await h.raise();
    await h.tick(1_000);
    await h.tick(4_999);
    expect(h.dispatch).toHaveBeenCalledTimes(2);
    await h.tick(1);
    await h.tick(60_000);
    expect(h.dispatch).toHaveBeenCalledTimes(3);
    expect(h.state().events[0]).toMatchObject({ notified: false, acknowledged: false });
    expect(h.agent.runOptions).toHaveLength(1);
    h.prepare.mockRestore();
    await h.workflows.kernel.call({ kind: 'main', scopeId: h.scopeId }, 'replay_script', {
      operationId: 'replay', workflowId: h.state().workflowId, expectedStateVersion: h.state().stateVersion,
    });
    await vi.waitFor(() => expect(h.dispatch).toHaveBeenCalledTimes(4));
    await h.tick(0);
    expect(h.agent.runOptions).toHaveLength(2);
  });

  it('does not undo an explicit cancellation during workflow wake preparation', async () => {
    const h = await wakeHarness();
    h.prepare.mockImplementationOnce(async () => {
      h.runtime['workflows']!['deps'].turns.cancel(h.scopeId);
      throw new RunRejected('run-cancelled', 'stopped');
    });
    await h.raise();
    await h.tick(60_000);
    expect(h.dispatch).toHaveBeenCalledOnce();
    expect(h.agent.runOptions).toHaveLength(1);
    expect(h.state().events[0]).toMatchObject({ notified: false, acknowledged: false });
  });

  it.each(['uncertain', 'accepted', 'registration failed'])('does not repeat a possibly submitted workflow wake (%s)', async receipt => {
    const h = await wakeHarness();
    if (receipt === 'uncertain') {
      const start = h.agent.run.bind(h.agent);
      vi.spyOn(h.agent, 'run').mockImplementationOnce(options => { start(options); throw new Error('start receipt timeout'); });
    } else if (receipt === 'registration failed') {
      // The executor also reports a RunRejected when registration fails *after* starting the agent.
      vi.spyOn(h.runtime['active'], 'register').mockImplementationOnce(() => { throw new Error('late conflict'); });
    } else {
      h.dispatch.mockImplementationOnce(async (...args) => { await h.originalDispatch(...args); throw new Error('render timeout'); });
    }
    await h.raise();
    await h.tick(60_000);
    expect(h.dispatch).toHaveBeenCalledOnce();
    expect(h.agent.runOptions).toHaveLength(2);
    expect(h.state().events[0]).toMatchObject({ notified: true, acknowledged: false,
      notificationReceipt: receipt === 'accepted' ? 'accepted' : 'unknown' });
  });

  it('cancels only the requested conversation while it waits for a pool slot', async () => {
    const h = await harness({}, [answered('previous'), answered('other')]);
    await run(h.runtime, alice);
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const prepare = h.agent.prepareRun.bind(h.agent);
    const held = vi.spyOn(h.agent, 'prepareRun').mockImplementationOnce(async options => {
      await gate;
      return prepare(options);
    });
    const other = run(h.runtime, bob);
    let pool!: ProcessPool;
    const original = ProcessPool.prototype.acquire;
    const acquire = vi.spyOn(ProcessPool.prototype, 'acquire').mockImplementation(function (this: ProcessPool, ...args) {
      pool = this;
      return original.apply(this, args);
    });
    try {
      await vi.waitFor(() => expect(held).toHaveBeenCalledOnce());
      const waiting = h.runtime.submit({ ...alice, prompt: 'queued' });
      await vi.waitFor(() => expect(pool.snapshot().waiting).toBe(1));
      const id = (await h.runtime.status(alice)).activeRunId;
      expect(id).toBeTruthy();
      expect(await h.runtime.stop(bob, id!)).toBe(false);
      await expect(h.runtime.reset(alice)).rejects.toThrow('cannot reset');
      await expect(h.runtime.setAgentKind(alice, 'claude')).rejects.toThrow('run is active');
      await expect(h.runtime.setWorkingDirectory(alice, undefined)).rejects.toThrow('run is active');
      await expect(h.runtime.resume(alice, 'previous')).rejects.toThrow('run is active');
      await expect(h.runtime.submit({ ...alice, prompt: 'overlap' })).resolves.toMatchObject({
        ok: false, rejectReason: { code: 'run-already-active' },
      });
      expect(await h.runtime.stop(alice, id!)).toBe(true);
      await expect(waiting).resolves.toMatchObject({ ok: false, rejectReason: { code: 'run-cancelled' } });
      expect(pool.snapshot().waiting).toBe(0);
      expect(await h.runtime.reset(alice)).toBe(true);
    } finally {
      acquire.mockRestore();
      release();
      await other;
    }
    await run(h.runtime, alice);
    expect(h.agent.runOptions.map(o => o.sessionId)).toEqual([undefined, undefined, undefined]);
  });

  it('keeps a new turn out while its Web conversation is being removed', async () => {
    const h = await harness({}, [answered('previous'), answered('fresh')]);
    await run(h.runtime);
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const remove = vi.fn(async () => { await gate; return true; });
    const deletion = h.runtime.deleteConversation(alice, remove);
    try {
      await vi.waitFor(() => expect(remove).toHaveBeenCalledOnce());
      await expect(h.runtime.submit({ ...alice, prompt: 'overlap' })).resolves.toMatchObject({
        ok: false, rejectReason: { code: 'run-already-active' },
      });
    } finally {
      release();
      await deletion;
    }
    await run(h.runtime);
    expect(h.agent.runOptions[1]?.sessionId).toBeUndefined();
  });

  it('resolves run settings for each conversation', async () => {
    const tmp = await createTmpProfile('bridge-conversation-settings-'); cleanups.push(tmp.cleanup);
    const first = join(tmp.root, 'first'), second = join(tmp.root, 'second');
    await Promise.all([mkdir(first), mkdir(second)]);
    const configForAgent = vi.fn((kind: RunProfileConfig['agentKind'], who: { conversationId: string }): RunProfileConfig =>
      ({ ...config(who.conversationId === 'alice' ? first : second), agentKind: kind }));
    const h = await harness({ configForAgent });
    await run(h.runtime, alice);
    await run(h.runtime, bob);
    expect(configForAgent).toHaveBeenCalledWith('claude', alice);
    expect(h.agent.runOptions.map(options => options.cwd)).toEqual([await realpath(first), await realpath(second)]);
  });

  it('selects a validated working directory per conversation and returns to the default', async () => {
    const h = await harness();
    const selected = join(h.tmp.root, 'worktree');
    await mkdir(selected);
    expect(await h.runtime.setWorkingDirectory(alice, selected)).toBe(await realpath(selected));
    expect(await h.runtime.workingDirectory(alice)).toBe(await realpath(selected));
    await run(h.runtime, alice);
    await run(h.runtime, bob);
    await expect(h.runtime.setWorkingDirectory(alice, parse(h.tmp.root).root)).rejects.toThrow();
    expect(await h.runtime.setWorkingDirectory(alice, undefined)).toBeUndefined();
    await run(h.runtime, alice);
    const workspace = await realpath(h.tmp.workspace);
    expect(h.agent.runOptions.map(options => options.cwd)).toEqual([await realpath(selected), workspace, workspace]);
  });

  it('lists native sessions of the same engine, directory and policy, and resumes only a listed one', async () => {
    const claude = vi.fn(async () => [{ sessionId: 'earlier', mtime: 1, preview: 'earlier work', lineCount: 3 }]);
    const h = await harness({ history: { claude } }, [answered('first'), answered('earlier')]);
    await run(h.runtime, alice);
    const listed = await h.runtime.nativeSessions(alice);
    expect(listed).toMatchObject({ agentKind: 'claude', cwd: await realpath(h.tmp.workspace), current: 'first' });
    expect(listed.candidates.map(item => [item.id, item.current])).toEqual([['first', true], ['earlier', false]]);
    expect(claude).toHaveBeenCalledWith(await realpath(h.tmp.workspace), 10, undefined);
    expect((await h.runtime.nativeSessions(bob)).current).toBeUndefined();
    expect(await h.runtime.resume(alice, 'never-listed')).toBe(false);
    expect(await h.runtime.resume(alice, 'earlier')).toBe(true);
    await run(h.runtime, alice);
    expect(h.agent.runOptions[1]?.sessionId).toBe('earlier');
  });

  it('asks blocking questions only when the host opts in, and answers nothing without that run', async () => {
    const h = await harness({ userQuestions: true }, [answered('first')]);
    await run(h.runtime, alice);
    expect(h.agent.runOptions[0]?.userQuestions).toBe(true);
    expect(await h.runtime.answerQuestion(alice, 'ended-run', 'question', { answers: [['yes']] })).toBe('inactive');
    const plain = await harness({}, [answered('second')]);
    await run(plain.runtime, alice);
    expect(plain.agent.runOptions[0]?.userQuestions).toBeUndefined();
  });
});
