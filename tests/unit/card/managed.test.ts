import { createProfileChannel } from '../../../src/channels/lark/sdk';
import { describe, expect, it, vi } from 'vitest';
import { sendManagedCard, updateManagedCard } from '../../../src/card/managed.js';

describe('managed card sending', () => {
  it('falls back to sending the raw card when the card_id message is rejected', async () => {
    const channel = {
      createCard: vi.fn(async () => ({ cardId: 'card_1' })),
      send: vi.fn()
        .mockRejectedValueOnce(new Error('cardid is invalid'))
        .mockResolvedValueOnce({ messageId: 'om_raw' }),
    };

    const result = await sendManagedCard(
      channel as never,
      'oc_chat',
      { type: 'template', data: { template_id: 'tpl' } },
      { replyTo: 'om_parent', replyInThread: true },
    );

    expect(result).toEqual({ messageId: 'om_raw', cardId: 'card_1' });
    expect(channel.send).toHaveBeenNthCalledWith(
      1,
      'oc_chat',
      { cardId: 'card_1' },
      { replyTo: 'om_parent', replyInThread: true },
    );
    expect(channel.send).toHaveBeenNthCalledWith(
      2,
      'oc_chat',
      { card: { type: 'template', data: { template_id: 'tpl' } } },
      { replyTo: 'om_parent', replyInThread: true },
    );
  });

  it('updates card-id managed messages by card id', async () => {
    const channel = {
      createCard: vi.fn(async () => ({ cardId: 'card_normal' })),
      send: vi.fn(async () => ({ messageId: 'om_normal' })),
      updateCardById: vi.fn(async () => {}),
      updateCard: vi.fn(async () => {}),
    };

    await sendManagedCard(channel as never, 'oc_chat', { body: 'form' });
    await updateManagedCard(channel as never, 'om_normal', { body: 'cancelled' });

    expect(channel.updateCardById).toHaveBeenCalledWith('card_normal', { body: 'cancelled' }, 1);
    expect(channel.updateCard).not.toHaveBeenCalled();
  });

  it('updates raw-card fallback messages by message id', async () => {
    const channel = {
      createCard: vi.fn(async () => ({ cardId: 'card_raw' })),
      send: vi.fn()
        .mockRejectedValueOnce(new Error('cardid is invalid'))
        .mockResolvedValueOnce({ messageId: 'om_raw_update' }),
      updateCardById: vi.fn(async () => {}),
      updateCard: vi.fn(async () => {}),
    };

    await sendManagedCard(channel as never, 'oc_chat', { body: 'form' });
    await updateManagedCard(channel as never, 'om_raw_update', { body: 'cancelled' });

    expect(channel.updateCard).toHaveBeenCalledWith('om_raw_update', { body: 'cancelled' });
    expect(channel.updateCardById).not.toHaveBeenCalled();
  });
});

describe('ambiguous managed card delivery', () => {
  it.each(['timeout', 'connection reset', 'missing receipt'])('does not resend after %s', async failure => {
    const delivered: unknown[] = [];
    const channel = {
      createCard: async () => ({ cardId: 'card_1' }),
      async send(_to: string, input: unknown) {
        delivered.push(input);
        if (failure === 'missing receipt') return { messageId: '' };
        throw new Error(failure);
      },
    };
    await expect(sendManagedCard(channel as never, 'oc_chat', {})).rejects.toThrow();
    expect(delivered).toEqual([{ cardId: 'card_1' }]);
  });

  it.each([false, true])('keeps a single UUID through SDK retries (reply=%s)', async reply => {
    const requests: Record<string, unknown>[] = [];
    const channel = sdkFixture(data => {
      requests.push(data);
      return requests.length === 1 ? {} : { message_id: 'om_confirmed' };
    });
    const result = await sendManagedCard(channel, 'oc_chat', {}, reply ? { replyTo: 'om_root' } : {});
    expect(result.messageId).toBe('om_confirmed');
    expect(requests).toHaveLength(2);
    expect(requests[0]!.uuid).toEqual(expect.any(String));
    expect(requests[1]!.uuid).toBe(requests[0]!.uuid);
  });

  it('does not switch card formats when the SDK loses a receipt then gets a definite rejection', async () => {
    const requests: Record<string, unknown>[] = [];
    const channel = sdkFixture(data => {
      requests.push(data);
      if (requests.length === 1) return {};
      throw Object.assign(new Error('rejected'), { response: { status: 400 } });
    });
    await expect(sendManagedCard(channel, 'oc_chat', {})).rejects.toThrow();
    expect(requests).toHaveLength(2);
    expect(requests[1]!.content).toEqual(requests[0]!.content);
  });
});

function sdkFixture(send: (data: Record<string, unknown>) => object) {
  const httpInstance = {
    async post() { return { code: 0, tenant_access_token: 'fake', expire: 7200 }; },
    async request(config: { url: string; data: Record<string, unknown> }) {
      if (config.url.endsWith('/open-apis/cardkit/v1/cards')) return { code: 0, data: { card_id: 'test_card' } };
      if (config.url.includes('/open-apis/im/v1/messages')) return { code: 0, data: send(config.data) };
      throw new Error('Unexpected request');
    },
  };
  return createProfileChannel({ accounts: { app: { id: 'cli_test', tenant: 'feishu' } } } as never,
    { network: { httpInstance, agent: {} } } as never, 'test-secret');
}
