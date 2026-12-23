import { AsyncLocalStorage } from 'node:async_hooks';
import { randomUUID } from 'node:crypto';
import type { LarkChannel, SendOptions } from '@larksuite/channel';

/** The server may have committed the message. Callers must not send another form of it. */
export class UnconfirmedCardDelivery extends Error {
  constructor(cause: unknown) {
    super('无法确认卡片是否已送达。', { cause });
  }
}

function definitelyRejected(error: unknown): boolean {
  if (!error || typeof error !== 'object') return false;
  const raw = error as {
    code?: unknown; message?: unknown; status?: number; data?: { code?: unknown };
    response?: { status?: number; data?: { code?: unknown } };
  };
  const status = raw.response?.status ?? raw.status;
  if (status !== undefined) return status >= 400 && status < 500 && status !== 408;
  const code = raw.response?.data?.code ?? raw.data?.code ?? raw.code;
  // The raw API sees platform codes before the channel SDK classifies them.
  if (typeof code === 'number') return [230001, 230002, 230011, 230017, 230020, 99991400, 99991401].includes(code);
  if (typeof code === 'string') return ['format_error', 'permission_denied', 'target_revoked', 'rate_limited'].includes(code);
  return raw.message === 'cardid is invalid';
}

type MessageMethod = (request: { data: Record<string, unknown> }, options?: unknown) =>
  Promise<{ data?: { message_id?: string } }>;
type MessageApi = Partial<Record<'create' | 'reply', MessageMethod>>;
interface Delivery {
  api?: MessageApi;
  uuid: string;
  uncertain?: 'create' | 'reply';
}
const current = new AsyncLocalStorage<Delivery>();
const wrapped = new WeakSet<MessageApi>();

// SendOptions has no uuid. Inject it below the SDK's retry loop, only for the
// single interactive message in this async context. Other sends pass through.
function installCardUuid(api: MessageApi): void {
  if (wrapped.has(api)) return;
  for (const method of ['create', 'reply'] as const) {
    const send = api[method];
    if (!send) continue;
    api[method] = async (request, options) => {
      const delivery = current.getStore();
      if (delivery?.api !== api || request.data?.msg_type !== 'interactive') return send.call(api, request, options);
      if (delivery.uncertain && delivery.uncertain !== method) {
        throw new UnconfirmedCardDelivery('Cannot change target after a missing receipt');
      }
      try {
        const response = await send.call(api, { ...request, data: { ...request.data, uuid: delivery.uuid } }, options);
        if (!response?.data?.message_id?.trim()) delivery.uncertain = method;
        return response;
      } catch (err) {
        if (!definitelyRejected(err)) delivery.uncertain = method;
        throw err;
      }
    };
  }
  wrapped.add(api);
}

/** One sender per logical card, including any explicitly rejected card-id attempt. */
export function cardSender(channel: LarkChannel, recipient: string, opts?: SendOptions) {
  const api = channel.rawClient?.im?.v1?.message as unknown as MessageApi | undefined;
  if (api) installCardUuid(api);
  const delivery: Delivery = { api, uuid: randomUUID() };
  return (input: { cardId: string } | { card: object }) => current.run(delivery, async () => {
    try {
      const result = await channel.send(recipient, input, opts);
      if (!result?.messageId?.trim()) throw new Error('Missing card message receipt');
      return result;
    } catch (err) {
      // A later rejection does not resolve an earlier ambiguous attempt.
      if (delivery.uncertain || !definitelyRejected(err)) throw new UnconfirmedCardDelivery(err);
      throw err;
    }
  });
}
