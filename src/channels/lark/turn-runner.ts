import type { LarkChannel, NormalizedMessage } from '@larksuite/channel';
import { join } from 'node:path';
import {
  newRunHostKey,
  probeRunHost,
  removeRunHost,
  runHostAgent,
  runHostMayBeActive,
  runHostsSupported,
  sweepRunHosts,
  terminateRunHost,
  type RunHostBinding,
} from '../../agent/run-host';
import type { AgentKind } from '../../config/profile-schema';
import { log, withTrace } from '../../core/logger';
import type { AgentEntry } from '../../runtime/agent-entry';
import { abortStopReason } from '../../runtime/errors';
import type { FollowupRecorder } from '../../runtime/followup';
import type { RunExecution } from '../../runtime/run-executor';
import type { CotPublisher } from './cot';
import {
  InterruptedTurns as TurnJournal,
  MAX_RESUME_AGE_MS,
  MAX_RESUME_ATTEMPTS,
  type InterruptedTurn as JournaledTurn,
} from '../../runtime/interrupted-turns';
import { compareLarkMessages, restoreLarkMessage, type PendingMessage, type PendingQueue } from './pending-queue';
import type { ConversationTurns } from '../../runtime/turns';

type InterruptedTurn = JournaledTurn<NormalizedMessage>;
type InterruptedTurns = TurnJournal<NormalizedMessage>;

export interface TurnDispatchOptions {
  signal: AbortSignal;
  entry?: AgentEntry;
  preparedCot?: CotPublisher;
  resumeAttempt?: number;
  host?: RunHostBinding;
  followups?: InterruptedTurn['followups'];
}

export interface LarkTurnRunnerDeps {
  channel: LarkChannel;
  turns: ConversationTurns;
  pending: PendingQueue;
  /** Profile state directory holding the interrupted-turn journal. */
  stateDir?: string;
  beforeRemove?(turn: InterruptedTurn): Promise<void> | undefined;
  resolveAgentKind(scope: string): AgentKind;
  dispatch(scope: string, batch: PendingMessage[], options: TurnDispatchOptions): Promise<RunExecution | undefined>;
}

interface ConversationTurnOptions {
  preparedCot?: CotPublisher;
  onRecorded?: () => void;
  resumeAttempt?: number;
  startedAt?: number;
  attempts?: number;
  attachHost?: string;
  followups?: InterruptedTurn['followups'];
}

/**
 * Runs claimed turns and keeps them recoverable: started turns are journaled
 * until they settle, so a bridge restart reattaches to their run host or
 * replays their input.
 */
export class LarkTurnRunner {
  // Created when this channel takes over persisted state, so a
  // connect-before-disconnect restart never has two writers.
  private journal: InterruptedTurns | undefined;
  private readonly deliveries = new Set<Promise<unknown>>();

  constructor(private readonly deps: LarkTurnRunnerDeps) {}

  /** Track native receipts separately from turn completion, which can happen first during shutdown. */
  recordFollowup(scope: string, message: NormalizedMessage, id?: string): FollowupRecorder | undefined {
    const record = this.journal?.recordFollowup(scope, message, id);
    if (!record) return undefined;
    return async send => {
      const delivery = record(send);
      this.deliveries.add(delivery);
      try { return await delivery; } finally { this.deliveries.delete(delivery); }
    };
  }

  async settleFollowups(): Promise<void> {
    await Promise.allSettled([...this.deliveries]);
  }

  /** The deferred lane has no ActiveRuns handle. Keep it fenced until the old
   * process is gone, even after the user has disabled replay. */
  async cancel(scope: string): Promise<void> {
    this.deps.turns.cancel(scope);
    const journal = this.journal;
    if (!journal) throw new Error('Turn journal is not ready');
    const [host] = await Promise.all([journal.cancel(scope), this.deps.pending.flushPersistence()]);
    if (!this.deps.turns.isDeferred(scope)) return;
    if (host && !await terminateRunHost(host)) throw new Error('Previous execution has not confirmed termination');
    await journal.end(scope);
    this.deps.turns.releaseDeferred(scope);
  }

  runPending(scope: string, batch: PendingMessage[], retain: () => void, preparedCot?: CotPublisher): void {
    if (batch[0]?.agentEntry?.kind !== 'workflow') retain();
    const turn = this.deps.turns.claim(scope);
    void turn.run(signal => this.runConversationTurn(scope, batch, signal, { preparedCot }))
      .catch(err => log.fail('flush', err));
  }

