import type { AgentEvent } from '../../agent/types';
import { retryStatus } from '../../runtime/run-state';
import type { CotMessagesMode, TenantBrand } from '../../config/schema';
import { larkFetch } from '../../lark-auth/network';
import { log } from '../../core/logger';
import { toolHeaderText } from '../../card/tool-render';
import type { RunState } from '../../runtime/run-state';
import {
  TenantTokenProvider,
  larkOpenApiOrigin,
} from '../../lark-auth/tenant-token';

const COT_UPDATE_THROTTLE_MS = 600;
// The update endpoint rejects an oversized batch with a bare HTTP 400 and the
// publisher drops whatever it sent, so a burst of token-sized events used to
// vanish from the bubble. Chunk every flush below the observed failure point
// (107 events in one PUT failed) and keep the rest buffered for the next call.
const COT_MAX_EVENTS_PER_UPDATE = 40;
// COT validates content in UTF-8 bytes, not JavaScript characters. Keeping
// every individual text field below this conservative bound avoids an
// otherwise valid Chinese response being rejected as "content too long".
const COT_CONTENT_MAX_BYTES = 1000;
// Streaming delta events (`REASONING_MESSAGE_CONTENT`, `TEXT_MESSAGE_CONTENT`,
// `TOOL_CALL_ARGS`) are split into chunks under this JSON-escaped UTF-8 bound
// so wrapper keys (`messageId`, `delta`, newline/quote escaping) still leave
// the serialized event safely below Feishu's per-event limit.
const COT_DELTA_CHUNK_MAX_BYTES = 800;
// Detailed tool args can be very large (e.g. writing an entire file); chunk up
// to this ceiling so normal arguments stay readable without burning through
// multiple CoT bubbles for a single tool call.
const COT_TOOL_ARGS_MAX_BYTES = 4000;
// Roll over to a new CoT bubble before a single bubble grows past Feishu's
// client display or server-side capacity limits.
const COT_MAX_BYTES_PER_BUBBLE = 16_000;
const COT_MAX_EVENTS_PER_BUBBLE = 200;
const COT_MAX_BUBBLES_PER_RUN = 20;
// Framing events carry no user-visible text: they only open/close a message or
// step, or signal the run's end. They still count toward the event budget
// (the endpoint has a per-bubble event cap) but must not consume the byte
// budget, which approximates what the bubble renders. Counting them made
// tool-heavy runs roll over roughly every 32 tool calls even though the
// rendered content was nowhere near the limit.
const COT_STRUCTURAL_EVENTS = new Set([
  'RUN_FINISHED',
  'STEP_STARTED',
  'STEP_FINISHED',
  'REASONING_START',
  'REASONING_END',
  'REASONING_MESSAGE_START',
  'REASONING_MESSAGE_END',
  'TEXT_MESSAGE_START',
  'TEXT_MESSAGE_END',
  'TOOL_CALL_END',
]);
// Bounds every CoT HTTP call. Without it a hung message_cot endpoint pins
// start() — which runs before any agent event is drained and before the
// plain-reply fallback — to undici's ~300s default.
const COT_REQUEST_TIMEOUT_MS = 15_000;

export class CotClient {
  private readonly baseUrl: string;
  private readonly tenantTokens: TenantTokenProvider;
  private readonly fetch: typeof fetch;

  constructor(opts: {
    tenant: TenantBrand;
    appId: string;
    appSecret: string;
    tenantTokens?: TenantTokenProvider;
    request?: typeof fetch;
  }) {
    this.baseUrl = larkOpenApiOrigin(opts.tenant);
    this.fetch = opts.request ?? larkFetch;
    this.tenantTokens = opts.tenantTokens ?? new TenantTokenProvider({ ...opts, request: this.fetch });
  }

  async tenantToken(): Promise<string> {
    return this.tenantTokens.getToken();
  }

  async request(path: string, init: RequestInit = {}): Promise<Record<string, unknown>> {
    const token = await this.tenantToken();
    const resp = await this.fetch(`${this.baseUrl}${path}`, {
      signal: AbortSignal.timeout(COT_REQUEST_TIMEOUT_MS),
      ...init,
      headers: {
        'Content-Type': 'application/json;charset=utf-8',
        Authorization: `Bearer ${token}`,
        ...(init.headers ?? {}),
      },
    });
    if (!resp.ok) {
      await resp.body?.cancel();
      throw new Error(`COT HTTP ${resp.status}`);
    }
    const text = await resp.text();
    if (!text) return {};
    const data = JSON.parse(text) as { code?: number; msg?: string; data?: Record<string, unknown> } & Record<string, unknown>;
    if (data.code !== undefined && data.code !== 0) {
      throw new Error(`COT API failed: code=${data.code} msg=${data.msg ?? '<no msg>'}`);
    }
    return data.data ?? data;
  }

