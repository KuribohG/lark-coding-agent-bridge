import type { LarkChannel, NormalizedMessage } from '@larksuite/channel';
import { readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { probeRunHost, removeRunHost, runHostAgent, runHostMayBeActive, sweepRunHosts, terminateRunHost } from '../../../../src/agent/run-host';
import { bridgeInput, PendingQueue, type PendingMessage } from '../../../../src/channels/lark/pending-queue';
import { LarkTurnRunner, type TurnDispatchOptions } from '../../../../src/channels/lark/turn-runner';
import * as atomic from '../../../../src/platform/atomic-write';
import { ActiveRuns } from '../../../../src/runtime/active-runs';
import { InterruptedTurns, MAX_RESUME_AGE_MS, MAX_RESUME_ATTEMPTS } from '../../../../src/runtime/interrupted-turns';
import type { RunExecution } from '../../../../src/runtime/run-executor';
import { ConversationTurns } from '../../../../src/runtime/turns';
import { createTmpProfile, type TmpProfile } from '../../../helpers/tmp-profile';

vi.mock('../../../../src/agent/run-host', () => ({
  runHostsSupported: () => false,
  runHostMayBeActive: vi.fn(() => false),
  runHostAgent: vi.fn(() => 'codex'),
  probeRunHost: vi.fn(async () => 'missing'),
  terminateRunHost: vi.fn(),
  removeRunHost: vi.fn(),
  sweepRunHosts: vi.fn(async () => {}),
}));

let tmp: TmpProfile;
const scope = 'chat:topic';
const input = (messageId: string) => ({ messageId, content: messageId, chatId: 'chat', threadId: 'topic' }) as NormalizedMessage;
const journal = () => new InterruptedTurns<NormalizedMessage>(join(tmp.profile, 'interrupted-turns.json'));
const queuePath = () => join(tmp.profile, 'pending-queue.json');
const seed = (messages: PendingMessage[]) => writeFile(queuePath(), JSON.stringify([{ scope, messages, queuedAt: 1 }]));
const queued = async () => (JSON.parse(await readFile(queuePath(), 'utf8')) as { messages: PendingMessage[] }[])
  .flatMap(entry => entry.messages.map(message => message.messageId));
const cleanup: Array<() => Promise<void>> = [];

beforeEach(async () => { tmp = await createTmpProfile('turn-recovery-'); });
afterEach(async () => {
  for (const close of cleanup.splice(0).reverse()) await close();
  vi.restoreAllMocks();
  vi.clearAllMocks();
  vi.mocked(terminateRunHost).mockReset();
  await tmp.cleanup();
});

async function start(onDispatch?: () => Promise<void>, result: 'completed' | 'failed' = 'completed') {
  const dispatch = vi.fn(async (_scope: string, _batch: NormalizedMessage[], _options: TurnDispatchOptions) => {
    await onDispatch?.();
    return { handle: {}, result: Promise.resolve(result) } as RunExecution;
  });
  const send = vi.fn(async () => {});
  const pending = new PendingQueue(0, (scope, batch, retain) => runner.runPending(scope, batch, retain), queuePath());
  const turns = new ConversationTurns(pending, new ActiveRuns());
  const runner = new LarkTurnRunner({ channel: { send } as unknown as LarkChannel, turns, pending,
    stateDir: tmp.profile, resolveAgentKind: () => 'codex', dispatch });
  pending.suspend();
  await pending.load();
  let closed = false;
  const close = async () => {
    if (closed) return;
    closed = true;
    turns.close();
    await turns.settled();
    await runner.closeJournal();
    await pending.flushPersistence();
  };
  cleanup.push(close);
  await runner.resumeInterrupted();
  pending.resume();
  return { dispatch, send, pending, turns, runner, close };
}

it('keeps the former journal and reports no replay if recording the attempt fails', async () => {
  const previous = { scope, messages: [input('m')], startedAt: Date.now(), attempts: 1 };
  await journal().begin(previous);
  vi.spyOn(atomic, 'writeFileAtomic').mockRejectedValueOnce(new Error('disk full'));
  const first = await start();
  await first.turns.settled();
  await first.close();
  expect(await journal().load()).toEqual([previous]);
  expect(first.dispatch).not.toHaveBeenCalled();
  expect(first.send).not.toHaveBeenCalled();
  expect(first.pending.isBlocked(scope)).toBe(true);
});

it.each(['failed', 'cancelled'] as const)('keeps the old host when attachment is %s before submission', async mode => {
  const previous = { scope, hostKey: 'live', messages: [input('m')], startedAt: Date.now(), attempts: 0 };
  await journal().begin(previous);
  vi.mocked(probeRunHost).mockResolvedValueOnce('running');
  vi.mocked(terminateRunHost).mockResolvedValueOnce(false);
  const first = await start(async () => { throw new Error('preparation failed'); });
  if (mode === 'cancelled') first.turns.cancel(scope);
  await first.turns.settled();
  await first.close();
  expect(terminateRunHost).toHaveBeenCalledTimes(mode === 'cancelled' ? 1 : 0);
  expect(removeRunHost).not.toHaveBeenCalled();
  expect(first.pending.isBlocked(scope)).toBe(true);
  if (mode === 'failed') {
    expect(await journal().load()).toEqual([previous]);
  } else {
    expect(await journal().load()).toEqual([{ ...previous, messages: [], cancelRequested: true }]);
    vi.mocked(terminateRunHost).mockResolvedValueOnce(true);
    const next = await start();
    await next.turns.settled();
    await next.close();
    expect(terminateRunHost).toHaveBeenCalledTimes(2);
    expect(next.dispatch).not.toHaveBeenCalled();
    expect(next.send).not.toHaveBeenCalled();
    expect(await journal().load()).toEqual([]);
  }
});

it('cancels a deferred turn without starting a new writer while termination remains unknown', async () => {
  const turn = { scope, hostKey: 'old', messages: [input('m'), input('extra')], attempts: 0, startedAt: Date.now() };
  await journal().begin(turn);
  vi.mocked(terminateRunHost).mockResolvedValueOnce(false).mockResolvedValueOnce(false).mockResolvedValueOnce(true);
  const first = await start();
  await expect(first.runner.cancel(scope)).rejects.toThrow('termination');
  expect(first.turns.isIdle(scope)).toBe(false);
  expect(await journal().load()).toEqual([{ ...turn, messages: [], cancelRequested: true }]);
  expect(first.dispatch).not.toHaveBeenCalled();
  await first.close();
  const next = await start();
  expect(next.dispatch).not.toHaveBeenCalled();
  expect(next.turns.isIdle(scope)).toBe(true);
  expect(await journal().load()).toEqual([]);
});

it('keeps a mismatched backend fenced when termination throws', async () => {
  const turn = { scope, hostKey: 'old', messages: [input('m')], attempts: 0, startedAt: Date.now() };
  await journal().begin(turn);
  vi.mocked(runHostAgent).mockReturnValueOnce('claude');
  vi.mocked(terminateRunHost).mockRejectedValueOnce(new Error('lost host'));
  const first = await start();
  await first.turns.settled();
  expect(probeRunHost).not.toHaveBeenCalled();
  expect(terminateRunHost).toHaveBeenCalledWith('old');
  expect(first.dispatch).not.toHaveBeenCalled();
  expect(() => first.turns.claim(scope)).toThrow();
  await first.close();
  expect(await journal().load()).toEqual([turn]);
});

it.each(['replay', 'expired', 'exhausted'] as const)('defers %s and queued work until the old agent is gone', async mode => {
  const turn = { scope, hostKey: 'old', messages: [input('m')],
    attempts: mode === 'exhausted' ? MAX_RESUME_ATTEMPTS : 0,
    startedAt: Date.now() - (mode === 'expired' ? MAX_RESUME_AGE_MS + 1 : 0) };
  await journal().begin(turn);
  vi.mocked(terminateRunHost).mockResolvedValueOnce(false).mockResolvedValueOnce(true);
  const first = await start();
  await first.turns.settled();
  expect(terminateRunHost).toHaveBeenCalledWith('old');
  expect(sweepRunHosts).toHaveBeenCalledWith(MAX_RESUME_AGE_MS, new Set(['old']));
  expect(removeRunHost).not.toHaveBeenCalled();
  expect(first.dispatch).not.toHaveBeenCalled();
  expect(first.send).not.toHaveBeenCalled();
  expect(first.turns.isIdle(scope)).toBe(false);
  expect(first.pending.isBlocked(scope)).toBe(true);
  first.pending.push(scope, input('n'));
  first.pending.push('other', input('o'));
  await vi.waitFor(() => expect(first.dispatch).toHaveBeenCalledTimes(1));
  expect(first.dispatch.mock.calls[0]?.[0]).toBe('other');
  await first.close();
  expect(await journal().load()).toEqual([turn]);

  const next = await start();
  const replay = mode === 'replay';
  await vi.waitFor(() => expect(next.dispatch).toHaveBeenCalledTimes(replay ? 2 : 1));
  await next.close();
  expect(terminateRunHost).toHaveBeenCalledTimes(2);
  expect(next.dispatch.mock.calls.map(([, batch, options]) => [batch[0]!.messageId, options.resumeAttempt]))
    .toEqual(replay ? [['m', 1], ['n', undefined]] : [['n', undefined]]);
  expect(next.send).toHaveBeenCalledTimes(1);
  expect(await journal().load()).toEqual([]);
});

it.each([
  { pending: true, running: false, attempt: undefined },
  { pending: true, running: true, attempt: 1 },
  { pending: false, running: true, attempt: 1 },
])('recovers once after a crash with pending=$pending and journal=$running', async ({ pending, running, attempt }) => {
  await seed(pending ? [input('m'), input('n')] : [input('n')]);
  if (running) await journal().begin({ scope, messages: [input('m')] });
  const first = await start();
  await vi.waitFor(() => expect(first.dispatch.mock.calls.flatMap(([, batch]) => batch.map(m => m.messageId))).toEqual(['m', 'n']));
  await first.close();
  expect(first.dispatch.mock.calls[0]?.[2].resumeAttempt).toBe(attempt);
  expect(await queued()).toEqual([]);
  expect(await journal().load()).toEqual([]);
  const next = await start();
  expect(next.pending.queuedMessageCount()).toBe(0);
  await next.close();
  expect(next.dispatch).not.toHaveBeenCalled();
});

it.each(['accepted', 'pending', 'unknown'] as const)(
  'reconciles a queued text redelivery with its %s receipt without dropping another click', async status => {
    const text = input('om_reply');
    const answer = bridgeInput(text, 'recorded answer');
    const click = bridgeInput(text, 'different click');
    await seed([text, click]);
    await journal().begin({
      scope,
      messages: status === 'accepted' ? [input('original'), answer] : [input('original')],
      followups: [{ id: text.messageId, status, ...(status === 'accepted' ? {} : { message: answer }) }],
    });
    const first = await start();
    await vi.waitFor(() => expect(first.dispatch).toHaveBeenCalledTimes(2));
    await first.close();
    expect(first.dispatch.mock.calls.map(([, batch]) => batch.map(item => item.content))).toEqual([
      status === 'accepted' ? ['original', 'recorded answer'] : ['original'],
      ['different click'],
    ]);
    expect(await queued()).toEqual([]);
  },
);

it('keeps the batch in every pending snapshot until begin commits and removes it before dispatch', async () => {
  await seed([input('m')]);
  const write = atomic.writeFileAtomic;
  let release!: () => void;
  const wait = new Promise<void>(resolve => { release = resolve; });
  let started = false;
  vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
    if (path.endsWith('interrupted-turns.json')) { started = true; await wait; }
    await write(path, data, options);
  });
  let atDispatch: string[] | undefined;
  const first = await start(async () => { atDispatch = await queued(); });
  try {
    await vi.waitFor(() => expect(started).toBe(true));
    first.pending.push(scope, input('n'));
    await first.pending.flushPersistence();
    expect(await queued()).toEqual(['m', 'n']);
    expect(first.dispatch).not.toHaveBeenCalled();
  } finally {
    first.pending.suspend();
    release();
  }
  await first.turns.settled();
  expect(atDispatch).toEqual(['n']);
  expect(first.dispatch).toHaveBeenCalledTimes(1);
});

