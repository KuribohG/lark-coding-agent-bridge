import type { NormalizedMessage } from '@larksuite/channel';
import { randomUUID } from 'node:crypto';
import type { AgentEntry } from '../../runtime/agent-entry';
import { PendingQueue as InputQueue, type FlushHandler as InputFlushHandler } from '../../runtime/pending-queue';

export { MAX_PENDING_CHARS_PER_SCOPE } from '../../runtime/pending-queue';

/** Routing metadata is set by the bridge command handler, never parsed from message text. */
export type PendingMessage = NormalizedMessage & { agentEntry?: AgentEntry; bridgeInputId?: string; arrivalSequence?: number };

// Shared across overlapping channel connections. Both persisted queues and
// interrupted turns can be joined by new input after a process restart.
let lastArrival = 0;

export function nextArrivalSequence(): number {
  return ++lastArrival;
}

function sequence(message: Partial<PendingMessage>): number {
  const value = message.arrivalSequence;
  return value !== undefined && Number.isSafeInteger(value) && value > 0 ? value : 0;
}

export function restoreLarkMessage(item: Partial<PendingMessage>): boolean {
  if (typeof item.chatId !== 'string') return false;
  lastArrival = Math.max(lastArrival, sequence(item));
  return true;
}

export function compareLarkMessages(left: PendingMessage, right: PendingMessage): number {
  const leftTime = Number.isFinite(left.createTime) ? left.createTime : 0;
  const rightTime = Number.isFinite(right.createTime) ? right.createTime : 0;
  // Older journals lack the field. Stable sort preserves their recorded order.
  return leftTime - rightTime || sequence(left) - sequence(right);
}

export type FlushHandler = InputFlushHandler<PendingMessage>;

/**
 * An input the bridge makes itself (card click, late question answer) rather
 * than receives. `anchor.messageId` is the Lark message it came from: the turn
 * replies to, reacts on and reports that id, so it must be a real message —
 * keys that only tell inputs apart belong elsewhere.
 */
export function bridgeInput(
  anchor: Pick<NormalizedMessage, 'messageId' | 'chatId' | 'chatType' | 'threadId' | 'senderId' | 'senderName'>,
  content: string,
): PendingMessage {
  return {
    bridgeInputId: randomUUID(),
    messageId: anchor.messageId, chatId: anchor.chatId, chatType: anchor.chatType,
    threadId: anchor.threadId, senderId: anchor.senderId, senderName: anchor.senderName,
    content, rawContentType: 'card_action', resources: [], mentions: [], mentionAll: false, mentionedBot: false,
    createTime: Date.now(), arrivalSequence: nextArrivalSequence(),
  };
}

/**
 * The Lark input queue: scopes are `chatId` for p2p / regular group and
 * `chatId:threadId` for topic groups.
 */
export class PendingQueue extends InputQueue<PendingMessage> {
  constructor(delayMs: number | (() => number), onFlush: FlushHandler, path?: string) {
    super(delayMs, onFlush, path, restoreLarkMessage);
  }

  private readonly settled = new Map<string, Set<string>>();

  private ownedKeys(messages: readonly PendingMessage[], followups?: readonly { id: string }[]): Set<string> {
    const owned = new Set(messages.map(message => this.inputKey(message)));
    // A text answer is recorded as a synthetic prompt, but a second connection can
    // queue the original IM. Even a pending receipt rules out automatic redelivery.
    for (const input of followups ?? []) owned.add(`message:${input.id}`);
    return owned;
  }

  acknowledge(scope: string, messages: readonly PendingMessage[], followups?: readonly { id: string }[]): Promise<void> {
    return this.acknowledgeKeys(scope, this.ownedKeys(messages, followups));
  }

  /** The previous channel is about to retire the only journal copy. Remove
   * duplicates already staged here and remember the keys for late callbacks. */
  async rememberSettled(scope: string, messages: readonly PendingMessage[], followups?: readonly { id: string }[]): Promise<void> {
    const owned = this.ownedKeys(messages, followups);
    const known = this.settled.get(scope) ?? new Set<string>();
    for (const key of owned) known.add(key);
    this.settled.set(scope, known);
    this.discardKeys(scope, owned);
    await this.flushPersistence();
  }

  wasSettled(scope: string, message: PendingMessage): boolean {
    return this.settled.get(scope)?.has(this.inputKey(message)) ?? false;
  }

  forgetSettled(): void {
    this.settled.clear();
  }

  override inputKey(message: PendingMessage): string {
    if (message.agentEntry?.kind === 'workflow') return `workflow:${message.messageId}`;
    if (message.bridgeInputId) return `bridge:${message.bridgeInputId}`;
    // Older card inputs only recorded the shared reply anchor and the click itself.
    if (message.rawContentType === 'card_action') {
      return JSON.stringify([message.messageId, message.senderId, message.createTime, message.content]);
    }
    return `message:${message.messageId}`;
  }
}
