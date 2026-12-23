import type { LarkChannel, NormalizedMessage } from '@larksuite/channel';
import { join } from 'node:path';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { removeRunHost, sweepRunHosts, terminateRunHost } from '../../../../src/agent/run-host';
import { PendingQueue } from '../../../../src/channels/lark/pending-queue';
import { LarkTurnRunner, type TurnDispatchOptions } from '../../../../src/channels/lark/turn-runner';
import * as atomic from '../../../../src/platform/atomic-write';
import { ActiveRuns } from '../../../../src/runtime/active-runs';
import { InterruptedTurns, MAX_RESUME_AGE_MS, MAX_RESUME_ATTEMPTS } from '../../../../src/runtime/interrupted-turns';
import { ConversationTurns } from '../../../../src/runtime/turns';
import { createTmpProfile, type TmpProfile } from '../../../helpers/tmp-profile';

vi.mock('../../../../src/agent/run-host', () => ({
  runHostsSupported: () => false,
  runHostAgent: () => 'codex',
  probeRunHost: async () => 'missing',
  terminateRunHost: vi.fn(),
  removeRunHost: vi.fn(),
  sweepRunHosts: vi.fn(async () => {}),
}));

let tmp: TmpProfile;
const scope = 'chat:topic';
const input = (messageId: string) => ({ messageId, content: messageId, chatId: 'chat', threadId: 'topic' }) as NormalizedMessage;
const journal = () => new InterruptedTurns<NormalizedMessage>(join(tmp.profile, 'interrupted-turns.json'));
const cleanup: Array<() => Promise<void>> = [];

beforeEach(async () => { tmp = await createTmpProfile('turn-recovery-'); });
afterEach(async () => {
  for (const close of cleanup.splice(0).reverse()) await close();
  vi.restoreAllMocks();
  vi.clearAllMocks();
  await tmp.cleanup();
});

async function start() {
  const dispatch = vi.fn(async (_scope: string, _batch: NormalizedMessage[], _options: TurnDispatchOptions) => undefined);
  const send = vi.fn(async () => {});
  const pending = new PendingQueue(0, (scope, batch) => {
    void turns.claim(scope).run(signal => runner.runConversationTurn(scope, batch, signal, {}));
  }, join(tmp.profile, 'pending-queue.json'));
  const turns = new ConversationTurns(pending, new ActiveRuns());
  const runner = new LarkTurnRunner({ channel: { send } as unknown as LarkChannel, turns,
    stateDir: tmp.profile, resolveAgentKind: () => 'codex', dispatch });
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
  return { dispatch, send, pending, turns, close };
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