  async create(chatId: string, originMessageId?: string): Promise<Record<string, unknown>> {
    // message_cot only accepts receive_id_type=chat_id. thread_id is NOT a
    // valid receive type for this endpoint (it exists only on the forward
    // APIs) — addressing the create to an omt_* thread id is rejected with
    // code=10002 "Bot/User can NOT be out of the chat" (the backend tries to
    // resolve the omt_* id as a chat the bot belongs to and finds none).
    //
    // Placement inside a topic is instead governed by origin_message_id: the
    // bubble inherits the topic of the message it originates from. Passing an
    // in-topic message id keeps the bubble in the topic; the topic's root
    // (首楼) message has no thread of its own, so a bubble originated from it
    // lands at the group top level. Callers pick origin_message_id
    // accordingly.
    return this.request('/open-apis/im/v1/message_cot?receive_id_type=chat_id', {
      method: 'POST',
      body: JSON.stringify({
        receive_id: chatId,
        ...(originMessageId ? { origin_message_id: originMessageId } : {}),
      }),
    });
  }

  async update(ref: CotRef, events: readonly CotEvent[]): Promise<void> {
    if (events.length === 0) return;
    await this.request('/open-apis/im/v1/message_cot', {
      method: 'PUT',
      body: JSON.stringify({
        cot_id: ref.cotId,
        message_id: ref.messageId,
        events,
      }),
    });
  }

  async complete(ref: CotRef, reason: string): Promise<void> {
    const cotId = encodeURIComponent(ref.cotId);
    const messageId = encodeURIComponent(ref.messageId);
    await this.request(`/open-apis/im/v1/message_cot/complete/${cotId}?message_id=${messageId}&reason=${reason}`, {
      method: 'POST',
      body: '',
    });
  }
}

interface CotRef {
  cotId: string;
  messageId: string;
}

interface CotEvent {
  event_type: string;
  content: string;
  timestamp: number;
}

interface BufferedCotEvent {
  event: CotEvent;
  contentBytes: number;
  coalescable?: {
    eventType: 'REASONING_MESSAGE_CONTENT';
    messageId: string;
    delta: string;
  };
}

export class CotPublisher {
  private readonly client: Pick<CotClient, 'create' | 'update' | 'complete'>;
  private readonly maxBytesPerBubble: number;
  private readonly maxEventsPerBubble: number;
  private readonly maxBubbles: number;
  readonly chatId: string;
  readonly originMessageId: string;
  runId: string;
  scope: string;
  inputPreview: string;
  ref: CotRef | undefined;
  disabled = false;
  private buffer: BufferedCotEvent[] = [];
  private flushing: Promise<void> | undefined;
  private timer: NodeJS.Timeout | undefined;
  private preparation: Promise<void> | undefined;
  private started = false;
  private finishing: Promise<void> | undefined;
  private updateFailureCount = 0;
  private bubbleBytes = 0;
  private bubbleEvents = 0;
  private bubbleBodyEvents = 0;
  private segment = 1;
  private bubbleExhausted = false;

  constructor(opts: {
    client: Pick<CotClient, 'create' | 'update' | 'complete'>;
    chatId: string;
    originMessageId: string;
    runId?: string;
    scope?: string;
    inputPreview?: string;
    maxBytesPerBubble?: number;
    maxEventsPerBubble?: number;
    maxBubbles?: number;
  }) {
    this.client = opts.client;
    this.chatId = opts.chatId;
    this.originMessageId = opts.originMessageId;
    this.runId = opts.runId ?? '';
    this.scope = opts.scope ?? '';
    this.inputPreview = opts.inputPreview ?? '';
    this.maxBytesPerBubble = opts.maxBytesPerBubble ?? COT_MAX_BYTES_PER_BUBBLE;
    this.maxEventsPerBubble = opts.maxEventsPerBubble ?? COT_MAX_EVENTS_PER_BUBBLE;
    this.maxBubbles = opts.maxBubbles ?? COT_MAX_BUBBLES_PER_RUN;
  }

  get segmentNumber(): number {
    return this.segment;
  }

  get segmentRunId(): string {
    return this.segment === 1 ? this.runId : `${this.runId}-part-${this.segment}`;
  }

