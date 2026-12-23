import { randomUUID } from 'node:crypto';
import type { AgentEvent, AgentQuestion } from '../agent/types';
import { log } from '../core/logger';
import { sessionCatalogKey, type SessionCatalog, type SessionCatalogIdentity } from '../session/catalog';
import type { ActiveRuns } from './active-runs';
import { FollowupPersistenceError, type FollowupRecorder, type FollowupResult, type FollowupRouter } from './followup';

export type QuestionEvent = Extract<AgentEvent, { type: 'user_input' }>;

/** `O` is whatever the channel needs to show the question and route its answer; the broker never reads it. */
export interface QuestionContext<O = unknown> {
  runId: string;
  identity: SessionCatalogIdentity;
  /** The channel conversation the question is asked in, and the person it is asked of. */
  conversationId: string;
  actorId: string;
  /** The channel message that started the run; anchors an answer when the question got no carrier of its own. */
  messageId: string;
  /** Stable across a hosted run's replay of the same asynchronous question. */
  answerInputId?: string;
  origin: O;
  allowQueue: boolean;
  isCancelled(): boolean;
}

/** One agent request; all of its questions are answered together. */
export interface QuestionRequest<O = unknown> extends QuestionContext<O> {
  readonly id: string;
  readonly nativeId: string;
  readonly mode: QuestionEvent['mode'];
  readonly questions: readonly AgentQuestion[];
  readonly threadId?: string;
  readonly sessionId?: string;
  readonly generation: number;
  readonly expiresAt: number;
  /** Set after either the card or the plain-text fallback is visible. */
  presentedVersion?: number;
  /** Channel handle of the presented question, used to match answers to it. */
  ref?: string;
  /** Set once the request is settled; the presenter shows it in place of the inputs. */
  status?: string;
}

/** The channel side: render a request, and show its settled status. */
export interface QuestionPresenter<O = unknown> {
  /** A carrier ref, undefined for confirmed plain text, or null if delivery is uncertain. */
  present(request: QuestionRequest<O>): Promise<string | undefined | null>;
  settle(request: QuestionRequest<O>): Promise<void>;
  forget(ref: string): void;
}

/**
 * How the channel takes an answer the waiting run no longer accepts natively.
 * `anchorId` is the channel message the answer came from.
 */
export interface QuestionAnswerDelivery<O = unknown> {
  /** Bind a native or steered answer to the same recovery record as ordinary follow-ups. */
  record?(request: QuestionRequest<O>, content: string, anchorId: string, inputId: string): FollowupRecorder | undefined;
  /** The prompt that carries the answer into the run as follow-up input. */
  prompt(request: QuestionRequest<O>, content: string, anchorId: string): Promise<string>;
  /**
   * Queue the answer as a later turn of the same conversation; false when it
   * could not be queued. Absent on channels that keep no queue of later turns.
   */
  queue?(request: QuestionRequest<O>, content: string, anchorId: string): Promise<boolean>;
}

export interface QuestionAnswerInput<O = unknown> {
  requestId: string;
  ref?: string;
  /** The actual user message for a text answer, distinct from the question card. */
  messageId?: string;
  scope: string;
  conversationId: string;
  actorId: string;
  identity?: SessionCatalogIdentity;
  answers: string[][];
  /** Channel-level authorization, checked after the answer is known to be well-formed. */
  verify(request: QuestionRequest<O>): boolean;
}

/** Why an answer did not reach its question; kept explicit so the notice names the real problem. */
export type QuestionAnswerRejection =
  | 'unknown-request'
  | 'carrier-mismatch'
  | 'chat-mismatch'
  | 'operator-mismatch'
  | 'scope-mismatch'
  | 'settled'
  | 'incomplete-answer'
  | 'persistence'
  | 'verification';

export type QuestionAnswerResult<O = unknown> =
  | { kind: 'rejected'; reason: QuestionAnswerRejection; notice: string; request?: QuestionRequest<O> }
  | { kind: 'settled'; request: QuestionRequest<O> };

