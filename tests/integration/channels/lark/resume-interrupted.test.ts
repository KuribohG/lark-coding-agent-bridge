import { preparedRun } from '../../../../src/agent/prepared-run';
import type { CardActionEvent, NormalizedMessage } from '@larksuite/channel';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { AgentAdapter, AgentEvent, AgentInput, AgentInputReceipt, AgentRunOptions } from '../../../../src/agent/types';
import type { Controls } from '../../../../src/commands';
import { createDefaultProfileConfig, type RootConfig } from '../../../../src/config/profile-schema';
import { runtimeProfileConfig } from '../../../../src/config/profile-store';
import * as atomic from '../../../../src/platform/atomic-write';
import { SessionCatalog } from '../../../../src/session/catalog';
import { SessionStore } from '../../../../src/session/store';
import { WorkspaceStore } from '../../../../src/workspace/store';
import { MAX_RESUME_ATTEMPTS } from '../../../../src/runtime/interrupted-turns';
import { createFakeChannel } from '../../../helpers/fake-channel';
import { createTmpProfile, type TmpProfile } from '../../../helpers/tmp-profile';

const sdk = vi.hoisted(() => ({ channel: undefined as unknown }));
vi.mock('@larksuite/channel', async (original) => ({
  ...await original<typeof import('@larksuite/channel')>(), createLarkChannel: () => sdk.channel,
}));
// Hosts live only as long as a test says so; nothing here spawns a real run host.
const hosts = vi.hoisted(() => ({ live: new Set<string>(), removed: [] as string[], terminated: [] as string[] }));
vi.mock('../../../../src/agent/run-host', async (original) => ({
  ...await original<typeof import('../../../../src/agent/run-host')>(),
  runHostsSupported: () => true,
  probeRunHost: async (key: string) => hosts.live.has(key) ? 'running' : 'missing',
  runHostAgent: (key: string) => hosts.live.has(key) ? 'codex' : undefined,
  terminateRunHost: async (key: string) => { hosts.terminated.push(key); hosts.live.delete(key); return true; },
  removeRunHost: (key: string) => { hosts.removed.push(key); },
  sweepRunHosts: async () => {},
}));
// The keepalive's timer and network probe stay out of these tests; a test calls what it would do about a stuck socket.
const keepalive = vi.hoisted(() => ({ recover: undefined as (() => Promise<void>) | undefined }));
vi.mock('../../../../src/channels/lark/keepalive', async (original) => ({
  ...await original<typeof import('../../../../src/channels/lark/keepalive')>(),
  startKeepalive: (deps: { forceReconnect: () => Promise<void> }) => { keepalive.recover = deps.forceReconnect; return { stop() {} }; },
}));
import { startChannel } from '../../../../src/channels/lark';
import { STREAMED_EXECUTION } from '../../../helpers/fake-agent';
import { FixedExecutionController } from '../../../helpers/fixed-execution';

const cleanup: Array<() => Promise<void>> = [];
afterEach(async () => {
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
  for (const fn of cleanup.splice(0).reverse()) await fn();
  hosts.live.clear();
  hosts.removed.length = 0;
  hosts.terminated.length = 0;
});

const RESUME_NOTE = '自动续跑（第 1 次）';

