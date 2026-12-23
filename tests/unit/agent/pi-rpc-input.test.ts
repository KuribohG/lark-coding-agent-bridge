import { PassThrough } from 'node:stream';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { PiRpcInput } from '../../../src/agent/pi/rpc-input';

afterEach(() => vi.useRealTimers());

function reattach() {
  const stdin = new PassThrough();
  const written: Array<{ id: string; type: string }> = [];
  stdin.on('data', chunk => written.push(JSON.parse(chunk.toString())));
  const input = new PiRpcInput(stdin, 100);
  input.restore([
    JSON.stringify({ type: 'prompt', id: 'prompt:initial', message: 'start' }),
    JSON.stringify({ type: 'steer', id: 'msg:im-1', message: 'previous' }),
  ]);
  return { input, written };
}

describe('Pi steering receipts after reattachment', () => {
  it.each([[true, 'accepted'], [false, 'inactive']] as const)(
    'recovers only the matching steer response (success=%s)', async (success, status) => {
      const { input, written } = reattach();
      const duplicate = input.steer('again', 'im-1');
      input.receive({ type: 'response', command: 'steer', id: 'msg:other', success: !success });
      input.receive({ type: 'response', command: 'prompt', id: 'msg:im-1', success: !success });
      input.receive({ type: 'response', command: 'steer', id: 'msg:im-1', success });
      expect(await duplicate).toBe(status);
      expect(await input.steer('changed', 'im-1')).toBe(status);
      expect(written.map(command => command.type)).toEqual(['get_state']);
      input.close();
    },
  );

  it('keeps an unanswered write uncertain without sending again, then accepts a late receipt', async () => {
    vi.useFakeTimers();
    const { input, written } = reattach();
    const duplicate = input.steer('again', 'im-1');
    await vi.advanceTimersByTimeAsync(100);
    expect(await duplicate).toBe('unknown');
    input.receive({ type: 'response', command: 'steer', id: 'msg:im-1', success: true });
    expect(await input.steer('again', 'im-1')).toBe('accepted');
    expect(written.map(command => command.type)).toEqual(['get_state']);
    input.close();
  });
});

describe('Pi state timeout on reattachment', () => {
  it.each(['late state', 'agent_start'] as const)('recovers with %s after a missing state reply', async signal => {
    vi.useFakeTimers();
    const { input, written } = reattach();
    const first = input.steer('first', 'im-2');
    await vi.advanceTimersByTimeAsync(5_000);
    expect(await first).toBe('unknown');
    expect(written.map(command => command.type)).toEqual(['get_state']);

    input.receive(signal === 'agent_start' ? { type: 'agent_start' } : {
      id: written[0]!.id, type: 'response', command: 'get_state', success: true, data: { isStreaming: true },
    });
    const next = input.steer('second', 'im-3');
    expect(written.map(command => command.type)).toEqual(['get_state', 'steer']);
    input.receive({ type: 'response', command: 'steer', id: 'msg:im-3', success: true });
    expect(await next).toBe('accepted');
    input.receive({ type: 'agent_settled' });
    expect(await input.steer('too late', 'im-4')).toBe('inactive');
    input.close();
  });
});