  get openingStepId(): string {
    return this.segment === 1
      ? `step-understand-${this.runId}`
      : `step-continue-${this.runId}-${this.segment}`;
  }

  get openingStepName(): string {
    return this.segment === 1 ? '理解用户问题' : `继续执行（第 ${this.segment} 段）`;
  }

  bind(input: { runId: string; scope: string; inputPreview: string }): void {
    this.runId = input.runId;
    this.scope = input.scope;
    this.inputPreview = input.inputPreview;
  }

  prepare(): Promise<void> {
    if (this.preparation) return this.preparation;
    this.preparation = this.createBubble();
    return this.preparation;
  }

  private async createBubble(): Promise<void> {
    // Single chat_id-addressed create. In topics the bubble follows
    // originMessageId's thread (see CotClient.create); the caller passes an
    // in-topic origin so it lands in the topic. On any failure we disable CoT
    // and let the caller fall back to a plain reply — never retry, since a
    // create that failed after committing server-side would leave a duplicate
    // bubble spinning forever.
    let created: Record<string, unknown>;
    try {
      created = await this.client.create(this.chatId, this.originMessageId);
    } catch (err) {
      this.disabled = true;
      log.warn('cot', 'create-failed', { err: err instanceof Error ? err.message : String(err) });
      return;
    }
    const cotId = stringValue(created.cot_id ?? created.cotId);
    const messageId = stringValue(created.message_id ?? created.messageId);
    if (!cotId || !messageId) {
      this.disabled = true;
      log.warn('cot', 'create-failed', {
        err: `CreateCOT missing ids: ${JSON.stringify(created).slice(0, 200)}`,
      });
      return;
    }
    this.ref = { cotId, messageId };
    log.info('cot', 'created', { cotId, messageId });
  }

  async start(): Promise<void> {
    await this.prepare();
    if (this.disabled || !this.ref || this.started) return;
    this.started = true;
    this.enqueueInternal(
      'RUN_STARTED',
      {
        threadId: this.scope,
        runId: this.segmentRunId,
        input: { query: truncateCot(this.inputPreview, COT_CONTENT_MAX_BYTES) },
      },
      { header: true },
    );
    this.enqueueInternal(
      'STEP_STARTED',
      {
        stepId: this.openingStepId,
        stepName: this.openingStepName,
      },
      { header: true },
    );
  }

  enqueue(eventType: string, content: unknown): void {
    this.enqueueInternal(eventType, content, { header: false });
  }

  private enqueueInternal(
    eventType: string,
    content: unknown,
    opts: { header: boolean; coalescable?: BufferedCotEvent['coalescable'] },
  ): void {
    if (this.disabled || !this.ref || this.bubbleExhausted) return;
    const serialized = JSON.stringify(content);
    const contentBytes = Buffer.byteLength(serialized, 'utf8');
    this.buffer.push({
      event: {
        event_type: eventType,
        content: serialized,
        timestamp: Date.now(),
      },
      contentBytes,
      coalescable: opts.coalescable,
    });
    if (!opts.header) this.bubbleBodyEvents += 1;
    this.bubbleEvents += 1;
    if (!COT_STRUCTURAL_EVENTS.has(eventType)) this.bubbleBytes += contentBytes;
    this.scheduleFlush();
  }

  appendReasoningDelta(messageId: string, delta: string): void {
    if (this.disabled || !this.ref || this.bubbleExhausted || !delta) return;
    const last = this.buffer[this.buffer.length - 1];
    if (
      last?.coalescable &&
      last.coalescable.eventType === 'REASONING_MESSAGE_CONTENT' &&
      last.coalescable.messageId === messageId
    ) {
      const merged = last.coalescable.delta + delta;
      if (cotEscapedBytes(merged) <= COT_DELTA_CHUNK_MAX_BYTES) {
        const serialized = JSON.stringify({ messageId, delta: merged });
        const contentBytes = Buffer.byteLength(serialized, 'utf8');
        this.bubbleBytes += contentBytes - last.contentBytes;
        last.event.content = serialized;
        last.event.timestamp = Date.now();
        last.contentBytes = contentBytes;
        last.coalescable.delta = merged;
        return;
      }
    }
    this.enqueueInternal(
      'REASONING_MESSAGE_CONTENT',
      { messageId, delta },
      {
        header: false,
        coalescable: { eventType: 'REASONING_MESSAGE_CONTENT', messageId, delta },
      },
    );
  }