describe('turns cut off by a bridge shutdown', () => {
  it('retires the pending copy of an interrupted batch before replaying it ahead of new input', async () => {
    const h = await harness();
    const saved = h.input('原任务');
    const followup = h.input('已接收的补充');
    const later = h.input('独立的排队消息');
    const path = join(h.stateDir, 'pending-queue.json');
    await writeFile(path, JSON.stringify([{ scope: h.scope, queuedAt: 1, messages: [saved, followup, later] }]));
    await writeFile(join(h.stateDir, 'interrupted-turns.json'), JSON.stringify({ version: 1, turns: [{
      scope: h.scope, messages: [saved, followup], startedAt: Date.now(), attempts: 0,
    }] }));
    const bridge = await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), { timeout: 10_000 });
    expect(h.agent.options[0]?.prompt).toContain(saved.content);
    expect(h.agent.options[0]?.prompt).toContain(followup.content);
    expect(JSON.parse(await readFile(path, 'utf8'))[0].messages).toEqual([later]);
    h.agent.finish(0);
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2), { timeout: 10_000 });
    expect(h.agent.options[1]?.prompt).toContain(later.content);
    expect(h.agent.options[1]?.prompt).not.toContain(saved.content);
    expect(h.agent.options[1]?.prompt).not.toContain(followup.content);
    expect(JSON.parse(await readFile(path, 'utf8'))).toEqual([]);
    h.agent.finish(1);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
    await bridge.stop();
    expect(h.agent.options).toHaveLength(2);
  });

  it.each(['live', 'pending restart', 'interrupted restart'])(
    'keeps the intake order and reply anchor when equal timestamps resolve in reverse (%s)', async mode => {
      const h = await harness();
      const first = await h.start();
      h.controls.channel!.pausePendingInput();
      first.channel.rawThreadIds.set('om_z', 'topic');
      let release!: () => void;
      const gate = new Promise<void>(resolve => { release = resolve; });
      vi.spyOn(first.channel, 'getChatMode').mockImplementationOnce(async () => { await gate; return 'topic'; });
      const slow = first.receive({ ...h.input('first-input', 'om_z'), threadId: undefined, createTime: 42 });
      try {
        await first.receive({ ...h.input('second-input', 'om_a'), createTime: 42 });
      } finally {
        release();
        await slow;
      }
      let current = first;
      if (mode === 'pending restart') {
        await first.stop();
        current = await h.start();
      } else {
        h.controls.channel!.resumePendingInput();
      }
      const wait = { timeout: 3500 };
      await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), wait);
      if (mode === 'interrupted restart') {
        await first.stop();
        current = await h.start();
        await vi.waitFor(() => expect(h.agent.options).toHaveLength(2), wait);
        expect(current.channel.sent.find(item => JSON.stringify(item.content).includes(RESUME_NOTE))?.options)
          .toMatchObject({ replyTo: 'om_a', replyInThread: true });
      }
      const prompt = h.agent.options.at(-1)!.prompt;
      expect(prompt).toMatch(/first-input[\s\S]*second-input/);
      h.agent.finish(h.agent.options.length - 1);
      await vi.waitFor(async () => expect(await h.journal()).toEqual([]), wait);
      expect(current.channel.sent.at(-1)?.options).toMatchObject({ replyTo: 'om_a', replyInThread: true });
    },
  );

  it('resumes above the stored sequence and keeps legacy ties stable behind earlier timestamps', async () => {
    const h = await harness();
    await mkdir(h.stateDir, { recursive: true });
    const messages = [
      { ...h.input('legacy-first'), createTime: 42 },
      { ...h.input('legacy-next'), createTime: 42 },
      { ...h.input('stored'), createTime: 42, arrivalSequence: 1000000 },
      { ...h.input('earlier'), createTime: 41, arrivalSequence: 1000001 },
    ];
    await writeFile(join(h.stateDir, 'pending-queue.json'), JSON.stringify([{
      scope: h.scope, messages, queuedAt: Date.now(),
    }]));
    const bridge = await h.start();
    h.controls.channel!.pausePendingInput();
    await bridge.receive({ ...h.input('new-input'), createTime: 42 });
    h.controls.channel!.resumePendingInput();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), { timeout: 3500 });
    expect(h.agent.options[0]!.prompt).toMatch(/earlier.*legacy-first.*legacy-next.*stored.*new-input/);
    h.agent.finish(0);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
    expect(bridge.channel.sent.at(-1)?.options).toMatchObject({ replyTo: 'm-new-input' });
  });

  it('replays the interrupted input once on the next start and forgets it after completion', async () => {
    const h = await harness();
    const first = await h.start();
    await first.message('整理发布记录');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    await first.stop();
    expect(await h.journal()).toEqual([expect.objectContaining({ scope: h.scope, attempts: 0 })]);

    const second = await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]?.prompt).toContain('整理发布记录');
    expect(h.agent.options[1]?.prompt).toContain('现已重启并自动续跑（第 1 次）');
    expect(JSON.stringify(second.channel.sent)).toContain(RESUME_NOTE);
    expect(await h.journal()).toEqual([expect.objectContaining({ scope: h.scope, attempts: 1 })]);
    h.agent.finish(1);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
    await second.stop();

    await h.start();
    await new Promise(resolve => setTimeout(resolve, 50));
    expect(h.agent.options).toHaveLength(2);
  });

  it('keeps input received during a failed /reconnect --wait', async () => {
    const h = await harness();
    const first = await h.start();
    h.controls.restart = async () => {
      await first.message('received while restarting');
      throw new Error('connection failed');
    };
    await first.message('/reconnect --wait');
    expect(JSON.stringify(first.channel.sent)).toContain('重连失败');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), { timeout: 5000 });
    expect(h.agent.options[0]?.prompt).toContain('received while restarting');
    h.agent.finish(0);
  });

  it('waits for late intake and its final pending write even when SDK disconnect does not', async () => {
    const h = await harness();
    const first = await h.start();
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const lookup = vi.spyOn(first.channel, 'getChatMode').mockImplementation(async () => {
      await gate;
      return 'group';
    });
    const receiving = first.receive({ ...h.input('admitted'), threadId: undefined });
    await vi.waitFor(() => expect(lookup).toHaveBeenCalled());
    const stopping = first.stop();
    await vi.waitFor(() => expect(first.channel.disconnect).toHaveBeenCalled());
    release();
    await Promise.all([stopping, receiving]);
    const path = join(h.stateDir, 'pending-queue.json');
    expect(JSON.parse(await readFile(path, 'utf8'))[0].messages).toMatchObject([{ content: 'admitted' }]);
    await first.message('after close');
    await h.controls.channel!.flushPendingInput();
    expect(await readFile(path, 'utf8')).not.toContain('after close');
  });

  it.each(['/stop', '/new'])('applies %s to both queues before the replacement starts up', async command => {
    const h = await harness();
    const first = await h.start();
    const controls = h.controls.channel!;
    controls.pausePendingInput();
    await first.message('old side');
    h.controls = h.freshControls();
    const next = await h.start({ restorePending: false, onConnect: async receive => {
      await receive(h.input('replacement side'));
      await first.message(command);
      if (command === '/stop') expect(JSON.stringify(first.channel.sent)).toContain('重连期间另取消了 1 条');
      await receive(h.input('sent later'));
    } });
    await controls.detachPendingInput();
    await first.stop();
    await h.controls.channel!.reloadPendingInput();
    await h.controls.channel!.resumePendingInput();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), { timeout: 5000 });
    expect(h.agent.options[0]?.prompt).toContain('sent later');
    expect(h.agent.options[0]?.prompt).not.toMatch(/old side|replacement side/);
    h.agent.finish(0);
    await next.stop();
  });

  it.each(['before', 'after'])('deduplicates a supplement arriving %s journal retirement on the replacement', async order => {
    const h = await harness();
    const first = await h.start();
    await first.message('current run');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), { timeout: 5000 });
    const controls = h.controls.channel!;
    controls.pausePendingInput();
    h.controls = h.freshControls();
    const next = await h.start({ restorePending: false, onConnect: async receive => {
      if (order === 'before') await receive(h.input('native supplement'));
      await first.message('native supplement');
      expect(h.agent.sendInput).toHaveBeenCalledOnce();
      h.agent.finish(0);
      await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
      if (order === 'after') await receive(h.input('native supplement'));
      await receive(h.input('independent'));
    } });
    await controls.detachPendingInput();
    await first.stop();
    await h.controls.channel!.reloadPendingInput();
    h.controls.channel!.resumePendingInput();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2), { timeout: 5000 });
    expect(h.agent.options[1]?.prompt).toContain('independent');
    expect(h.agent.options[1]?.prompt).not.toContain('native supplement');
    h.agent.finish(1);
    await next.stop();
  });

  it('returns replacement input when retiring through the channel controls fails', async () => {
    const h = await harness();
    const old = await h.start();
    const controls = h.controls.channel!;
    controls.pausePendingInput();
    h.controls = h.freshControls();
    const next = await h.start({ restorePending: false });
    await next.message('replacement input');
    await old.message('previous input');
    const path = join(h.stateDir, 'pending-queue.json');
    const write = atomic.writeFileAtomic;
    let injected = false;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (file, data, options) => {
      if (!injected && file === path) {
        injected = true;
        throw Object.assign(new Error('retirement failed'), { code: 'EIO' });
      }
      return write(file, data, options);
    });
    await expect(controls.detachPendingInput()).rejects.toThrow('retirement failed');
    await next.stop();
    expect(JSON.parse(await readFile(path, 'utf8'))[0].messages.map((m: NormalizedMessage) => m.content))
      .toEqual(['previous input', 'replacement input']);
    controls.resumePendingInput();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), { timeout: 5000 });
    expect(h.agent.options[0]?.prompt).toContain('previous input');
    expect(h.agent.options[0]?.prompt).toContain('replacement input');
    h.agent.finish(0);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
  });

  it('does not reintroduce input the previous writer retired while the replacement connected', async () => {
    const h = await harness();
    const path = join(h.stateDir, 'pending-queue.json');
    await writeFile(path, JSON.stringify([{ scope: h.scope, queuedAt: 1, messages: [h.input('old')] }]));
    const next = await h.start({ restorePending: false });
    await next.message('new');
    // The old writer completed its handoff and retired the turn before takeover.
    await writeFile(path, '[]');
    await h.controls.channel!.reloadPendingInput();
    expect(JSON.parse(await readFile(path, 'utf8'))[0].messages.map((msg: NormalizedMessage) => msg.content)).toEqual(['new']);
    h.controls.channel!.resumePendingInput();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), { timeout: 10_000 });
    expect(h.agent.options[0]?.prompt).toContain('new');
    h.agent.finish(0);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
  });

  it('hands interrupted turns to the replacement channel of an in-process restart', async () => {
    const h = await harness();
    const first = await h.start();
    await first.message('跨重连的任务');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), { timeout: 10_000 });
    h.controls = h.freshControls();
    const next = await h.start({ restorePending: false });
    await first.stop();
    expect(h.agent.options).toHaveLength(1);
    await h.controls.channel?.reloadPendingInput();
    h.controls.channel?.resumePendingInput();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]?.prompt).toContain('跨重连的任务');
    expect(JSON.stringify(next.channel.sent)).toContain(RESUME_NOTE);
    h.agent.finish(1);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
  });

  it('does not replay a turn the user stopped before the shutdown', async () => {
    const h = await harness();
    const first = await h.start();
    await first.message('长任务');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    await first.message('/stop');
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
    await first.stop();
    const second = await h.start();
    await new Promise(resolve => setTimeout(resolve, 50));
    expect(h.agent.options).toHaveLength(1);
    expect(JSON.stringify(second.channel.sent)).not.toContain('自动续跑');
  });

  it('gives up with a notice once the replay budget is spent', async () => {
    const h = await harness();
    await mkdir(h.stateDir, { recursive: true });
    await writeFile(join(h.stateDir, 'interrupted-turns.json'), JSON.stringify({ version: 1, turns: [{
      scope: h.scope, messages: [h.input('反复中断的任务')], startedAt: Date.now(), attempts: MAX_RESUME_ATTEMPTS,
    }] }));
    const bridge = await h.start();
    await vi.waitFor(() => expect(JSON.stringify(bridge.channel.sent)).toContain('不再自动续跑'));
    expect(h.agent.options).toHaveLength(0);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
  });

  it('reattaches to a hosted run that kept going, without replaying the input or notifying', async () => {
    const h = await harness();
    h.agent.hosted = true;
    const first = await h.start();
    await first.message('跨重启的长任务');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    const key = h.agent.options[0]?.host?.key;
    expect(key).toBeTruthy();
    expect(h.agent.options[0]?.host?.attach).toBeUndefined();
    await first.stop();
    expect(JSON.stringify(first.channel.sent)).toContain('任务没有中断');
    expect(await h.journal()).toEqual([expect.objectContaining({ scope: h.scope, hostKey: key, attempts: 0 })]);

    const second = await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]?.host).toEqual({ key, attach: true });
    expect(JSON.stringify(second.channel.sent)).not.toContain('自动续跑');
    expect(hosts.terminated).toEqual([]);
    h.agent.finish(1);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
    expect(hosts.removed).toContain(key);
  });

  it('replays the input under a new host when the old host is gone', async () => {
    const h = await harness();
    h.agent.hosted = true;
    const first = await h.start();
    await first.message('宿主丢失的任务');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    const key = h.agent.options[0]!.host!.key;
    await first.stop();
    hosts.live.delete(key);

    const second = await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]?.host?.attach).toBeUndefined();
    expect(h.agent.options[1]?.host?.key).not.toBe(key);
    expect(h.agent.options[1]?.prompt).toContain('现已重启并自动续跑（第 1 次）');
    expect(JSON.stringify(second.channel.sent)).toContain(RESUME_NOTE);
    expect(hosts.terminated).toContain(key);
    h.agent.finish(1);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
  });
});