  runConversationTurn(scope: string, batch: PendingMessage[], signal: AbortSignal, options: ConversationTurnOptions): Promise<void> {
    const firstMsg = batch[0]!;
    return withTrace({ chatId: firstMsg.chatId }, async () => {
      log.info('flush', 'start', {
        scope,
        batchSize: batch.length,
        chatId: firstMsg.chatId,
        threadId: firstMsg.threadId,
        msgId: firstMsg.messageId,
        ...(options.resumeAttempt ? { resumeAttempt: options.resumeAttempt } : {}),
        ...(options.attachHost ? { runHost: options.attachHost } : {}),
      });
      const entry = firstMsg.agentEntry ?? { kind: 'direct' };
      // Workflow turns are recovered by the workflow kernel itself.
      const journal = entry.kind === 'direct' ? this.journal : undefined;
      const host = this.hostFor(journal, options.attachHost);
      const record: InterruptedTurn = { scope, messages: batch,
        ...(options.followups?.length ? { followups: options.followups } : {}),
        ...(host ? { hostKey: host.key } : {}),
        attempts: options.resumeAttempt ?? options.attempts ?? 0, startedAt: options.startedAt ?? Date.now() };
      let execution: RunExecution | undefined;
      let recorded = false;
      try {
        const queued = entry.kind === 'direct' && !options.resumeAttempt && !options.attachHost;
        if (entry.kind === 'direct' && !journal) throw new Error('Turn journal is not ready');
        if (queued) {
          await this.deps.pending.flushPersistence();
          if (signal.aborted) {
            await options.preparedCot?.finish('cancelled');
            return;
          }
        }
        await journal?.begin(record);
        if (queued) await this.deps.pending.acknowledge(scope, batch);
        recorded = true;
        if (signal.aborted) {
          await options.preparedCot?.finish('cancelled');
          return;
        }
        options.onRecorded?.();
        execution = await this.deps.dispatch(scope, batch, { signal, entry, preparedCot: options.preparedCot,
          ...(options.followups?.length ? { followups: options.followups } : {}),
          ...(options.resumeAttempt ? { resumeAttempt: options.resumeAttempt } : {}),
          ...(host ? { host } : {}) });
      } catch (err) {
        if (!recorded) this.deps.turns.deferUntilRestart(scope);
        await options.preparedCot?.finish('error');
        log.fail('flush', err);
      } finally {
        if (recorded && journal && !await cutOffByShutdown(signal, execution)) {
          // An adapter can return a failed execution after losing the socket
          // between probe and attach. Its result alone cannot retire the host.
          const uncertain = host && execution && await execution.result !== 'completed' && runHostMayBeActive(host.key);
          if ((host?.attach && !execution) || uncertain) {
            await this.finishUnattached(record, journal, signal.aborted || execution?.handle.stopReason === 'cancelled');
          } else {
            try {
              if (await journal.end(scope, this.deps.beforeRemove) && host) removeRunHost(host.key);
            } catch (err) {
              this.deps.turns.deferUntilRestart(scope);
              throw err;
            }
          }
        }
        log.info('flush', 'end');
      }
    });
  }

  /** Replays turns a previous process left unfinished, before queued input of the same scopes. */
  async resumeInterrupted(startWorkflows?: () => Promise<void>): Promise<void> {
    if (this.journal) return;
    const journal: InterruptedTurns = new TurnJournal(
      this.deps.stateDir ? join(this.deps.stateDir, 'interrupted-turns.json') : undefined,
      restoreLarkMessage);
    const previous = await journal.load();
    // A workflow wake must also wait for any old execution in this scope.
    for (const turn of previous) this.deps.pending.block(turn.scope);
    await startWorkflows?.();
    this.journal = journal;
    for (const turn of previous) {
      try {
        // Both files can contain the same input if the process died after begin().
        // Retire that pending copy before replay, reattachment or terminal cleanup.
        await this.deps.pending.acknowledge(turn.scope, turn.messages, turn.followups);
        await this.resumeTurn(turn, journal);
      } catch (err) {
        this.deps.turns.deferUntilRestart(turn.scope);
        log.fail('resume', err, { scope: turn.scope });
      }
    }
    const reattached = new Set(previous.flatMap(turn => turn.hostKey ? [turn.hostKey] : []));
    void sweepRunHosts(MAX_RESUME_AGE_MS, reattached).catch(err => log.warn('run-host', 'sweep-failed', { err: String(err) }));
  }

  /** Persists the journal and stops writing it, once stopped turns have recorded whether to replay. */
  async closeJournal(): Promise<void> {
    // Fence late settlements before waiting for the last queued write.
    const drained = this.journal?.flush();
    this.journal?.detach();
    await drained;
  }

  /** Journaled turns run under a host, so a restart reattaches to them instead of replaying. */
  private hostFor(journal: InterruptedTurns | undefined, attachHost?: string): RunHostBinding | undefined {
    if (attachHost) return { key: attachHost, attach: true };
    return journal && runHostsSupported() ? { key: newRunHostKey() } : undefined;
  }