const REJECTION_NOTICE: Record<Exclude<QuestionAnswerRejection, 'settled'>, string> = {
  'unknown-request': '这个提问已失效，或不是这张卡片发起的；请在原话题直接回复。',
  'carrier-mismatch': '这个提问不是这张卡片发起的；请在原话题直接回复。',
  'chat-mismatch': '这个提问不属于当前会话；请在原话题直接回复。',
  'operator-mismatch': '这个提问不是发给你的；请让提问对象回答，或在原话题直接回复。',
  'scope-mismatch': '无法确认这张卡片所在的话题，请在原话题直接回复答案。',
  'incomplete-answer': '请先回答每个问题：点击有效选项，或填写自己的答案。',
  persistence: '恢复记录未能保存，回答尚未发送，请在原话题重试。',
  verification: '按钮校验未通过，请在原话题直接回复答案。',
};

const TTL_MS = 24 * 60 * 60 * 1000;
/** A blocking question holds the whole turn; past this the agent continues on its own assumptions. */
const BLOCKING_ANSWER_TIMEOUT_MS = 30 * 60 * 1000;
const DECLINE_RETRY_MS = 30_000;
const MAX_ANSWER_CHARS = 16_000;

/**
 * Routes agent questions between a run and a channel presenter. Blocking answers
 * resolve the run's pending request; async answers (or blocking ones whose run
 * stopped waiting) become follow-up input or a queued message.
 */
export class QuestionBroker<O = unknown> {
  private presentations = 0;

  /** Capture at intake, before asynchronous scope and authorization checks. */
  get presentationVersion(): number { return this.presentations; }

  private readonly requests = new Map<string, QuestionRequest<O>>();
  private readonly timers = new Map<string, NodeJS.Timeout>();
  private closing = false;

  constructor(private readonly deps: {
    presenter: QuestionPresenter<O>;
    delivery: QuestionAnswerDelivery<O>;
    activeRuns: ActiveRuns;
    followups: FollowupRouter;
    catalog?: SessionCatalog;
    blockingTimeoutMs?: number;
  }) {}

  async publish(event: QuestionEvent, context: QuestionContext<O>): Promise<void> {
    this.prune();
    if (this.closing || context.isCancelled() || !event.questions.length) return;
    const request: QuestionRequest<O> = { ...context, id: randomUUID(), nativeId: event.id, mode: event.mode,
      questions: event.questions, ...(event.threadId ? { threadId: event.threadId } : {}),
      ...(event.sessionId ? { sessionId: event.sessionId } : {}),
      generation: this.deps.activeRuns.generation(context.identity.scopeId), expiresAt: Date.now() + TTL_MS };
    // Register for explicit answers and timeout handling before the channel finishes sending.
    this.requests.set(request.id, request);
    if (request.mode === 'blocking') this.armTimeout(request);
    try {
      const ref = await this.deps.presenter.present(request);
      // Without confirmation, keep the blocking timeout but do not consume ordinary replies.
      if (ref === null) return;
      request.ref = ref;
      if (this.requests.get(request.id) !== request) {
        if (request.ref) this.deps.presenter.forget(request.ref);
        return;
      }
      request.presentedVersion = ++this.presentations;
      log.info('question', 'sent', { scope: request.identity.scopeId, runId: request.runId, mode: request.mode,
        questions: request.questions.length, messageId: request.ref });
    } catch (err) {
      if (request.status) return;
      if (this.closing || context.isCancelled() || request.mode !== 'blocking') {
        this.drop(request);
        throw err;
      }
      // The native run is still waiting. Close that wait before removing the
      // request so a channel outage cannot leave an agent blocked forever.
      request.status = '问题未能展示，正在通知任务继续。';
      const released = await this.declineNative(request,
        '问题未能显示给用户，无法取得回答。请按最合理的默认假设继续，并在最终答复中说明所作的假设。',
        'presentation-decline-failed');
      if (released === 'unknown') {
        if (this.closing || context.isCancelled()) {
          this.drop(request);
          return;
        }
        request.status = undefined;
        const remaining = request.expiresAt - Date.now();
        if (!this.timers.has(request.id) && remaining > 0) {
          this.armTimeout(
            request,
            Math.min(DECLINE_RETRY_MS, remaining),
            this.deps.blockingTimeoutMs ?? BLOCKING_ANSWER_TIMEOUT_MS,
          );
        }
        log.warn('question', 'presentation-failed-pending', {
          scope: request.identity.scopeId,
          runId: request.runId,
          err: String(err),
        });
        throw err;
      }
      log.info('question', released === 'accepted' ? 'presentation-failed-released' : 'presentation-failed-inactive', {
        scope: request.identity.scopeId,
        runId: request.runId,
      });
      this.drop(request);
      return;
    }
    // A timeout or explicit answer may have settled while the card was being created.
    if (request.status) await this.deps.presenter.settle(request);
  }