describe('recovery of follow-ups', () => {
  it('records a supplement during card creation and the subsequent text answer as distinct inputs', async () => {
    const h = await harness();
    h.agent.question = 'blocking';
    const bridge = await h.start();
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const create = bridge.channel.createCard.bind(bridge.channel);
    const presenting = vi.spyOn(bridge.channel, 'createCard').mockImplementationOnce(async card => {
      await gate;
      return create(card);
    });
    try {
      await bridge.message('first');
      await vi.waitFor(() => expect(presenting).toHaveBeenCalledOnce());
      await bridge.message('补充限制', 'om_supplement');
      expect(h.agent.answerUserInput).not.toHaveBeenCalled();
      expect(h.agent.sendInput).toHaveBeenCalledOnce();
      expect(h.agent.sendInput.mock.calls[0]![0].messageId).toBe('om_supplement');
    } finally { release(); }
    await vi.waitFor(() => expect(JSON.stringify(bridge.channel.sent)).toContain('question.answer'));
    await bridge.message('只做本次', 'om_answer');
    expect(h.agent.answerUserInput).toHaveBeenCalledOnce();
    expect(h.agent.sendInput).toHaveBeenCalledOnce();
    await bridge.stop();
    expect(await h.journal()).toMatchObject([{ messages: [{ content: 'first' },
      { messageId: 'om_supplement', content: '补充限制' },
      { messageId: 'om_answer', content: expect.stringContaining('回答：只做本次') }] }]);
  });

  it.each(['supplement', 'answer'] as const)('drains a late accepted %s before handing off the journal', async kind => {
    const h = await harness();
    if (kind === 'answer') h.agent.question = 'async';
    const bridge = await h.start();
    await bridge.message('first');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    if (kind === 'answer') await vi.waitFor(() => expect(JSON.stringify(bridge.channel.sent)).toContain('question.answer'));
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    h.agent.sendInput.mockImplementationOnce(async ({ messageId }) => {
      await gate;
      return { status: 'accepted', messageId, scope: 'active-session' };
    });
    const delivery = kind === 'answer' ? bridge.answer() : bridge.message('supplement');
    await vi.waitFor(() => expect(h.agent.sendInput).toHaveBeenCalledOnce());
    const id = h.agent.sendInput.mock.calls[0]![0].messageId;
    let closed = false;
    const shutdown = bridge.stop().then(() => { closed = true; });
    try {
      await vi.waitFor(() => expect(h.agent.stops).toBeGreaterThan(0));
      expect(closed).toBe(false);
    } finally {
      release();
      await Promise.all([delivery, shutdown]);
    }
    const text = kind === 'answer' ? '回答：只做本次' : 'supplement';
    expect(await h.journal()).toMatchObject([{ messages: [{ content: 'first' }, { content: expect.stringContaining(text) }],
      followups: [{ id, status: 'accepted' }] }]);
    h.agent.question = undefined;
    await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]!.prompt.split(text)).toHaveLength(2);
    expect(h.agent.sendInput).toHaveBeenCalledOnce();
  });

  it('does not resurrect a user-stopped turn when a supplement was accepted during stop', async () => {
    const h = await harness();
    const bridge = await h.start();
    await bridge.message('first');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    h.agent.sendInput.mockImplementationOnce(async ({ messageId }) => {
      await gate;
      return { status: 'accepted', messageId, scope: 'active-session' };
    });
    const delivery = bridge.message('supplement');
    await vi.waitFor(() => expect(h.agent.sendInput).toHaveBeenCalledOnce());
    try {
      await bridge.message('/stop');
      await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
    } finally {
      release();
      await delivery;
    }
    expect(JSON.stringify(bridge.channel.sent)).toContain('已送入当前任务');
    await bridge.stop();
    expect(await h.journal()).toEqual([]);
    await h.start();
    expect(h.agent.options).toHaveLength(1);
  });

  it('reattaches without resending an answer and preserves it for later host loss', async () => {
    const h = await harness();
    h.agent.hosted = true;
    h.agent.question = 'async';
    const first = await h.start();
    await first.message('first');
    await vi.waitFor(() => expect(JSON.stringify(first.channel.sent)).toContain('question.answer'));
    await first.answer();
    await vi.waitFor(() => expect(JSON.stringify(first.channel.rawClient.requests)).toContain('已送入当前任务'));
    const key = h.agent.options[0]!.host!.key;
    await first.stop();
    // A reattached host replays the original question event before any new question.
    const second = await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]!.host).toEqual({ key, attach: true });
    await vi.waitFor(() => expect(JSON.stringify(second.channel.sent)).toContain('新的问题'));
    expect(JSON.stringify(second.channel.sent)).not.toContain('处理范围？');
    expect(JSON.stringify(second.channel.sent)).not.toContain('自动续跑');
    expect(h.agent.sendInput).toHaveBeenCalledOnce();
    await second.stop();
    hosts.live.delete(key);
    h.agent.question = undefined;
    await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(3));
    expect(h.agent.options[2]!.prompt.split('回答：只做本次')).toHaveLength(2);
    expect(h.agent.sendInput).toHaveBeenCalledOnce();
  });

  it('does not acknowledge an accepted supplement before the replay record has been written', async () => {
    const h = await harness();
    const bridge = await h.start();
    await bridge.message('first');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const write = atomic.writeFileAtomic;
    let waiting = false;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
      if (path.endsWith('interrupted-turns.json') && JSON.parse(String(data)).turns[0]?.messages.length === 2) {
        waiting = true;
        await gate;
      }
      await write(path, data, options);
    });
    const delivery = bridge.message('second');
    try {
      await vi.waitFor(() => expect(waiting).toBe(true));
      expect(JSON.stringify(bridge.channel.sent)).not.toContain('已送入当前任务');
    } finally {
      release();
      await delivery;
    }
    expect(JSON.stringify(bridge.channel.sent)).toContain('已送入当前任务');
    expect(await h.journal()).toMatchObject([{ messages: [{ content: 'first' }, { content: 'second' }] }]);
    await bridge.stop();
    await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]!.prompt).toContain('second');
  });

  it.each(['pending', 'accepted'] as const)('reports a failed %s write and keeps subsequent follow-ups usable', async phase => {
    const h = await harness();
    const bridge = await h.start();
    await bridge.message('first');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    const write = atomic.writeFileAtomic;
    const failure = vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
      if (path.endsWith('interrupted-turns.json') && JSON.parse(String(data)).turns[0]?.followups?.[0]?.status === phase) {
        throw new Error('disk full');
      }
      await write(path, data, options);
    });
    await bridge.message('second');
    failure.mockRestore();
    expect(h.agent.sendInput).toHaveBeenCalledTimes(phase === 'accepted' ? 1 : 0);
    expect(JSON.stringify(bridge.channel.sent)).toContain(phase === 'accepted' ? '重启后可能丢失' : '尚未发送');
    expect(JSON.stringify(bridge.channel.sent)).not.toContain('已送入当前任务');
    await bridge.message('second');
    expect(h.agent.sendInput).toHaveBeenCalledOnce();
    expect(JSON.stringify(bridge.channel.sent)).toContain('已送入当前任务');
    expect(await h.journal()).toMatchObject([{ messages: [{ content: 'first' }, { content: 'second' }] }]);
  });

  it.each(['async', 'blocking'] as const)('replays an accepted %s question answer with the real card anchor when the host is gone', async mode => {
    const h = await harness();
    h.agent.question = mode;
    const bridge = await h.start();
    await bridge.message('first');
    await vi.waitFor(() => expect(JSON.stringify(bridge.channel.sent)).toContain('question.answer'));
    await bridge.answer();
    await vi.waitFor(() => expect(JSON.stringify(bridge.channel.rawClient.requests)).toContain('已送入当前任务'));
    expect(h.agent.sendInput).toHaveBeenCalledTimes(mode === 'async' ? 1 : 0);
    expect(h.agent.answerUserInput).toHaveBeenCalledTimes(mode === 'blocking' ? 1 : 0);
    await bridge.stop();
    expect(await h.journal()).toMatchObject([{ messages: [{ content: 'first' },
      { messageId: 'om_fake_1', content: expect.stringContaining('回答：只做本次') }] }]);
    h.agent.question = undefined;
    await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]!.prompt).toContain('回答：只做本次');
  });

  it('excludes uncertain input from the next topic import after normal completion', async () => {
    const h = await harness();
    const bridge = await h.start();
    await bridge.message('first', 'om_first');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    h.agent.sendInput.mockRejectedValueOnce(new Error('lost receipt'));
    await bridge.message('uncertain', 'om_uncertain');
    h.agent.finish(0);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
    h.history.push({ id: 'om_uncertain', text: 'uncertain' }, { id: 'om_other', text: 'other context' });
    await bridge.message('third', 'om_third');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]!.prompt).toContain('other context');
    expect(h.agent.options[1]!.prompt).not.toContain('uncertain');
  });

  it('keeps a blocking question answerable after a failed staging write', async () => {
    const h = await harness();
    h.agent.question = 'blocking';
    const bridge = await h.start();
    await bridge.message('first');
    await vi.waitFor(() => expect(JSON.stringify(bridge.channel.sent)).toContain('question.answer'));
    const write = atomic.writeFileAtomic;
    const failure = vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
      if (path.endsWith('interrupted-turns.json')) throw new Error('disk full');
      await write(path, data, options);
    });
    await bridge.message('失败的回答', 'om_failed');
    failure.mockRestore();
    expect(JSON.stringify(bridge.channel.sent)).toContain('回答尚未发送');
    expect(h.agent.answerUserInput).not.toHaveBeenCalled();
    expect(h.agent.sendInput).not.toHaveBeenCalled();
    await bridge.message('重试的回答', 'om_reply');
    expect(h.agent.answerUserInput).toHaveBeenCalledOnce();
    expect(await h.journal()).toMatchObject([{ messages: [{ content: 'first' },
      { messageId: 'om_reply', content: expect.stringContaining('重试的回答') }] }]);
  });

  it('keeps an unresolved or unknown receipt out of replay and does not resend the same input id', async () => {
    const h = await harness();
    const bridge = await h.start();
    await bridge.message('first');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));
    let snapshot: unknown[] = [];
    h.agent.sendInput.mockImplementationOnce(async ({ messageId }) => {
      snapshot = await h.journal();
      return { status: 'unknown', messageId, message: 'lost' };
    });
    await bridge.message('uncertain');
    expect(snapshot).toMatchObject([{ followups: [{ id: 'm-uncertain', status: 'pending' }] }]);
    expect(await h.journal()).toMatchObject([{ messages: [{ content: 'first' }],
      followups: [{ id: 'm-uncertain', status: 'unknown' }] }]);
    await bridge.message('third');
    await bridge.stop();
    h.history.push({ id: 'm-uncertain', text: 'uncertain' }, { id: 'om_other', text: 'other context' });
    const next = await h.start();
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2));
    expect(h.agent.options[1]!.prompt).toContain('third');
    expect(h.agent.options[1]!.prompt).toContain('other context');
    expect(h.agent.options[1]!.prompt).not.toContain('uncertain');
    await next.message('uncertain');
    expect(h.agent.sendInput).toHaveBeenCalledTimes(2);
    expect(JSON.stringify(next.channel.sent)).toContain('无法确定');
  });
});