  shouldRolloverFor(extraBytes = 0, extraEvents = 1): boolean {
    if (this.disabled || !this.ref || this.finishing) return false;
    if (this.bubbleExhausted) return true;
    if (this.bubbleBodyEvents === 0) return false;
    return (
      this.bubbleBytes + extraBytes > this.maxBytesPerBubble ||
      this.bubbleEvents + extraEvents > this.maxEventsPerBubble
    );
  }

  shouldRolloverForReasoningDelta(messageId: string, delta: string): boolean {
    const deltaBytes = cotEscapedBytes(delta);
    const last = this.buffer[this.buffer.length - 1];
    if (
      last?.coalescable &&
      last.coalescable.eventType === 'REASONING_MESSAGE_CONTENT' &&
      last.coalescable.messageId === messageId &&
      cotEscapedBytes(last.coalescable.delta + delta) <= COT_DELTA_CHUNK_MAX_BYTES
    ) {
      return this.shouldRolloverFor(deltaBytes, 0);
    }
    return this.shouldRolloverFor(deltaBytes + messageId.length + 32, 1);
  }

  canRollover(): boolean {
    return !this.disabled && Boolean(this.ref) && !this.finishing && this.segment < this.maxBubbles;
  }

  async rollover(): Promise<boolean> {
    if (!this.canRollover() || !this.ref) return false;
    const previousRef = this.ref;
    const previousSegment = this.segment;
    const previousBytes = this.bubbleBytes;
    const previousEvents = this.bubbleEvents;
    const wasExhausted = this.bubbleExhausted;

    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = undefined;
    }
    if (!wasExhausted) {
      await this.flush();
    } else if (this.flushing) {
      await this.flushing;
    }

    try {
      await this.client.complete(previousRef, 'done');
      log.info('cot', 'completed', {
        cotId: previousRef.cotId,
        reason: 'done',
        segment: previousSegment,
        rollover: true,
      });
    } catch (err) {
      log.warn('cot', 'complete-failed', {
        cotId: previousRef.cotId,
        segment: previousSegment,
        rollover: true,
        err: err instanceof Error ? err.message : String(err),
      });
    }

    if (this.finishing) {
      this.ref = undefined;
      return false;
    }

    this.ref = undefined;
    this.buffer = [];
    this.bubbleBytes = 0;
    this.bubbleEvents = 0;
    this.bubbleBodyEvents = 0;
    this.bubbleExhausted = false;
    this.updateFailureCount = 0;
    this.segment += 1;

    let created: Record<string, unknown>;
    try {
      created = await this.client.create(this.chatId, this.originMessageId);
    } catch (err) {
      this.disabled = true;
      log.warn('cot', 'rollover-create-failed', {
        segment: this.segment,
        err: err instanceof Error ? err.message : String(err),
      });
      return false;
    }

    const cotId = stringValue(created.cot_id ?? created.cotId);
    const messageId = stringValue(created.message_id ?? created.messageId);
    if (!cotId || !messageId) {
      this.disabled = true;
      log.warn('cot', 'rollover-create-failed', {
        segment: this.segment,
        err: `CreateCOT missing ids: ${JSON.stringify(created).slice(0, 200)}`,
      });
      return false;
    }

    this.ref = { cotId, messageId };
    log.info('cot', 'rolled-over', {
      previousCotId: previousRef.cotId,
      cotId,
      messageId,
      segment: this.segment,
      previousBytes,
      previousEvents,
    });