  private async declineNative(
    request: QuestionRequest<O>,
    declined: string,
    failedEvent: string,
  ): Promise<'accepted' | 'inactive' | 'unknown'> {
    const handle = this.deps.activeRuns.get(request.identity.scopeId);
    if (!handle || handle.run.runId !== request.runId || handle.interrupted || !handle.run.answerUserInput) {
      return 'inactive';
    }
    try {
      return await handle.run.answerUserInput(request.nativeId, { declined });
    } catch (err) {
      log.warn('question', failedEvent, {
        scope: request.identity.scopeId,
        runId: request.runId,
        err: String(err),
      });
      return 'unknown';
    }
  }

  get(requestId: string): QuestionRequest<O> | undefined {
    this.prune();
    return this.requests.get(requestId);
  }

  async answer(input: QuestionAnswerInput<O>): Promise<QuestionAnswerResult<O>> {
    this.prune();
    const request = this.requests.get(input.requestId);
    if (!request) return this.reject('unknown-request');
    if (input.ref !== undefined && request.ref !== input.ref) return this.reject('carrier-mismatch', request);
    if (request.conversationId !== input.conversationId) return this.reject('chat-mismatch', request);
    if (request.actorId !== input.actorId) return this.reject('operator-mismatch', request);
    if (request.identity.scopeId !== input.scope) return this.reject('scope-mismatch', request);
    if (request.status) return { kind: 'rejected', reason: 'settled', notice: request.status, request };
    const active = this.deps.activeRuns.get(input.scope);
    if (active && active.run.runId !== request.runId) {
      return this.settle(request, '当前话题已有新的任务，请直接回复并说明这条答案对应的问题。');
    }
    if (request.isCancelled() || !input.identity || sessionCatalogKey(input.identity) !== sessionCatalogKey(request.identity) ||
        this.deps.activeRuns.generation(input.scope) !== request.generation || !this.sameSession(request, input.identity)) {
      request.status = '正在处理你的回答。';
      const released = await this.releaseStale(request);
      return this.settle(request, released
        ? '无法确认这个回答属于原会话，未送入任务；任务已按默认假设继续，请在原话题重新说明你的选择。'
        : '原任务已停止或会话已切换，请在原话题重新说明你的选择。');
    }
    const answers = normalizeAnswers(request, input.answers);
    if (!answers) return this.reject('incomplete-answer', request);
    if (!input.verify(request)) return this.reject('verification', request);
    // Lock every input of this request before any asynchronous delivery.
    request.status = '正在提交你的回答。';
    this.clearTimeout(request.id);
    log.info('question', 'delivery-started', { scope: input.scope, runId: request.runId, mode: request.mode });
    try {
      const status = await this.deliver(request, input.identity, answers, input.messageId);
      return this.settle(request, status);
    } catch (error) {
      if (!(error instanceof FollowupPersistenceError)) throw error;
      if (error.accepted) return this.settle(request, error.message);
      request.status = undefined;
      if (!this.closing && request.mode === 'blocking') this.armTimeout(request);
      return this.reject('persistence', request);
    }
  }

  /**
   * A plain reply answers the scope's only waiting blocking question; otherwise
   * it stays ordinary follow-up input. Returns the settled status when consumed.
   */
  async answerWithText(input: {
    scope: string;
    actorId: string;
    text: string;
    presentationVersion?: number;
    messageId?: string;
    resolveIdentity(): Promise<SessionCatalogIdentity | undefined>;
  }): Promise<string | undefined> {
    this.prune();
    const active = this.deps.activeRuns.get(input.scope);
    if (!active || !input.text.trim()) return undefined;
    const version = input.presentationVersion ?? this.presentationVersion;
    const waiting = [...this.requests.values()].filter(request => !request.status && request.mode === 'blocking' &&
      request.presentedVersion !== undefined && request.presentedVersion <= version &&
      request.identity.scopeId === input.scope && request.runId === active.run.runId);
    const request = waiting.length === 1 ? waiting[0]! : undefined;
    if (!request || request.questions.length !== 1 || request.actorId !== input.actorId) return undefined;
    const result = await this.answer({ requestId: request.id, scope: input.scope, conversationId: request.conversationId,
      actorId: input.actorId, messageId: input.messageId, identity: await input.resolveIdentity(), answers: [[input.text]], verify: () => true });
    return result.kind === 'settled' ? result.request.status : result.reason === 'persistence' ? result.notice : undefined;
  }

