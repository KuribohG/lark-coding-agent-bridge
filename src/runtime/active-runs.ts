import type { AgentRun, RunStopReason, StopSettlement } from '../agent/types';
import type { RunProgressSnapshot, RunProgressTracker } from './run-progress';

const MAX_RECENT_PROGRESS_SCOPES = 64;

export interface ActiveSessionIdentity {
  agentId: string;
  sessionId?: string;
  threadId?: string;
}

export interface RunHandle {
  run: AgentRun;
  interrupted: boolean;
  modelSettings?: import('../agent/model-settings').ModelSettings;
  stopReason?: RunStopReason;
  quiescence?: StopSettlement['state'];
  /** A governed run keeps its scope across stop until the executor proves native drain. */
  holdsScopeUntilDrained?: boolean;
  sessionIdentity?: ActiveSessionIdentity;
  /** Bounded live progress snapshot observer for this run. */
  progress?: RunProgressTracker;
  /** Message IDs already delivered to this native run (initial batch or steer). */
  inputMessageIds: Set<string>;
  /** Possibly delivered input must also be excluded from later automatic history imports. */
  unconfirmedInputIds?: Set<string>;
}

export function markRunStopped(handle: RunHandle, reason: RunStopReason): RunStopReason {
  handle.interrupted = true;
  return handle.stopReason ??= reason;
}

export async function stopRun(handle: RunHandle, reason: RunStopReason): Promise<void> {
  handle.quiescence = 'requested';
  await handle.run.stop(markRunStopped(handle, reason));
}

export class ActiveRuns {
  private readonly handles = new Map<string, RunHandle>();
  private readonly latestRunIds = new Map<string, string>();
  private readonly recentProgress = new Map<string, RunProgressSnapshot>();
  private readonly reservations = new Set<string>();
  private readonly generations = new Map<string, number>();

  generation(scope: string): number { return this.generations.get(scope) ?? 0; }
  private pauseDepth = 0;
  private pauseReason: string | undefined;

  reserve(chatId: string): (() => void) | undefined {
    if (this.handles.has(chatId) || this.reservations.has(chatId)) return undefined;
    this.reservations.add(chatId);
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.reservations.delete(chatId);
    };
  }

  register(chatId: string, run: AgentRun): RunHandle {
    if (this.handles.has(chatId)) {
      throw new Error(`run already active for scope: ${chatId}`);
    }
    this.reservations.delete(chatId);
    const handle: RunHandle = { run, interrupted: false, inputMessageIds: new Set() };
    this.handles.set(chatId, handle);
    this.latestRunIds.set(chatId, run.runId);
    return handle;
  }

  /** Remains checkable after unregister, without retaining completed runs. */
  isLatest(scope: string, run: AgentRun): boolean {
    return this.latestRunIds.get(scope) === run.runId;
  }

  identifySession(chatId: string, run: AgentRun, identity: ActiveSessionIdentity): void {
    const handle = this.handles.get(chatId);
    if (handle?.run !== run) return;
    handle.sessionIdentity = { ...identity };
  }

  seedInputMessages(chatId: string, run: AgentRun, messageIds: Iterable<string>): void {
    const handle = this.handles.get(chatId);
    if (handle?.run !== run) return;
    for (const messageId of messageIds) handle.inputMessageIds.add(messageId);
  }

  recordInput(handle: RunHandle, messageId: string): void {
    handle.inputMessageIds.add(messageId);
  }

  recordUnconfirmedInput(handle: RunHandle, messageId: string): void {
    (handle.unconfirmedInputIds ??= new Set()).add(messageId);
  }

  pauseNewRuns(reason: string): () => void {
    this.pauseDepth++;
    this.pauseReason = reason;
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.pauseDepth = Math.max(0, this.pauseDepth - 1);
      if (this.pauseDepth === 0) this.pauseReason = undefined;
    };
  }

  newRunsPaused(): boolean {
    return this.pauseDepth > 0;
  }

  newRunsPauseReason(): string | undefined {
    return this.pauseReason;
  }

  get(chatId: string): RunHandle | undefined {
    return this.handles.get(chatId);
  }

  /** Whether this scope has a registered run or one still being prepared. */
  isBusy(chatId: string): boolean {
    return this.handles.has(chatId) || this.reservations.has(chatId);
  }

  lastProgress(chatId: string): RunProgressSnapshot | undefined {
    return this.recentProgress.get(chatId);
  }

  unregister(chatId: string, run: AgentRun): void {
    const existing = this.handles.get(chatId);
    if (existing?.run === run) {
      this.recordRecentProgress(chatId, existing);
      this.handles.delete(chatId);
    }
  }

  snapshot(): RunHandle[] {
    return [...this.handles.values()];
  }

  scopes(): string[] {
    return [...this.handles.keys()];
  }

  /**
   * Interrupt the current run for this chat, if any. Returns true if an
   * interrupt was issued. Fires stop() fire-and-forget — the old run's
   * generator exits on its own as the subprocess dies.
   */
  interrupt(chatId: string, reason: RunStopReason = 'cancelled'): boolean {
    this.generations.set(chatId, this.generation(chatId) + 1);
    const h = this.handles.get(chatId);
    if (!h) return false;
    this.reservations.delete(chatId);
    if (!h.holdsScopeUntilDrained) {
      this.handles.delete(chatId);
      this.recordRecentProgress(chatId, h, reason);
    }
    void stopRun(h, reason).catch(() => {
      /* stop errors are non-fatal */
    });
    return true;
  }

  async stopAll(reason: RunStopReason = 'cancelled'): Promise<void> {
    for (const scope of new Set([...this.handles.keys(), ...this.reservations])) {
      this.generations.set(scope, this.generation(scope) + 1);
    }
    const all = [...this.handles.values()];
    for (const [scope, handle] of this.handles) {
      if (!handle.holdsScopeUntilDrained) {
        this.handles.delete(scope);
        this.recordRecentProgress(scope, handle, reason);
      }
    }
    this.reservations.clear();
    await Promise.allSettled(all.map((h) => stopRun(h, reason)));
  }

  private recordRecentProgress(scope: string, handle: RunHandle, stopReason?: RunStopReason): void {
    const tracker = handle.progress;
    if (!tracker) return;
    if (!tracker.ended) {
      const effectiveReason = stopReason ?? handle.stopReason;
      const terminal =
        effectiveReason === 'deadline' || effectiveReason === 'idle'
          ? 'timeout'
          : handle.interrupted || effectiveReason
            ? 'interrupted'
            : 'completed';
      tracker.markEnded(terminal);
    }
    this.recentProgress.delete(scope);
    this.recentProgress.set(scope, tracker.snapshot());
    while (this.recentProgress.size > MAX_RECENT_PROGRESS_SCOPES) {
      const oldest = this.recentProgress.keys().next().value;
      if (oldest === undefined) break;
      this.recentProgress.delete(oldest);
    }
  }

  async waitForAll(timeoutMs = 300_000): Promise<void> {
    const all = [...this.handles.values()];
    const results = await Promise.allSettled(all.map((h) => h.run.waitForExit(timeoutMs)));
    for (const result of results) {
      if (result.status === 'rejected') throw new Error('等待当前运行结束时出错', { cause: result.reason });
      if (!result.value) throw new Error('等待当前运行结束超时');
    }
  }
}
