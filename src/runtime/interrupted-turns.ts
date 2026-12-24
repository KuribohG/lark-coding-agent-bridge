import { mkdir, readFile } from 'node:fs/promises';
import { dirname } from 'node:path';
import { log } from '../core/logger';
import { FollowupPersistenceError, type FollowupRecorder } from './followup';
import { writeFileAtomic } from '../platform/atomic-write';

/** What the journal reads of an input; a channel records its own message type on top of this. */
export interface TurnInput {
  messageId: string;
  content: string;
}

/** Replays per input, so a turn that kills the bridge cannot restart it forever. */
export const MAX_RESUME_ATTEMPTS = 3;
/** Older turns are reported instead of replayed: the conversation has likely moved on. */
export const MAX_RESUME_AGE_MS = 24 * 60 * 60_000;

interface FollowupState<M> {
  /** Transport identity, which can differ from the Lark message the answer replies to. */
  id: string;
  status: 'pending' | 'unknown' | 'accepted';
  /** Only accepted input moves into the replayable messages array. */
  message?: M;
}

export interface InterruptedTurn<M extends TurnInput = TurnInput> {
  scope: string;
  /** Input delivered to the native run: the flushed batch plus accepted follow-ups. */
  messages: M[];
  followups?: FollowupState<M>[];
  /** Run host keeping the native process alive; a live or finished host is reattached instead of replayed. */
  hostKey?: string;
  /** Stop requested before reattachment, while the old host still needs reconciliation. */
  cancelRequested?: boolean;
  /** When the original input first started running; replays keep it. */
  startedAt: number;
  /** Replays already started for this input. */
  attempts: number;
}

/**
 * Conversation turns that have started but not settled, persisted so a bridge
 * that dies mid-run can replay them on its next start. A turn leaves the
 * journal when it ends for any reason other than bridge shutdown.
 */
export class InterruptedTurns<M extends TurnInput = TurnInput> {
  private readonly turns = new Map<string, InterruptedTurn<M>>();
  private writes: Promise<void> = Promise.resolve();
  private detached = false;
  private dirty = false;
  private readonly ending = new WeakSet<InterruptedTurn<M>>();

  constructor(
    private readonly path?: string,
    /** Whether a recorded input still has the channel's shape; others are dropped on load. */
    private readonly accepts: (input: TurnInput) => boolean = () => true,
  ) {}

  /** Returns the turns a previous process left unfinished; they stay recorded until replayed or ended. */
  async load(): Promise<InterruptedTurn<M>[]> {
    if (!this.path) return [];
    try {
      const raw = JSON.parse(await readFile(this.path, 'utf8')) as { version?: unknown; turns?: unknown };
      if (raw.version !== 1 || !Array.isArray(raw.turns)) return [];
      for (const value of raw.turns) {
        const turn = this.normalizeTurn(value);
        if (turn) this.turns.set(turn.scope, turn);
      }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT' && !(error instanceof SyntaxError)) throw error;
    }
    return [...this.turns.values()].map(turn => structuredClone(turn));
  }

  /** Resolves once the record is durable, so the run never starts unrecorded. */
  begin(turn: Omit<InterruptedTurn<M>, 'startedAt' | 'attempts'> & Partial<Pick<InterruptedTurn<M>, 'startedAt' | 'attempts'>>): Promise<void> {
    const staged = { ...turn, messages: [...turn.messages],
      startedAt: turn.startedAt ?? Date.now(), attempts: turn.attempts ?? 0 };
    return this.serialize(async () => {
      // Before rename the old host still owns this scope. After rename a
      // directory sync error must fail admission, but cancellation and later
      // snapshots must know which record is already visible.
      await this.writeSnapshot(new Map(this.turns).set(staged.scope, staged), () => {
        this.turns.set(staged.scope, staged);
        this.dirty = true;
      });
      this.turns.set(staged.scope, staged);
    });
  }

  /** Disable replay durably while retaining the identity of a possibly live host. */
  cancel(scope: string): Promise<string | undefined> {
    return this.serialize(async () => {
      const turn = this.turns.get(scope);
      if (turn && !turn.cancelRequested) {
        this.turns.set(scope, { ...turn, messages: [], followups: undefined, cancelRequested: true });
        this.dirty = true;
      }
      if (this.dirty) await this.writeSnapshot();
      return turn?.hostKey;
    });
  }