  close(): void {
    this.closing = true;
    for (const request of [...this.requests.values()]) this.drop(request);
  }

  private async deliver(request: QuestionRequest<O>, identity: SessionCatalogIdentity, answers: string[][], messageId?: string): Promise<string> {
    const summary = answers.map(answer => answer.join('、')).join('；');
    const scope = identity.scopeId;
    const content = ['对之前提问的回答：', ...request.questions.flatMap((q, i) => [`问题：${q.question}`, `回答：${answers[i]!.join('、')}`])].join('\n');
    const anchorId = messageId ?? request.ref ?? request.messageId;
    const inputId = messageId ?? request.answerInputId ?? `${anchorId}:${request.id}`;
    const record = this.deps.delivery.record?.(request, content, anchorId, inputId);
    if (request.mode === 'blocking') {
      const handle = this.deps.activeRuns.get(scope);
      if (handle && handle.run.runId === request.runId && handle.run.answerUserInput && !handle.interrupted) {
        const send = async (): Promise<FollowupResult> => {
          if (handle.interrupted || request.isCancelled() || this.deps.activeRuns.generation(scope) !== request.generation) return 'cancelled';
          if (this.deps.activeRuns.get(scope) !== handle) return 'queued';
          try {
            if (await handle.run.answerUserInput!(request.nativeId, { answers }) !== 'accepted') return 'queued';
            if (messageId) this.deps.activeRuns.recordInput(handle, messageId);
            return 'accepted';
          } catch (err) {
            if (messageId) this.deps.activeRuns.recordUnconfirmedInput(handle, messageId);
            log.warn('question', 'native-answer-failed', { scope, err: String(err) });
            return 'unknown';
          }
        };
        const result = await (record ? record(send) : send());
        if (result === 'accepted') {
          log.info('question', 'answered', { scope, runId: request.runId, delivery: 'native' });
          return `已提交：${summary}\n已送入当前任务。`;
        }
        if (result === 'unknown') return '未收到接收确认，无法确定答案是否送达；没有自动重发。';
        if (result === 'cancelled' || this.deps.activeRuns.generation(scope) !== request.generation) {
          return '当前任务已停止，答案未另起任务执行。';
        }
      }
      // A different run could have started during the native answer or its journal write.
      const current = this.deps.activeRuns.get(scope);
      if (current && current !== handle) return '当前话题已有新的任务，请直接回复并说明这条答案对应的问题。';
      // The run stopped waiting for this request; continue as ordinary input.
    }
    const result = await this.deps.followups.deliver({
      scope, messageId: inputId, activeRuns: this.deps.activeRuns, record,
      prepare: () => this.deps.delivery.prompt(request, content, anchorId),
    });
    log.info('question', 'answered', { scope, runId: request.runId, delivery: result });
    if (result === 'accepted') return `已提交：${summary}\n已送入当前任务，等待模型处理。`;
    if (result === 'unknown') return '未收到接收确认，无法确定答案是否送达；没有自动重发。';
    if (result === 'cancelled' || this.deps.activeRuns.generation(scope) !== request.generation) {
      return '当前任务已停止，答案未另起任务执行。';
    }
    const queue = this.deps.delivery.queue;
    if (!queue) return '任务已不再等待这个回答，答案没有送入；请把你的选择作为新消息发送。';
    if (!request.allowQueue) return '任务已结束或无法接收回答，请在原话题手动继续。';
    if (!this.sameSession(request, identity)) return '会话已切换，答案未发送；请在原话题重新说明你的选择。';
    // The queued turn replies to this message, so it carries the anchor, not the input key.
    return await queue(request, content, anchorId)
      ? `已提交：${summary}\n已排队，将在原会话继续处理。`
      : `已提交：${summary}\n待处理队列已满，回答没有排入后续任务。`;
  }

