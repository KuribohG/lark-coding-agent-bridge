import { PassThrough } from 'node:stream';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { PiRpcInput } from '../../../src/agent/pi/rpc-input';

afterEach(() => vi.useRealTimers());

function reattach() {
  const stdin = new PassThrough();
  const written: Array<{ id: string; type: string }> = [];
  stdin.on('data', chunk => written.push(JSON.parse(chunk.toString())));
  const input = new PiRpcInput(stdin, 100);
  input.restore([JSON.stringify({ type: 'steer', id: 'msg:im-1', message: 'previous' })]);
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