it.each(['begin', 'dequeue'] as const)('does not start a run when the %s write fails', async step => {
  await seed([input('m')]);
  const write = atomic.writeFileAtomic;
  let failed = false;
  vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
    if (!failed && (step === 'begin' ? path.endsWith('interrupted-turns.json') : path === queuePath() && String(data).trim() === '[]')) {
      failed = true;
      throw Object.assign(new Error('disk full'), { code: 'ENOSPC' });
    }
    await write(path, data, options);
  });
  const first = await start();
  await vi.waitFor(() => expect(failed).toBe(true));
  await first.turns.settled();
  await first.close();
  expect(first.dispatch).not.toHaveBeenCalled();
  expect(first.pending.isBlocked(scope)).toBe(true);
  if (step === 'begin') expect(await queued()).toEqual(['m']);
  else expect((await journal().load())[0]?.messages).toEqual([input('m')]);

  const next = await start();
  await vi.waitFor(() => expect(next.dispatch).toHaveBeenCalledTimes(1));
  await next.close();
  expect(next.dispatch.mock.calls[0]?.[1]).toEqual([input('m')]);
  expect(await queued()).toEqual([]);
  expect(await journal().load()).toEqual([]);
});

it('removes a journaled card input without dropping a second click on the same Lark message or a workflow entry', async () => {
  const click = bridgeInput(input('card'), 'click');
  const other = bridgeInput(input('card'), 'click');
  const command = { ...input('card'), agentEntry: { kind: 'workflow', trigger: 'command' } } as const;
  await seed([click, other, command]);
  await journal().begin({ scope, messages: [click] });
  const first = await start();
  await vi.waitFor(() => expect(first.dispatch).toHaveBeenCalledTimes(3));
  await first.close();
  expect(first.dispatch.mock.calls.map(([, batch]) => batch)).toEqual([[click], [other], [command]]);
});