  private sameSession(request: QuestionRequest<O>, identity: SessionCatalogIdentity): boolean {
    const active = this.deps.catalog?.activeFor(identity);
    return request.sessionId ? active?.sessionId === request.sessionId : active?.threadId === request.threadId;
  }

  private reject(reason: Exclude<QuestionAnswerRejection, 'settled'>, request?: QuestionRequest<O>): QuestionAnswerResult<O> {
    log.info('question', 'answer-rejected', { reason,
      ...(request ? { scope: request.identity.scopeId, msgId: request.ref } : {}) });
    return { kind: 'rejected', reason, notice: REJECTION_NOTICE[reason] };
  }

  private async settle(request: QuestionRequest<O>, status: string): Promise<QuestionAnswerResult<O>> {
    request.status = status;
    this.clearTimeout(request.id);
    if (request.presentedVersion !== undefined && this.requests.get(request.id) === request) await this.deps.presenter.settle(request);
    return { kind: 'settled', request };
  }

  private armTimeout(request: QuestionRequest<O>, delayMs?: number, timeoutMs?: number): void {
    const answerTimeoutMs = timeoutMs ?? this.deps.blockingTimeoutMs ?? BLOCKING_ANSWER_TIMEOUT_MS;
    const waitMs = delayMs ?? answerTimeoutMs;
    this.clearTimeout(request.id);
    const timer = setTimeout(() => {
      this.timers.delete(request.id);
      void this.expire(request, answerTimeoutMs)
        .catch(err => log.warn('question', 'timeout-failed', { err: String(err) }));
    }, waitMs);
    timer.unref?.();
    this.timers.set(request.id, timer);
  }

  private async expire(request: QuestionRequest<O>, timeoutMs: number): Promise<void> {
    if (request.status) return;
    const minutes = Math.round(timeoutMs / 60_000);
    const declined = `用户 ${minutes} 分钟内没有回答。请按最合理的默认假设继续，并在最终答复中说明所作的假设。`;
    const released = await this.declineNative(request, declined, 'timeout-decline-failed');
    if (request.status) return;
    if (released === 'unknown') {
      const remaining = request.expiresAt - Date.now();
      if (remaining > 0) this.armTimeout(request, Math.min(DECLINE_RETRY_MS, remaining), timeoutMs);
      else this.drop(request);
      return;
    }
    if (released === 'inactive') {
      await this.settle(request, '原任务已结束，问题不再等待回答。');
      return;
    }
    log.info('question', 'timed-out', { scope: request.identity.scopeId, runId: request.runId });
    await this.settle(request, `${minutes} 分钟内未收到回答，任务已按默认假设继续。`);
  }

  /**
   * Settling a blocking request also cancels its timeout, so a run still
   * waiting on it would hang; decline it natively so the agent continues.
   */
  private async releaseStale(request: QuestionRequest<O>): Promise<boolean> {
    if (request.mode !== 'blocking') return false;
    const declined = '用户的回答无法确认属于当前会话，未被采纳。请按最合理的默认假设继续，并在最终答复中说明所作的假设。';
    if (await this.declineNative(request, declined, 'stale-decline-failed') !== 'accepted') return false;
    log.info('question', 'stale-declined', { scope: request.identity.scopeId, runId: request.runId });
    return true;
  }

  private clearTimeout(id: string): void {
    const timer = this.timers.get(id);
    if (timer) clearTimeout(timer);
    this.timers.delete(id);
  }

  private drop(request: QuestionRequest<O>): void {
    this.clearTimeout(request.id);
    if (request.ref) this.deps.presenter.forget(request.ref);
    this.requests.delete(request.id);
  }

  private prune(): void {
    for (const request of [...this.requests.values()]) {
      if (request.expiresAt <= Date.now() || this.requests.size >= 256) this.drop(request);
    }
  }
}

function normalizeAnswers(request: QuestionRequest, answers: string[][]): string[][] | undefined {
  if (answers.length !== request.questions.length) return undefined;
  const normalized = answers.map(answer => answer.map(value => value.trim()).filter(Boolean));
  if (normalized.some(answer => !answer.length)) return undefined;
  if (normalized.flat().reduce((sum, value) => sum + value.length, 0) > MAX_ANSWER_CHARS) return undefined;
  return normalized;
}