    this.enqueueInternal(
      'RUN_STARTED',
      {
        threadId: this.scope,
        runId: this.segmentRunId,
        input: {
          query: truncateCot(
            `（续第 ${this.segment} 段）${this.inputPreview}`,
            COT_CONTENT_MAX_BYTES,
          ),
        },
      },
      { header: true },
    );
    this.enqueueInternal(
      'STEP_STARTED',
      {
        stepId: this.openingStepId,
        stepName: this.openingStepName,
      },
      { header: true },
    );
    return true;
  }

  async finish(reason: string): Promise<void> {
    if (this.finishing) return this.finishing;
    this.finishing = this.finishOnce(reason);
    return this.finishing;
  }

  private async finishOnce(reason: string): Promise<void> {
    await this.prepare();
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = undefined;
    }
    await this.flush();
    if (this.disabled || !this.ref) return;
    try {
      await this.client.complete(this.ref, reason);
      log.info('cot', 'completed', { cotId: this.ref.cotId, reason, segment: this.segment });
    } catch (err) {
      log.warn('cot', 'complete-failed', { err: err instanceof Error ? err.message : String(err) });
    }
  }

  private scheduleFlush(): void {
    if (this.timer || this.flushing) return;
    this.timer = setTimeout(() => {
      this.timer = undefined;
      void this.flush();
    }, COT_UPDATE_THROTTLE_MS);
  }

  private async flush(): Promise<void> {
    const ref = this.ref;
    if (this.disabled || !ref) return;
    if (this.flushing) {
      await this.flushing;
      if (this.buffer.length > 0 && !this.disabled && this.ref === ref && !this.bubbleExhausted) {
        await this.flush();
      }
      return;
    }
    if (this.buffer.length === 0) return;
    this.flushing = (async () => {
      while (this.buffer.length > 0 && !this.disabled && this.ref === ref && !this.bubbleExhausted) {
        const events = this.buffer.splice(0, COT_MAX_EVENTS_PER_UPDATE).map((item) => item.event);
        try {
          await this.client.update(ref, events);
          if (this.updateFailureCount > 0) {
            log.info('cot', 'update-recovered', { afterFailures: this.updateFailureCount });
          }
          this.updateFailureCount = 0;
        } catch (err) {
          this.updateFailureCount++;
          if (isBubbleExhaustedError(err)) {
            this.bubbleExhausted = true;
            this.buffer = [];
          }
          // Progress updates are best effort and the API has no replay
          // idempotency key. Drop this failed batch rather than risk appending
          // it twice after an ambiguous timeout; future progress can still
          // update the same COT bubble and finish will still close it.
          if (this.updateFailureCount === 1 || this.updateFailureCount % 10 === 0) {
            log.warn('cot', 'update-failed', {
              err: err instanceof Error ? err.message : String(err),
              consecutiveFailures: this.updateFailureCount,
              droppedEvents: events.length,
              bubbleExhausted: this.bubbleExhausted || undefined,
            });
          }
        }
      }
    })().finally(() => {
      this.flushing = undefined;
      if (this.buffer.length > 0 && !this.disabled && this.ref === ref && !this.bubbleExhausted) {
        this.scheduleFlush();
      }
    });
    await this.flushing;
  }
}

export function finalAnswerOnlyState(state: RunState): RunState {
  return {
    ...state,
    blocks: state.finalText
      ? [{ kind: 'text', content: state.finalText, streaming: false }]
      : state.blocks.filter((b) => b.kind === 'text'),
    reasoning: { content: '', active: false },
    footer: null,
  };
}