it('does not discard a completed host before its journal removal commits', async () => {
  const previous = { scope, hostKey: 'finished', messages: [input('m')], startedAt: Date.now(), attempts: 0 };
  await journal().begin(previous);
  vi.mocked(probeRunHost).mockResolvedValueOnce('exited').mockResolvedValueOnce('exited');
  const write = atomic.writeFileAtomic;
  const fault = vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
    if (path.endsWith('interrupted-turns.json') && !JSON.parse(String(data)).turns.length) throw new Error('disk full');
    await write(path, data, options);
  });
  const first = await start();
  await first.turns.settled();
  expect(first.pending.isBlocked(scope)).toBe(true);
  await expect(first.close()).rejects.toThrow('disk full');
  expect(await journal().load()).toEqual([previous]);
  expect(removeRunHost).not.toHaveBeenCalled();
  fault.mockRestore();

  const next = await start();
  await next.turns.settled();
  await next.close();
  expect(next.dispatch.mock.calls[0]?.[2].host).toEqual({ key: 'finished', attach: true });
  expect(next.send).not.toHaveBeenCalled();
  expect(await journal().load()).toEqual([]);
  expect(removeRunHost).toHaveBeenCalledWith('finished');
});

it('holds the scope and host until the terminal write resolves', async () => {
  await journal().begin({ scope, hostKey: 'finished', messages: [input('m')] });
  vi.mocked(probeRunHost).mockResolvedValueOnce('exited');
  const write = atomic.writeFileAtomic;
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let ending = false;
  vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
    if (path.endsWith('interrupted-turns.json') && !JSON.parse(String(data)).turns.length) {
      ending = true;
      await gate;
    }
    await write(path, data, options);
  });
  const first = await start();
  try {
    await vi.waitFor(() => expect(ending).toBe(true));
    expect(removeRunHost).not.toHaveBeenCalled();
    expect(first.pending.isBlocked(scope)).toBe(true);
    expect(first.turns.activeCount()).toBe(1);
    expect(await journal().load()).toHaveLength(1);
  } finally { release(); }
  await first.turns.settled();
  expect(removeRunHost).toHaveBeenCalledWith('finished');
  expect(first.pending.isBlocked(scope)).toBe(false);
  expect(await journal().load()).toEqual([]);
});