  /** Preserve the old identity until the agent is known to have stopped. */
  private async finishUnattached(turn: InterruptedTurn, journal: InterruptedTurns, cancelled: boolean): Promise<void> {
    if (cancelled && turn.hostKey) {
      try {
        // Older v1 readers ignore empty batches, so they cannot replay a stopped turn.
        await journal.begin({ ...turn, messages: [], cancelRequested: true });
        if (await terminateRunHost(turn.hostKey)) {
          await journal.end(turn.scope);
          return;
        }
      } catch (err) { log.fail('resume', err, { scope: turn.scope }); }
    }
    this.deps.turns.deferUntilRestart(turn.scope);
  }

  private async resumeTurn(turn: InterruptedTurn, journal: InterruptedTurns): Promise<void> {
    if (turn.cancelRequested) {
      if (turn.hostKey && !await terminateRunHost(turn.hostKey)) {
        this.deps.turns.deferUntilRestart(turn.scope);
        return;
      }
      await journal.end(turn.scope);
      this.deps.pending.unblock(turn.scope);
      return;
    }
    const { channel } = this.deps;
    const messages = [...turn.messages].sort(compareLarkMessages);
    const last = messages.at(-1)!;
    const notify = (markdown: string) => channel.send(last.chatId, { markdown },
      { replyTo: last.messageId, ...(last.threadId ? { replyInThread: true } : {}) })
      .catch(err => log.warn('resume', 'notice-failed', { scope: turn.scope, err: String(err) }));
    // A host that is still running, or finished while no bridge was attached, holds the native
    // run itself: attach without replaying input or notifying anyone. Another backend cannot
    // read the host's protocol, e.g. after the scope's agent was switched.
    const agentKind = this.deps.resolveAgentKind(turn.scope);
    const hostState = turn.hostKey && runHostAgent(turn.hostKey) === agentKind ? await probeRunHost(turn.hostKey) : 'missing';
    let skip: string | undefined;
    if (hostState === 'missing' && turn.attempts >= MAX_RESUME_ATTEMPTS) {
      skip = `这条消息的任务已在 bridge 重启后自动续跑 ${turn.attempts} 次仍被中断，不再自动续跑。如需继续，请重新发送。`;
    } else if (hostState === 'missing' && Date.now() - turn.startedAt > MAX_RESUME_AGE_MS) {
      skip = 'bridge 重启前这条消息的任务被中断，且已超过 24 小时，不再自动续跑。如需继续，请重新发送。';
    }
    const reattach = skip === undefined && hostState !== 'missing' ? turn.hostKey : undefined;
    // Even a missing host may have left a live agent. Keep the old record and
    // fence off new work in this scope, including when the replay budget expired.
    if (turn.hostKey && !reattach && !await terminateRunHost(turn.hostKey)) {
      this.deps.turns.deferUntilRestart(turn.scope);
      log.warn('resume', 'termination-uncertain', { scope: turn.scope, runHost: turn.hostKey });
      return;
    }
    const resume = reattach
      ? { attempt: turn.attempts, startedAt: turn.startedAt, attachHost: reattach }
      : { attempt: turn.attempts + 1, startedAt: turn.startedAt };
    log.info('resume', skip !== undefined ? 'skip' : reattach ? 'reattach' : 'start', { scope: turn.scope, attempt: resume.attempt,
      ...(turn.hostKey ? { runHost: turn.hostKey, hostState } : {}) });
    if (skip !== undefined) {
      await journal.end(turn.scope);
      this.deps.pending.unblock(turn.scope);
      if (skip) await notify(skip);
      return;
    }
    const claimed = this.deps.turns.claim(turn.scope);
    void claimed.run(signal => this.runConversationTurn(turn.scope, messages, signal, reattach
      ? { attachHost: reattach, attempts: resume.attempt, startedAt: resume.startedAt, followups: turn.followups }
      : { resumeAttempt: resume.attempt, startedAt: resume.startedAt, followups: turn.followups,
        onRecorded: () => { void notify(`bridge 重启前这条消息的任务被中断，正在自动续跑（第 ${resume.attempt} 次）。发送 /stop 可取消。`); } }))
      .catch(err => log.fail('flush', err));
  }
}

/** Only a bridge shutdown leaves a turn to be replayed; /stop, failures and completions end it. */
async function cutOffByShutdown(signal: AbortSignal, execution: RunExecution | undefined): Promise<boolean> {
  const reason = signal.aborted ? abortStopReason(signal) : execution?.handle.stopReason;
  return reason === 'shutdown' && (!execution || await execution.result !== 'completed');
}