describe('a connection the keepalive recovers', () => {
  it('gets a new socket under the running turn, which is neither stopped nor replayed', async () => {
    const h = await harness();
    const restart = vi.spyOn(h.controls, 'restart');
    const bridge = await h.start();
    await bridge.message('跨断线的任务');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1));

    await keepalive.recover!();

    expect(bridge.channel.forceReconnect).toHaveBeenCalledTimes(1);
    expect(bridge.channel.disconnect).not.toHaveBeenCalled();
    expect(restart).not.toHaveBeenCalled();
    expect(h.agent.stops).toBe(0);
    h.agent.finish(0);
    await vi.waitFor(async () => expect(await h.journal()).toEqual([]));
    expect(h.agent.stops).toBe(0);
    expect(h.agent.options).toHaveLength(1);
    expect(JSON.stringify(bridge.channel.sent)).not.toContain('自动续跑');
  });
});

class GateAgent implements AgentAdapter {
  readonly id = 'codex';
  readonly displayName = 'Test Codex';
  readonly capabilities = { ...STREAMED_EXECUTION, input: 'active-session' as const };
  question?: 'async' | 'blocking';
  readonly sendInput = vi.fn(async ({ messageId }: AgentInput): Promise<AgentInputReceipt> =>
    ({ status: 'accepted', messageId, scope: 'active-session' }));
  readonly answerUserInput = vi.fn(async () => 'accepted' as const);
  readonly options: AgentRunOptions[] = [];
  /** Runs started under a host keep going when the bridge stops, like a real hosted agent. */
  hosted = false;
  stops = 0;
  private finishes: Array<() => void> = [];
  async isAvailable() { return true; }
  finish(index: number) { this.finishes[index]?.(); }
  async prepareRun(opts: AgentRunOptions) { return preparedRun({}, () => this.run(opts)); }