export async function consumeCotEvents(
  events: AsyncIterable<AgentEvent>,
  publisher: CotPublisher,
  opts: { detail: CotMessagesMode },
): Promise<void> {
  let reasoningOpen = false;
  let reasoningMessageIndex = 0;
  let reasoningMessageId: string | undefined;
  let textStepOpen = false;
  let textMessageOpen = false;
  let textMessageIndex = 0;
  let retryMessageIndex = 0;
  let textMessageId: string | undefined;
  let statusMessageId: string | undefined;
  let bubbleCapNotified = false;
  const toolBrief = new Map<string, { name: string; input: unknown }>();
  const activeBubbleTools = new Set<string>();

  try {
    for await (const evt of events) {
      if (evt.type === 'system' || evt.type === 'usage') continue;
      if (evt.type === 'retry') {
        const statusText = retryStatus(evt);
        const chunks = splitCotChunks(statusText, COT_DELTA_CHUNK_MAX_BYTES);
        if (chunks.length === 0) continue;
        const ok = await ensureBubbleCapacity(() =>
          publisher.shouldRolloverFor(cotEscapedBytes(statusText) + 128, chunks.length + 2),
        );
        if (!ok) continue;
        closeReasoningIfNeeded();
        closeTextIfNeeded();
        const messageId = `retry-${publisher.runId}-${++retryMessageIndex}`;
        publisher.enqueue('TEXT_MESSAGE_START', { messageId, role: 'assistant' });
        for (const chunk of chunks) {
          publisher.enqueue('TEXT_MESSAGE_CONTENT', { messageId, delta: chunk });
        }
        publisher.enqueue('TEXT_MESSAGE_END', { messageId });
        continue;
      }
      if (evt.type === 'status') {
        const chunks = splitCotChunks(evt.content, COT_DELTA_CHUNK_MAX_BYTES);
        if (chunks.length === 0) continue;
        closeReasoningIfNeeded();
        closeTextIfNeeded();
        for (const chunk of chunks) {
          const ok = await ensureBubbleCapacity(() =>
            publisher.shouldRolloverFor(cotEscapedBytes(chunk) + 128, statusMessageId ? 1 : 3),
          );
          if (!ok) break;
          if (!statusMessageId) {
            statusMessageId = `status-${publisher.runId}-${++textMessageIndex}`;
            publisher.enqueue('TEXT_MESSAGE_START', { messageId: statusMessageId, role: 'assistant' });
          }
          publisher.enqueue('TEXT_MESSAGE_CONTENT', { messageId: statusMessageId, delta: chunk });
        }
        closeStatusIfNeeded();
        continue;
      }
      if (evt.type === 'thinking') {
        const chunks = splitCotChunks(evt.delta, COT_DELTA_CHUNK_MAX_BYTES);
        if (chunks.length === 0) continue;
        closeTextIfNeeded();
        for (const chunk of chunks) {
          const ok = await ensureBubbleCapacity(() =>
            reasoningOpen && reasoningMessageId
              ? publisher.shouldRolloverForReasoningDelta(reasoningMessageId, chunk)
              : publisher.shouldRolloverFor(cotEscapedBytes(chunk) + 160, 3),
          );
          if (!ok) break;
          if (!reasoningOpen) {
            reasoningOpen = true;
            reasoningMessageId = `reasoning-${publisher.runId}-${++reasoningMessageIndex}`;
            publisher.enqueue('REASONING_START', { messageId: reasoningMessageId });
            publisher.enqueue('REASONING_MESSAGE_START', {
              messageId: reasoningMessageId,
              role: 'reasoning',
            });
          }
          publisher.appendReasoningDelta(reasoningMessageId!, chunk);
        }
        continue;
      }
      if (evt.type === 'tool_use') {
        const toolCallId = evt.id;
        const detailed = opts.detail === 'detailed';
        const showSummary = opts.detail === 'brief' || detailed;
        const title = truncateCot(
          showSummary ? cotBriefToolTitle(evt.name, evt.input, 'running') : '正在调用工具',
          COT_CONTENT_MAX_BYTES,
        );
        const toolCallName = truncateCot(showSummary ? evt.name : 'tool', COT_CONTENT_MAX_BYTES);
        const argsChunks =
          detailed && evt.input !== undefined
            ? splitCotChunks(
                truncateCot(JSON.stringify(evt.input), COT_TOOL_ARGS_MAX_BYTES),
                COT_DELTA_CHUNK_MAX_BYTES,
              )
            : [];
        toolBrief.set(toolCallId, { name: evt.name, input: evt.input });
        const estimatedBytes =
          cotEscapedBytes(title) +
          cotEscapedBytes(toolCallName) +
          argsChunks.reduce((sum, chunk) => sum + cotEscapedBytes(chunk) + 48, 0) +
          160;
        const ok = await ensureBubbleCapacity(() =>
          publisher.shouldRolloverFor(estimatedBytes, 2 + argsChunks.length),
        );
        if (!ok) continue;
        closeReasoningIfNeeded();
        closeTextIfNeeded();
        publisher.enqueue('TOOL_CALL_START', {
          toolCallId,
          icon: showSummary ? cotToolIcon(evt.name) : 'default',
          title,
          toolCallName,
        });
        for (const chunk of argsChunks) {
          publisher.enqueue('TOOL_CALL_ARGS', {
            toolCallId,
            delta: chunk,
          });
        }
        publisher.enqueue('TOOL_CALL_END', { toolCallId });
        activeBubbleTools.add(toolCallId);
        continue;
      }
      if (evt.type === 'tool_result') {
        const detailed = opts.detail === 'detailed';
        const showSummary = opts.detail === 'brief' || detailed;
        const brief = toolBrief.get(evt.id);
        toolBrief.delete(evt.id);
        const resultContent = detailed
          ? truncateCot(evt.output ?? '', COT_CONTENT_MAX_BYTES)
          : brief
            ? truncateCot(
                cotBriefToolTitle(brief.name, brief.input, evt.isError ? 'error' : 'done'),
                COT_CONTENT_MAX_BYTES,
              )
            : '工具调用已完成';
        const extraEvents = activeBubbleTools.has(evt.id) ? 1 : 3;
        const ok = await ensureBubbleCapacity(() =>
          publisher.shouldRolloverFor(cotEscapedBytes(resultContent) + 160, extraEvents),
        );
        if (!ok) continue;
        if (!activeBubbleTools.has(evt.id)) {
          closeReasoningIfNeeded();
          closeTextIfNeeded();
          const title = truncateCot(
            showSummary && brief
              ? cotBriefToolTitle(brief.name, brief.input, evt.isError ? 'error' : 'done')
              : '工具调用已完成',
            COT_CONTENT_MAX_BYTES,
          );
          publisher.enqueue('TOOL_CALL_START', {
            toolCallId: evt.id,
            icon: showSummary && brief ? cotToolIcon(brief.name) : 'default',
            title,
            toolCallName: truncateCot(showSummary && brief ? brief.name : 'tool', COT_CONTENT_MAX_BYTES),
          });
          publisher.enqueue('TOOL_CALL_END', { toolCallId: evt.id });
          activeBubbleTools.add(evt.id);
        }
        publisher.enqueue('TOOL_CALL_RESULT', {
          messageId: `tool-result-${evt.id}`,
          toolCallId: evt.id,
          role: 'tool',
          content: resultContent,
        });
        activeBubbleTools.delete(evt.id);
        continue;
      }
      if (evt.type === 'text') {
        const chunks = splitCotChunks(evt.delta, COT_DELTA_CHUNK_MAX_BYTES);
        if (chunks.length === 0) continue;
        closeReasoningIfNeeded();
        for (const chunk of chunks) {
          const ok = await ensureBubbleCapacity(() =>
            publisher.shouldRolloverFor(
              cotEscapedBytes(chunk) + 160,
              textMessageOpen ? 1 : textStepOpen ? 2 : 3,
            ),
          );
          if (!ok) break;
          if (!textStepOpen) {
            textStepOpen = true;
            publisher.enqueue('STEP_STARTED', {
              stepId: currentTextStepId(),
              stepName: currentTextStepName(),
            });
          }
          if (!textMessageOpen) {
            textMessageOpen = true;
            textMessageId = `text-${publisher.runId}-${++textMessageIndex}`;
            publisher.enqueue('TEXT_MESSAGE_START', { messageId: textMessageId, role: 'assistant' });
          }
          publisher.enqueue('TEXT_MESSAGE_CONTENT', { messageId: textMessageId, delta: chunk });
        }
        continue;
      }
      if (evt.type === 'final_text') continue;
      if (evt.type === 'done' || evt.type === 'error') {
        closeReasoningIfNeeded();
        closeTextIfNeeded();
        if (textStepOpen) {
          publisher.enqueue('STEP_FINISHED', {
            stepId: currentTextStepId(),
            stepName: currentTextStepName(),
          });
          textStepOpen = false;
        }
        if (evt.type === 'error') {
          publisher.enqueue('RUN_ERROR', {
            message: truncateCot(evt.message, COT_CONTENT_MAX_BYTES),
            code: evt.terminationReason ?? 'error',
          });
          await publisher.finish('error');
        } else {
          const status = evt.terminationReason === 'normal' ? 'done' : evt.terminationReason ?? 'done';
          publisher.enqueue('RUN_FINISHED', {
            threadId: publisher.scope,
            runId: publisher.segmentRunId,
            status,
          });
          await publisher.finish(status === 'done' ? 'done' : 'error');
        }
        return;
      }
    }
    closeReasoningIfNeeded();
    closeTextIfNeeded();
    await publisher.finish('done');
  } catch (err) {
    log.warn('cot', 'consume-failed', { err: err instanceof Error ? err.message : String(err) });
    await publisher.finish('error');
  }

  function currentTextStepId(): string {
    return publisher.segmentNumber === 1
      ? `step-process-${publisher.runId}`
      : `step-process-${publisher.runId}-${publisher.segmentNumber}`;
  }

  function currentTextStepName(): string {
    return publisher.segmentNumber === 1
      ? '输出过程'
      : `输出过程（第 ${publisher.segmentNumber} 段）`;
  }

  async function ensureBubbleCapacity(needsRollover: () => boolean): Promise<boolean> {
    if (publisher.disabled) return false;
    if (bubbleCapNotified) return false;
    if (!needsRollover()) return true;
    if (!publisher.canRollover()) {
      bubbleCapNotified = true;
      closeReasoningIfNeeded();
      closeTextIfNeeded();
      closeStatusIfNeeded();
      const messageId = `cap-${publisher.runId}`;
      publisher.enqueue('TEXT_MESSAGE_START', { messageId, role: 'assistant' });
      publisher.enqueue('TEXT_MESSAGE_CONTENT', {
        messageId,
        delta: `过程输出已达折叠消息分段上限（${publisher.segmentNumber} 段），后续过程请等待最终答复或查看日志。`,
      });
      publisher.enqueue('TEXT_MESSAGE_END', { messageId });
      return false;
    }
    closeReasoningIfNeeded();
    closeTextIfNeeded();
    closeStatusIfNeeded();
    if (textStepOpen) {
      publisher.enqueue('STEP_FINISHED', {
        stepId: currentTextStepId(),
        stepName: currentTextStepName(),
      });
      textStepOpen = false;
    }
    publisher.enqueue('STEP_FINISHED', {
      stepId: publisher.openingStepId,
      stepName: publisher.openingStepName,
    });
    publisher.enqueue('RUN_FINISHED', {
      threadId: publisher.scope,
      runId: publisher.segmentRunId,
      status: 'done',
    });
    activeBubbleTools.clear();
    return publisher.rollover();
  }

  function closeReasoningIfNeeded(): void {
    if (!reasoningOpen || !reasoningMessageId) return;
    const messageId = reasoningMessageId;
    reasoningOpen = false;
    reasoningMessageId = undefined;
    publisher.enqueue('REASONING_MESSAGE_END', { messageId });
    publisher.enqueue('REASONING_END', { messageId });
  }

  function closeTextIfNeeded(): void {
    if (!textMessageOpen || !textMessageId) return;
    const messageId = textMessageId;
    textMessageOpen = false;
    textMessageId = undefined;
    publisher.enqueue('TEXT_MESSAGE_END', { messageId });
  }

  function closeStatusIfNeeded(): void {
    if (!statusMessageId) return;
    const messageId = statusMessageId;
    statusMessageId = undefined;
    publisher.enqueue('TEXT_MESSAGE_END', { messageId });
  }
}