it('retries a transient failed end on close so an unhosted completion is not replayed', async () => {
  await seed([input('m')]);
  const write = atomic.writeFileAtomic;
  let failed = false;
  vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
    if (!failed && path.endsWith('interrupted-turns.json') && !JSON.parse(String(data)).turns.length) {
      failed = true;
      throw new Error('disk full');
    }
    await write(path, data, options);
  });
  const first = await start();
  await vi.waitFor(() => expect(failed).toBe(true));
  await first.turns.settled();
  expect(first.dispatch).toHaveBeenCalledTimes(1);
  expect(first.pending.isBlocked(scope)).toBe(true);
  expect(await journal().load()).toHaveLength(1);
  await first.close();
  expect(await journal().load()).toEqual([]);
  const next = await start();
  await next.close();
  expect(next.dispatch).not.toHaveBeenCalled();
});

it('fences the scope when a failed execution lost its host after a successful probe', async () => {
  const previous = { scope, hostKey: 'live', messages: [input('m')], startedAt: Date.now(), attempts: 0 };
  await journal().begin(previous);
  vi.mocked(probeRunHost).mockResolvedValueOnce('running');
  vi.mocked(runHostMayBeActive).mockReturnValueOnce(true);
  const first = await start(undefined, 'failed');
  await first.turns.settled();
  expect(first.dispatch.mock.calls[0]?.[2].host).toEqual({ key: 'live', attach: true });
  expect(first.pending.isBlocked(scope)).toBe(true);
  expect(removeRunHost).not.toHaveBeenCalled();
  expect(await journal().load()).toEqual([previous]);
  first.pending.push(scope, input('later'));
  await first.close();
  expect(await queued()).toEqual(['later']);
});
