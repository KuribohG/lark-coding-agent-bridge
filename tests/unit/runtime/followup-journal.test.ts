import { join } from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';
import { InterruptedTurns } from '../../../src/runtime/interrupted-turns';
import { ActiveRuns } from '../../../src/runtime/active-runs';
import { FollowupRouter } from '../../../src/runtime/followup';
import { createTmpProfile } from '../../helpers/tmp-profile';

const cleanup: Array<() => Promise<void>> = [];
afterEach(async () => { for (const close of cleanup.splice(0)) await close(); });

const original = { messageId: 'anchor', content: 'task' };
const supplement = { messageId: 'second', content: 'follow-up' };

it('does not resend pending input from a crash snapshot or promote it to replay', async () => {
  const tmp = await createTmpProfile('pending-followup-');
  cleanup.push(tmp.cleanup);
  const path = join(tmp.profile, 'interrupted-turns.json');
  const journal = new InterruptedTurns(path);
  await journal.begin({ scope: 's', messages: [original] });
  const record = journal.recordFollowup('s', supplement)!;
  await record(async () => {
    const recovered = new InterruptedTurns(path);
    expect(await recovered.load()).toMatchObject([{ messages: [original],
      followups: [{ id: 'second', status: 'pending', message: supplement }] }]);
    const resend = vi.fn(async () => 'accepted' as const);
    expect(await recovered.recordFollowup('s', supplement)!(resend)).toBe('unknown');
    expect(resend).not.toHaveBeenCalled();
    return 'unknown';
  });
});

it('keeps distinct answers sharing a fallback anchor and deduplicates their transport ids', async () => {
  const tmp = await createTmpProfile('answer-followup-');
  cleanup.push(tmp.cleanup);
  const path = join(tmp.profile, 'interrupted-turns.json');
  const journal = new InterruptedTurns(path);
  await journal.begin({ scope: 's', messages: [original] });
  const send = vi.fn(async () => 'accepted' as const);
  for (const id of ['one', 'one', 'two']) {
    await journal.recordFollowup('s', { ...original, content: id }, id)!(send);
  }
  expect(send).toHaveBeenCalledTimes(2);
  expect((await new InterruptedTurns(path).load())[0]!.messages.map(m => m.content)).toEqual(['task', 'one', 'two']);
});

it('keeps unsent input queueable if the run finishes while staging', async () => {
  const journal = new InterruptedTurns();
  await journal.begin({ scope: 's', messages: [original] });
  const send = vi.fn(async () => 'accepted' as const);
  const delivery = journal.recordFollowup('s', supplement)!(send);
  journal.end('s');
  expect(await delivery).toBe('queued');
  expect(send).not.toHaveBeenCalled();
});

it('does not attach an old receipt to a new turn in the same scope', async () => {
  const tmp = await createTmpProfile('late-followup-');
  cleanup.push(tmp.cleanup);
  const path = join(tmp.profile, 'interrupted-turns.json');
  const journal = new InterruptedTurns(path);
  await journal.begin({ scope: 's', messages: [original] });
  const next = { messageId: 'next', content: 'new task' };
  expect(await journal.recordFollowup('s', supplement)!(async () => {
    journal.end('s');
    await journal.begin({ scope: 's', messages: [next] });
    return 'accepted';
  })).toBe('accepted');
  expect((await new InterruptedTurns(path).load())[0]!.messages).toEqual([next]);
});

it.each(['before', 'after'])('checks cancellation %s the durable handoff on the inactive path', async when => {
  const activeRuns = new ActiveRuns();
  const sendInput = vi.fn(async () => ({ status: 'inactive' as const, messageId: 'm' }));
  activeRuns.register('s', { runId: 'r', capabilities: { input: 'active-session', finalAnswer: 'stream' },
    events: { async *[Symbol.asyncIterator]() {} }, stop: async () => {}, waitForExit: async () => true, sendInput });
  const result = await new FollowupRouter().deliver({
    scope: 's', activeRuns, messageId: 'm', prepare: async () => 'text',
    record: async send => {
      if (when === 'before') activeRuns.interrupt('s');
      const receipt = await send();
      if (when === 'after') activeRuns.interrupt('s');
      return receipt;
    },
  });
  expect(result).toBe('cancelled');
  expect(sendInput).toHaveBeenCalledTimes(when === 'before' ? 0 : 1);
});
