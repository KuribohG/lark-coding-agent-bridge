import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { newRunHostKey, removeRunHost } from '../../../../src/agent/run-host';
import { isolateRunHosts } from '../../../helpers/run-hosts';
import type { AgentEvent } from '../../../../src/agent/types';
import { createLarkRunOutput } from '../../../../src/channels/lark/run-output';
import { CotPublisher } from '../../../../src/channels/lark/cot';

async function render(events: AgentEvent[], send = vi.fn(async () => ({ messageId: 'om_reply' })), hostKey?: string) {
  const client = { create: vi.fn(async () => ({ cot_id: 'cot', message_id: 'om_cot' })), update: vi.fn(async () => {}), complete: vi.fn(async () => {}) };
  const iterate = async function* () { yield* events; };
  const output = createLarkRunOutput({
    channel: { send, stream: vi.fn(() => new Promise(() => {})) } as never,
    hostKey, chatId: 'chat', replyMode: 'markdown', sendOpts: { replyTo: 'om_user' }, cardRenderOptions: {},
    cotMessages: 'brief', cotClient: client as never, originMessageId: 'om_user', inputPreview: 'question',
    preparedCot: new CotPublisher({ client: client as never, chatId: 'chat', originMessageId: 'om_user' }),
  });
  await output.render({
    runId: 'run', scope: 'chat', handle: { interrupted: false, run: { stop: vi.fn() }, inputMessageIds: new Set() } as never,
    events: iterate(), subscribe: iterate, separateFinalAnswer: false, filterForPrefs: state => state,
  });
  expect(client.create).toHaveBeenCalledTimes(1);
  return send.mock.calls.map(call => (call as unknown[])[1]);
}

const held: AgentEvent[] = [
  { type: 'text', delta: 'build started' },
  { type: 'interim_answer', content: 'build started' },
  { type: 'status', code: 'background_tasks', content: 'waiting' },
];

describe('interim answers in CoT replies', () => {
  it('posts the answer written before a background wait at once, and only the rest at the end', async () => {
    expect(await render([...held, { type: 'final_text', content: 'build passed' }, { type: 'done', terminationReason: 'normal' }]))
      .toEqual([{ markdown: 'build started' }, { markdown: 'build passed' }]);
  });

  it('does not post the interim answer again when the run ends without further text', async () => {
    expect(await render([...held, { type: 'done', terminationReason: 'normal' }])).toEqual([{ markdown: 'build started' }]);
  });

  it('carries an interim answer that failed to send in the final reply', async () => {
    const send = vi.fn().mockRejectedValueOnce(new Error('send failed')).mockResolvedValue({ messageId: 'om_reply' });
    expect(await render([...held, { type: 'final_text', content: 'build passed' }, { type: 'done', terminationReason: 'normal' }], send))
      .toEqual([{ markdown: 'build started' }, { markdown: 'build started\n\nbuild passed' }]);
  });
});

describe.skipIf(process.platform === 'win32')('hosted CoT replay', () => {
  const done: AgentEvent = { type: 'done', terminationReason: 'normal' };

  beforeEach(async () => {
    const dir = await mkdtemp(join(tmpdir(), 'interim-'));
    const restore = isolateRunHosts(dir);
    return async () => {
      await restore();
      await rm(dir, { recursive: true, force: true });
    };
  });

  it('rebuilds progress, suppresses only delivered events and preserves identical later answers', async () => {
    const key = newRunHostKey();
    expect(await render([...held, done], undefined, key)).toEqual([{ markdown: 'build started' }]);
    expect(await render([...held, done], undefined, key)).toEqual([]);
    expect(await render([...held, ...held, { type: 'final_text', content: 'passed' }, done], undefined, key))
      .toEqual([{ markdown: 'build started' }, { markdown: 'passed' }]);
    expect(await render([...held, ...held, done], undefined, key)).toEqual([]);
    expect(await render([{ type: 'interim_answer', content: 'changed' }, done], undefined, key))
      .toEqual([{ markdown: 'changed' }]);
    expect(await render([...held, done], undefined, newRunHostKey())).toEqual([{ markdown: 'build started' }]);
    removeRunHost(key);
    expect(await render([...held, done], undefined, key)).toEqual([{ markdown: 'build started' }]);
  });

  it('does not checkpoint a failed interim send', async () => {
    const key = newRunHostKey();
    const send = vi.fn().mockRejectedValueOnce(new Error('send failed')).mockResolvedValue({ messageId: 'om_reply' });
    await render([...held, done], send, key);
    expect(await render([...held, done], undefined, key)).toEqual([{ markdown: 'build started' }]);
  });
});