  run(opts: AgentRunOptions) {
    this.options.push(opts);
    if (this.hosted && opts.host && !opts.host.attach) hosts.live.add(opts.host.key);
    let finish!: () => void;
    const done = new Promise<void>((resolve) => { finish = resolve; });
    this.finishes.push(finish);
    const question = this.question;
    return { runId: opts.runId, capabilities: this.capabilities, sendInput: this.sendInput,
      answerUserInput: this.answerUserInput, ...(this.hosted && opts.host ? { detachOnShutdown: true } : {}),
      events: { async *[Symbol.asyncIterator](): AsyncGenerator<AgentEvent> {
        yield { type: 'system', threadId: 'native-thread' };
        yield { type: 'text', delta: 'Working' };
        if (question) yield { type: 'user_input', id: 'q', mode: question, threadId: 'native-thread',
          questions: [{ question: '处理范围？', options: [{ label: '只做本次' }, { label: '全部' }] }] };
        if (question && opts.host?.attach) yield { type: 'user_input', id: 'q2', mode: question, threadId: 'native-thread',
          questions: [{ question: '新的问题', options: [] }] };
        await done;
        yield { type: 'final_text', content: 'Finished' };
        yield { type: 'done', terminationReason: 'normal' };
      } },
      stop: async () => { this.stops++; finish(); }, async waitForExit() { return true; },
    };
  }
}