export function cotBriefToolTitle(
  name: string,
  input: unknown,
  status: 'running' | 'done' | 'error' = 'running',
): string {
  return toolHeaderText({ id: 'cot-tool', name, input, status }).replace(/\*\*/g, '');
}

function cotToolIcon(name: string): string {
  const lower = String(name ?? '').toLowerCase();
  if (lower.includes('search') || lower.includes('grep') || lower.includes('rg')) return 'search';
  if (lower.includes('read')) return 'read';
  if (lower.includes('write') || lower.includes('edit')) return 'write';
  if (lower.includes('doc')) return 'doc';
  if (lower.includes('calendar')) return 'calendar';
  if (lower.includes('task')) return 'task';
  if (lower.includes('command') || lower.includes('bash')) return 'bash';
  return 'default';
}

function cotEscapedBytes(text: string): number {
  return Buffer.byteLength(JSON.stringify(text), 'utf8') - 2;
}

function charJsonUtf8Bytes(ch: string): number {
  const cp = ch.codePointAt(0)!;
  if (cp === 0x22 || cp === 0x5c || (cp >= 0x08 && cp <= 0x0d && cp !== 0x0b)) return 2;
  if (cp < 0x20 || (cp >= 0xd800 && cp <= 0xdfff)) return 6;
  if (cp <= 0x7f) return 1;
  if (cp <= 0x7ff) return 2;
  if (cp <= 0xffff) return 3;
  return 4;
}

