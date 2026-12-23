import type { ActiveRuns } from './active-runs';
import { RunStopped } from './errors';
import type { PendingQueue } from './pending-queue';

/** One admission/cancellation lane shared by queued messages and workflow
 * wakes. It covers preparation too, before ActiveRuns has a native execution.
 */
export class ConversationTurns {
  private readonly running = new Map<string, { controller: AbortController }>();
  private readonly deferred = new Set<string>();
  private readonly work = new Set<Promise<void>>();
  private closed = false;

  constructor(
    private readonly pending: Pick<PendingQueue, 'hasWork' | 'block' | 'unblock' | 'suspend'>,
    private readonly active: ActiveRuns,
  ) {}

  isIdle(scope: string): boolean {
    return !this.closed && !this.running.has(scope) && !this.pending.hasWork(scope)
      && !this.active.get(scope) && !this.active.newRunsPaused();
  }

  activeCount(): number { return this.running.size; }

  /** Keep the lane closed until the next channel can safely recover its journal. */
  deferUntilRestart(scope: string): void {
    this.deferred.add(scope);
    this.pending.block(scope);
  }

  isDeferred(scope: string): boolean { return this.deferred.has(scope); }

  releaseDeferred(scope: string): void {
    if (this.deferred.delete(scope) && !this.running.has(scope)) this.pending.unblock(scope);
  }

  claim(scope: string) {
    if (this.closed || this.running.has(scope) || this.deferred.has(scope)) throw new Error('Conversation turn is already active or closed');
    const entry = { controller: new AbortController() };
    this.running.set(scope, entry);
    this.pending.block(scope);
    const release = () => {
      if (this.running.get(scope) !== entry) return;
      this.running.delete(scope);
      if (!this.deferred.has(scope)) this.pending.unblock(scope);
    };
    let started = false;
    return {
      release,
      run: (work: (signal: AbortSignal) => Promise<void>) => {
        if (started || this.running.get(scope) !== entry) return Promise.reject(new Error('Turn already started or released'));
        started = true;
        const done = Promise.resolve().then(() => work(entry.controller.signal)).finally(release);
        const settled = done.then(() => {}, () => {}).finally(() => this.work.delete(settled));
        this.work.add(settled);
        return done;
      },
    };
  }

  cancel(scope: string): void {
    const entry = this.running.get(scope);
    if (entry) entry.controller.abort(new RunStopped('cancelled'));
  }

  /** Resolves once every started turn has finished, including its cleanup. */
  async settled(): Promise<void> {
    await Promise.all([...this.work]);
  }

  close(): void {
    this.closed = true;
    this.pending.suspend();
    for (const entry of this.running.values()) entry.controller.abort(new RunStopped('shutdown'));
  }
}