async function harness() {
  const tmp: TmpProfile = await createTmpProfile('resume-channel-');
  const codexHome = join(tmp.root, 'codex-home');
  await mkdir(codexHome);
  await writeFile(join(codexHome, 'config.toml'), '');
  vi.stubEnv('CLAUDE_CONFIG_DIR', join(tmp.root, 'claude-home'));
  const profile = createDefaultProfileConfig({ agentKind: 'codex',
    accounts: { app: { id: 'test', secret: 'test-secret', tenant: 'feishu' } },
    access: { allowedChats: ['oc_chat'], allowedUsers: ['owner'], admins: ['owner'] },
    codex: { binaryPath: 'codex', codexHome },
    preferences: { model: 'custom/day', reasoningEffort: 'high', messageReply: 'text', cotMessages: 'off' },
  });
  profile.workspaces.default = tmp.workspace;
  const root: RootConfig = { schemaVersion: 2, activeProfile: 'test', preferences: {}, profiles: { test: profile } };
  const freshControls = (): Controls => ({ profile: 'test', profileConfig: profile, cfg: runtimeProfileConfig(root, 'test'),
    configPath: join(tmp.root, 'config.json'), processId: 'test', botOwnerId: 'owner', ownerRefreshState: 'ok',
    async refreshOwner() {}, async restart() {}, async exit() {},
  });
  const stateDir = tmp.profile;
  const appPaths = { mediaDir: join(stateDir, 'media'), secretsFile: join(stateDir, 'secrets.json'),
    keystoreSaltFile: join(stateDir, 'keystore-salt') };
  const sessions = new SessionStore(join(stateDir, 'sessions.json'));
  const workspaces = new WorkspaceStore(join(stateDir, 'workspaces.json'));
  const sessionCatalog = new SessionCatalog(join(stateDir, 'session-catalog.json'));
  const agent = new GateAgent();
  cleanup.push(async () => { await sessions.flush(); await sessionCatalog.flush(); await workspaces.flush(); await tmp.cleanup(); });
  const scope = 'oc_chat:topic';
  const input = (content: string, messageId = `m-${content}`) => ({
    chatId: 'oc_chat', messageId, threadId: 'topic', chatType: 'group', senderId: 'owner',
    content, rawContentType: 'text', resources: [], mentions: [], mentionedBot: true, mentionAll: false, createTime: Date.now(),
  }) as NormalizedMessage;

  const h = {
    agent, scope, stateDir, input, freshControls, controls: freshControls(), history: [] as { id: string; text: string }[],
    journal: async () => {
      try {
        return (JSON.parse(await readFile(join(stateDir, 'interrupted-turns.json'), 'utf8')) as { turns: unknown[] }).turns;
      } catch { return []; }
    },
    /** Starts one bridge process generation over the shared profile state. */
    start: async ({ onConnect, ...options }: {
      restorePending?: boolean;
      onConnect?: (receive: (message: NormalizedMessage) => Promise<void>) => Promise<void>;
    } = {}) => {
      const handlers: { message?: (msg: NormalizedMessage) => Promise<void>; cardAction?: (evt: CardActionEvent) => Promise<void> } = {};
      const channel = Object.assign(createFakeChannel(), {
        botIdentity: { openId: 'bot', name: 'Test' },
        on(next: typeof handlers) { Object.assign(handlers, next); }, async connect() { await onConnect?.(handlers.message!); },
        disconnect: vi.fn(async () => {}), forceReconnect: vi.fn(async () => {}),
        async getChatMode() { return 'group'; }, getConnectionStatus() { return { state: 'connected' }; },
      });
      Object.assign(channel.rawClient, { application: { v6: { application: { get: async () => ({ data: { app: { owner: { owner_id: 'owner' } } } }) } } } });
      Object.assign(channel.rawClient.im.v1.message, {
        list: async () => ({ data: { has_more: false, items: h.history.map(({ id, text }) => ({
          message_id: id, msg_type: 'text', body: { content: JSON.stringify({ text }) },
          sender: { id: 'owner', sender_type: 'user' },
        })) } }),
      });
      channel.rawThreadIds.set('om_fake_1', 'topic');
      sdk.channel = channel;
      const controls = h.controls;
      const bridge = await startChannel({ cfg: controls.cfg, execution: new FixedExecutionController(agent, controls.profileConfig),
        sessions, sessionCatalog, workspaces, controls, appPaths, ...options });
      let stopped = false;
      const stop = async () => { if (!stopped) { stopped = true; await bridge.disconnect(); } };
      cleanup.push(stop);
      return {
        channel, stop, receive: (msg: NormalizedMessage) => handlers.message!(msg),
        answer: () => {
          let choice: Record<string, unknown> | undefined;
          JSON.stringify(channel.sent, (_key, value) => {
            if (value?.cmd === 'question.answer' && value.choice === 0) choice = value;
            return value;
          });
          if (!choice) throw new Error('question button not found');
          return handlers.cardAction!({ chatId: 'oc_chat', messageId: 'om_fake_1', operator: { openId: 'owner' },
            action: { value: choice } } as CardActionEvent);
        },
        message: (content: string, messageId?: string) => handlers.message!(input(content, messageId)),
      };
    },
  };
  return h;
}
