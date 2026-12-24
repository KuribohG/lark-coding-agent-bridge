import { readFile } from 'node:fs/promises';
import { log } from '../core/logger';
import { writeFileAtomic } from '../platform/atomic-write';
import type { AgentEntry } from './agent-entry';

/** What the queue reads of an input; a channel queues its own message type on top of this. */
export interface PendingItem {
  messageId: string;
  content: string;
  /** Routing metadata is set by the bridge command handler, never parsed from message text. */
  agentEntry?: AgentEntry;
}

interface PendingEntry<M> {
  messages: M[];
  timer?: NodeJS.Timeout;
  queuedAt: number;
}

/** A handler handing off to a journal can retain its batch until acknowledge() commits the removal. */
export type FlushHandler<M> = (scope: string, batch: M[], retain: () => void) => void;

const MAX_MESSAGES_PER_SCOPE = 100;
export const MAX_PENDING_CHARS_PER_SCOPE = 200_000;
const MAX_BATCH_WAIT_MS = 5_000;
/** Queued messages are persisted whole; writes are coalesced instead of rewriting the file on every push. */
const PERSIST_DELAY_MS = 100;

interface PersistedPendingEntry<M> {
  scope: string;
  queuedAt: number;
  messages: M[];
}

/**
 * Per-scope debounce queue of a channel's inputs. `scope` is the session scope
 * string. Accumulates messages within the same scope inside a quiet window, then
 * flushes as a single batch.
 *
 * `block(scope)` pauses the debounce timer while an agent run is active on
 * that scope — pushed messages still accumulate but no flush fires until
 * `unblock(scope)`, which arms a fresh quiet window.
 *
 * Commands should bypass this queue — they're cheap and should be responsive.
 */
export class PendingQueue<M extends PendingItem = PendingItem> {
  private readonly map = new Map<string, PendingEntry<M>>();
  private readonly blocked = new Set<string>();
  private readonly delayMs: () => number;
  private readonly onFlush: FlushHandler<M>;
  private readonly path: string | undefined;
  private saving: Promise<void> = Promise.resolve();
  private dirty = false;
  private persistTimer?: NodeJS.Timeout;
  private loadedFromDisk = false;
  private loadError: unknown;
  private persistenceError: unknown;
  private detached = false;
  private retiring = false;
  private writesHeld = false;

  constructor(
    delayMs: number | (() => number),
    onFlush: FlushHandler<M>,
    path?: string,
    /** Whether a persisted item still has the channel's shape; others are dropped on load. */
    private readonly accepts: (item: PendingItem) => boolean = () => true,
  ) {
    this.delayMs = typeof delayMs === 'number' ? () => delayMs : delayMs;
    this.onFlush = onFlush;
    this.path = path;
  }