function splitCotChunks(value: unknown, maxBytes: number): string[] {
  const text = String(value ?? '');
  if (!text) return [];
  if (cotEscapedBytes(text) <= maxBytes) return [text];
  const chunks: string[] = [];
  let current = '';
  let currentBytes = 0;
  for (const ch of text) {
    const chBytes = charJsonUtf8Bytes(ch);
    if (current && currentBytes + chBytes > maxBytes) {
      chunks.push(current);
      current = ch;
      currentBytes = chBytes;
    } else {
      current += ch;
      currentBytes += chBytes;
    }
  }
  if (current) chunks.push(current);
  return chunks;
}

function truncateCot(value: unknown, maxBytes: number): string {
  const text = String(value ?? '');
  if (Buffer.byteLength(text, 'utf8') <= maxBytes) return text;
  const suffix = '...';
  const budget = Math.max(0, maxBytes - suffix.length);
  let out = '';
  let bytes = 0;
  for (const ch of text) {
    const chBytes = Buffer.byteLength(ch, 'utf8');
    if (bytes + chBytes > budget) break;
    out += ch;
    bytes += chBytes;
  }
  return `${out}${suffix}`;
}

function isBubbleExhaustedError(err: unknown): boolean {
  const msg = err instanceof Error ? err.message : String(err);
  return /already in terminal status|exceed.*(?:event|size|length|limit)|too many events|cot.*full/i.test(msg);
}

function stringValue(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined;
}