  /** Bind to the original turn, but never hold the journal writer while awaiting native input. */
  recordFollowup(scope: string, message: M, id = message.messageId): FollowupRecorder | undefined {
    const turn = this.turns.get(scope);
    if (!turn) return undefined;
    return async send => {
      if (this.detached) return 'cancelled';
      const input: FollowupState<M> = { id, status: 'pending', message };
      const prior = await this.serialize(async () => {
        if (this.turns.get(scope) !== turn) return 'queued';
        const followups = turn.followups ??= [];
        const known = followups.find(item => item.id === id);
        // A crash after staging may have lost a receipt. Never resubmit on that evidence.
        if (known && known.status !== 'accepted') return 'unknown';
        if (known || turn.messages.some(existing => existing.messageId === id)) {
          if (this.dirty) await this.confirm();
          return 'accepted';
        }
        followups.push(input);
        try { await this.writeSnapshot(); } catch (error) {
          followups.pop();
          throw new FollowupPersistenceError(false, error);
        }
        return undefined;
      });
      if (prior) return prior;
      if (this.detached) return 'cancelled';
      if (this.turns.get(scope) !== turn || this.ending.has(turn)) return 'queued';
      const result = await send();
      if (this.detached) {
        if (result === 'accepted') throw new FollowupPersistenceError(true);
        return result;
      }
      await this.serialize(async () => {
        // A completed or user-stopped turn is no longer replayable. Never append to its successor.
        if (this.turns.get(scope) !== turn) return;
        if (result === 'accepted') {
          input.status = 'accepted';
          delete input.message;
          // Distinct answers can share a real Lark reply anchor. Deduplicate by input id above.
          turn.messages.push(message);
          this.dirty = true;
          await this.confirm();
        } else {
          if (result === 'unknown') input.status = 'unknown';
          else turn.followups!.splice(turn.followups!.indexOf(input), 1);
          this.dirty = true;
          // Even if this write fails, pending input is never part of replay.
          await this.writeSnapshot().catch(error => log.warn('resume', 'persist-failed', { error: String(error) }));
        }
      });
      return result;
    };
  }

  private async confirm(): Promise<void> {
    try { await this.writeSnapshot(); } catch (error) { throw new FollowupPersistenceError(true, error); }
  }

  /** The native session already accepted this input. Keep it for retry if the write fails. */
  append(scope: string, message: M): Promise<void> {
    return this.serialize(async () => {
      const turn = this.turns.get(scope);
      if (!turn) return;
      if (!turn.messages.some(existing => existing.messageId === message.messageId)) {
        turn.messages.push(message);
        this.dirty = true;
      }
      if (this.dirty) await this.writeSnapshot();
    });
  }

  /** The caller owns host cleanup only after durable removal and before detachment. */
  async end(scope: string, beforeRemove?: (turn: InterruptedTurn<M>) => Promise<void> | undefined): Promise<boolean> {
    if (this.detached) return false;
    const turn = this.turns.get(scope);
    if (turn) this.ending.add(turn);
    await this.serialize(async () => {
      // A concurrent receipt can have changed this record since end() was
      // requested. Transfer ownership before publishing its removal.
      const current = this.turns.get(scope);
      if (current && beforeRemove) await beforeRemove(current);
      if (this.turns.delete(scope)) this.dirty = true;
      if (this.dirty) await this.writeSnapshot();
    });
    return !this.detached;
  }

  /** Drain prior writes and retry any unsaved accepted input or terminal removal. */
  flush(): Promise<void> {
    if (this.detached) return this.writes;
    return this.serialize(async () => {
      if (this.dirty) await this.writeSnapshot();
    });
  }

  /** Hands the file to the next channel; late settlements of old turns are not written. */
  detach(): void { this.detached = true; }

  private serialize<T>(operation: () => Promise<T>): Promise<T> {
    if (this.detached) return Promise.reject(new Error('Turn journal is detached'));
    const write = this.writes.then(operation);
    // Only the queue tail absorbs errors. Each caller receives its own write result.
    this.writes = write.then(() => {}, error => log.warn('resume', 'persist-failed', { error: String(error) }));
    return write;
  }

  private async writeSnapshot(turns = this.turns, published?: () => void): Promise<void> {
    if (this.path) {
      const payload = `${JSON.stringify({ version: 1, turns: [...turns.values()] })}\n`;
      await mkdir(dirname(this.path), { recursive: true, mode: 0o700 });
      await writeFileAtomic(this.path, payload, {
        mode: 0o600, directorySync: 'if-supported',
        rename: async (from, to, rename) => { await rename(from, to); published?.(); },
      });
    }
    this.dirty = false;
  }

  private normalizeTurn(value: unknown): InterruptedTurn<M> | undefined {
    if (!value || typeof value !== 'object') return undefined;
    const raw = value as Partial<InterruptedTurn<M>>;
    if (typeof raw.scope !== 'string' || !raw.scope || !Array.isArray(raw.messages)) return undefined;
    const isMessage = (message: M | undefined): message is M => !!message && typeof message === 'object'
      && typeof message.messageId === 'string' && typeof message.content === 'string' && this.accepts(message);
    const messages = raw.messages.filter(isMessage);
    const followups = Array.isArray(raw.followups) ? raw.followups.filter(input =>
      input && typeof input.id === 'string' && input.id && (input.status === 'accepted'
        || ((input.status === 'pending' || input.status === 'unknown') && isMessage(input.message)))) : [];
    if (messages.length === 0 && raw.cancelRequested !== true) return undefined;
    return {
      scope: raw.scope,
      messages,
      ...(followups.length ? { followups } : {}),
      ...(typeof raw.hostKey === 'string' && raw.hostKey ? { hostKey: raw.hostKey } : {}),
      ...(raw.cancelRequested === true ? { cancelRequested: true } : {}),
      startedAt: Number.isFinite(raw.startedAt) ? raw.startedAt! : 0,
      attempts: Number.isInteger(raw.attempts) && raw.attempts! >= 0 ? raw.attempts! : MAX_RESUME_ATTEMPTS,
    };
  }
}