  async load(): Promise<void> {
    if (!this.path) return;
    try {
      const raw = JSON.parse(await readFile(this.path, 'utf8')) as unknown;
      if (!Array.isArray(raw)) throw new Error('pending queue must be an array');
      for (const value of raw) {
        const entry = this.normalizePersistedEntry(value);
        if (!entry) continue;
        this.prepend(entry.scope, entry);
      }
      this.loadedFromDisk = true;
      log.info('queue', 'loaded', {
        scopes: this.map.size,
        messages: [...this.map.values()].reduce((total, entry) => total + entry.messages.length, 0),
      });
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code !== 'ENOENT') {
        this.loadError = err;
        this.suspend();
        log.fail('queue', err, { step: 'load' });
        throw err;
      }
    }
    this.loadError = undefined;
  }

  /** Input received while the previous writer was draining follows the saved batch. */
  private prepend(scope: string, entry: PendingEntry<M>): void {
    const existing = this.map.get(scope);
    if (!existing) {
      this.map.set(scope, { messages: [...entry.messages], queuedAt: entry.queuedAt });
      return;
    }
    const known = new Set(entry.messages.map(message => this.inputKey(message)));
    existing.messages = [...entry.messages, ...existing.messages.filter(message => !known.has(this.inputKey(message)))];
    existing.queuedAt = Math.min(existing.queuedAt, entry.queuedAt);
  }

  resume(): void {
    if (!this.loadedFromDisk || this.loadError || this.writesHeld || this.detached) return;
    this.loadedFromDisk = false;
    for (const [scope, entry] of this.map) {
      if (!this.blocked.has(scope) && entry.messages.length > 0) {
        entry.timer = this.armTimer(scope, entry);
      }
    }
  }

  async reload(): Promise<void> {
    await this.load();
    this.writesHeld = false;
    // The merge may have changed what the file has to hold, so the next write is not skipped as unchanged.
    this.dirty = true;
    await this.flushPersistence();
  }

  suspend(): void {
    this.loadedFromDisk = true;
    for (const entry of this.map.values()) {
      if (entry.timer) clearTimeout(entry.timer);
      entry.timer = undefined;
    }
  }

  detach(): void {
    this.detached = true;
    this.suspend();
  }

  /** Keep the old writer available until the replacement has read and
   * persisted both queues. Neither queue dispatches during the handoff. */
  async retire(replacement?: PendingQueue<M>): Promise<void> {
    this.suspend();
    this.retiring = true;
    try {
      await this.flushPersistence();
      if (replacement) {
        if (!this.path) {
          for (const [scope, entry] of this.map) replacement.prepend(scope, entry);
        }
        try {
          await replacement.reload();
        } catch (error) {
          // One transient read error need not discard a live connection.
          if (!replacement.writesHeld || (error as NodeJS.ErrnoException).code !== 'EIO') throw error;
          await replacement.reload();
        }
      }
      this.detach();
    } catch (error) {
      if (replacement) {
        // The candidate may already have accepted input, including while
        // the final write was in flight. Freeze it before taking that input
        // back. Both batches have passed admission independently.
        replacement.detach();
        await replacement.saving;
        for (const [scope, incoming] of replacement.map) {
          const entry = this.map.get(scope);
          if (!entry) {
            this.map.set(scope, { queuedAt: incoming.queuedAt, messages: [...incoming.messages] });
            continue;
          }
          const known = new Set(entry.messages.map(message => this.inputKey(message)));
          entry.messages.push(...incoming.messages.filter(message => !known.has(this.inputKey(message))));
          entry.queuedAt = Math.min(entry.queuedAt, incoming.queuedAt);
        }
        this.dirty = true;
        await this.flushPersistence();
      }
      throw error;
    } finally {
      this.retiring = false;
    }
  }

  /** A supervisor can complete the file handoff before disconnecting the old
   * channel. Standalone replacements still load it when they take over. */
  async finishTakeover(): Promise<void> {
    if (this.writesHeld) await this.reload();
    else await this.flushPersistence();
  }

  holdPersistence(): void {
    this.writesHeld = true;
  }

  push(scope: string, msg: M): number | undefined {
    if (this.retiring || this.detached) return undefined;
    const existing = this.map.get(scope);
    if (existing) {
      if (
        existing.messages.length >= MAX_MESSAGES_PER_SCOPE ||
        pendingChars(existing.messages) + msg.content.length > MAX_PENDING_CHARS_PER_SCOPE
      ) {
        log.warn('queue', 'full', {
          scope,
          queued: existing.messages.length,
          chars: pendingChars(existing.messages),
        });
        return undefined;
      }
      if (existing.timer) clearTimeout(existing.timer);
      existing.messages.push(msg);
      existing.timer = this.blocked.has(scope) || this.loadedFromDisk
        ? undefined
        : this.armTimer(scope, existing);
      this.schedulePersist();
      return existing.messages.length;
    }
    if (msg.content.length > MAX_PENDING_CHARS_PER_SCOPE) {
      log.warn('queue', 'full', { scope, queued: 0, chars: msg.content.length });
      return undefined;
    }
    const entry: PendingEntry<M> = {
      messages: [msg],
      queuedAt: Date.now(),
    };
    this.map.set(scope, {
      ...entry,
      timer: this.blocked.has(scope) || this.loadedFromDisk
        ? undefined
        : this.armTimer(scope, entry),
    });
    this.schedulePersist();
    return 1;
  }

  canCancel(): boolean {
    return !this.retiring && !this.detached && !this.writesHeld && !this.loadError;
  }

  cancel(scope: string): M[] {
    if (this.retiring || this.detached) return [];
    const entry = this.map.get(scope);
    if (!entry) return [];
    if (entry.timer) clearTimeout(entry.timer);
    this.map.delete(scope);
    this.schedulePersist();
    return entry.messages;
  }

  protected inputKey(message: M): string { return message.messageId; }

  /** A durable journal owns these inputs, including any overlap left by a crash. */
  protected async acknowledgeKeys(scope: string, owned: ReadonlySet<string>): Promise<void> {
    if (this.detached || this.retiring || this.writesHeld) throw new Error('Pending queue is not writable');
    this.discardKeys(scope, owned);
    // A concurrent cancellation may already have removed the in-memory copy.
    await this.flushPersistence();
  }

  /** Also used for a paused replacement before it owns persistence. */
  protected discardKeys(scope: string, owned: ReadonlySet<string>): void {
    const entry = this.map.get(scope);
    if (entry) {
      const remaining = entry.messages.filter(message => !owned.has(this.inputKey(message)));
      if (remaining.length === 0) this.cancel(scope);
      else if (remaining.length !== entry.messages.length) {
        entry.messages = remaining;
        this.schedulePersist();
      }
    }
  }

  /** Messages received but not yet handed to a run, across all scopes. */
  queuedMessageCount(): number {
    let count = 0;
    for (const entry of this.map.values()) count += entry.messages.length;
    return count;
  }

  hasWork(scope: string): boolean {
    return this.blocked.has(scope) || this.map.has(scope);
  }

  isBlocked(scope: string): boolean {
    return this.blocked.has(scope);
  }

  cancelAll(): void {
    for (const entry of this.map.values()) {
      if (entry.timer) clearTimeout(entry.timer);
    }
    this.map.clear();
    this.blocked.clear();
    this.schedulePersist();
  }

  /** Pause the debounce timer; pushed messages keep accumulating. */
  block(scope: string): void {
    if (this.blocked.has(scope)) return;
    this.blocked.add(scope);
    const entry = this.map.get(scope);
    if (entry) entry.queuedAt = Date.now();
    if (entry?.timer) {
      clearTimeout(entry.timer);
      entry.timer = undefined;
    }
    log.info('queue', 'blocked', { scope, queued: entry?.messages.length ?? 0 });
  }

  /** Resume the debounce timer; arms a fresh quiet window if anything queued. */
  unblock(scope: string): void {
    if (!this.blocked.has(scope)) return;
    this.blocked.delete(scope);
    const entry = this.map.get(scope);
    if (entry) entry.queuedAt = Date.now();
    log.info('queue', 'unblocked', { scope, queued: entry?.messages.length ?? 0 });
    if (!entry || entry.messages.length === 0) return;
    if (entry.timer) clearTimeout(entry.timer);
    if (this.loadedFromDisk) {
      entry.timer = undefined;
      return;
    }
    entry.timer = this.armTimer(scope, entry);
  }

  async flushPersistence(): Promise<void> {
    if (this.detached) return;
    if (this.loadError) throw this.loadError;
    if (this.persistTimer) { clearTimeout(this.persistTimer); this.persistTimer = undefined; }
    this.writeNow();
    await this.saving;
    if (this.persistenceError) throw this.persistenceError;
  }

  private armTimer(scope: string, entry: PendingEntry<M>): NodeJS.Timeout {
    const quietWindow = Math.max(0, this.delayMs());
    const maxWaitRemaining = Math.max(0, MAX_BATCH_WAIT_MS - (Date.now() - entry.queuedAt));
    return setTimeout(() => this.flushScope(scope), Math.min(quietWindow, maxWaitRemaining));
  }

  private flushScope(scope: string): void {
    const entry = this.map.get(scope);
    if (!entry) return;
    entry.timer = undefined;
    // Command entries get their own turn, keeping their capabilities out of direct-message batches.
    const isDirect = (message: M) => !message.agentEntry || message.agentEntry.kind === 'direct';
    const boundary = entry.messages[0] && !isDirect(entry.messages[0]) ? 1
      : entry.messages.findIndex(message => !isDirect(message));
    // Two independently admitted queues may exceed the per-scope character
    // budget after takeover. Preserve the remainder for the next turn.
    const end = boundary < 0 ? entry.messages.length : boundary;
    let count = 0, chars = 0;
    while (count < end) {
      chars += entry.messages[count]!.content.length;
      if (count && chars > MAX_PENDING_CHARS_PER_SCOPE) break;
      count++;
    }
    const batch = entry.messages.slice(0, count);
    let retained = false;
    try {
      this.onFlush(scope, batch, () => { retained = true; });
    } catch (err) {
      log.fail('queue', err, { scope, batchSize: batch.length });
    } finally {
      if (!retained && this.map.get(scope) === entry) {
        entry.messages.splice(0, count);
        if (entry.messages.length === 0) this.map.delete(scope);
        this.schedulePersist();
      }
      if (this.map.get(scope) === entry && !entry.timer && !this.blocked.has(scope) && !this.loadedFromDisk) {
        entry.timer = this.armTimer(scope, entry);
      }
    }
  }

  private schedulePersist(): void {
    if (this.detached || this.writesHeld) return;
    if (!this.path) return;
    this.dirty = true;
    if (this.loadError || this.persistTimer) return;
    this.persistTimer = setTimeout(() => { this.persistTimer = undefined; this.writeNow(); }, PERSIST_DELAY_MS);
    this.persistTimer.unref();
  }

  private writeNow(): void {
    if (this.detached || this.writesHeld || this.loadError) return;
    const path = this.path;
    if (!path) return;
    this.saving = this.saving
      .then(async () => {
        while (this.dirty && !this.loadError && !this.detached && !this.writesHeld) {
          this.dirty = false;
          const payload: PersistedPendingEntry<M>[] = [...this.map.entries()]
            .filter(([, entry]) => entry.messages.length > 0)
            .map(([scope, entry]) => ({
              scope,
              queuedAt: entry.queuedAt,
              messages: entry.messages,
            }));
          await writeFileAtomic(path, `${JSON.stringify(payload)}\n`, { mode: 0o600, directorySync: 'if-supported' });
          this.persistenceError = undefined;
        }
      })
      .catch((err: unknown) => {
        this.dirty = true;
        this.persistenceError = err;
        log.fail('queue', err, { step: 'persist' });
      });
  }

  private normalizePersistedEntry(value: unknown): PersistedPendingEntry<M> | undefined {
    if (!value || typeof value !== 'object') return undefined;
    const raw = value as Partial<PersistedPendingEntry<M>>;
    if (typeof raw.scope !== 'string' || raw.scope.length === 0 || !Array.isArray(raw.messages)) {
      return undefined;
    }
    const messages = raw.messages.filter((message): message is M => (
      Boolean(message) &&
      typeof message === 'object' &&
      typeof (message as PendingItem).messageId === 'string' &&
      typeof (message as PendingItem).content === 'string' &&
      this.accepts(message)
    ));
    if (messages.length === 0) return undefined;
    return {
      scope: raw.scope,
      queuedAt: Number.isFinite(raw.queuedAt) ? raw.queuedAt! : Date.now(),
      // Admission limits apply to push, never to inputs already accepted by
      // either writer before the handoff merged their queues.
      messages,
    };
  }
}

function pendingChars(messages: readonly PendingItem[]): number {
  return messages.reduce((total, message) => total + message.content.length, 0);
}
