import type { CodexSandboxMode } from '../../config/permissions';
import { classifyAgentFailure } from '../execution';
import type { AgentEvent, AgentFailureKind } from '../types';
import { nonNegativeNumber, object, text, type AgyAcpRpc, type ObjectValue } from './acp-rpc';

/** Event queue and session identity shared by one `agy acp` run. */
export class AgyAcpRunState {
  sessionId: string | undefined;
  model: string | undefined;
  private readonly queue: AgentEvent[] = [];
  private wake: (() => void) | undefined;
  private isEnded = false;
  private resolveSessionReady!: () => void;
  private sessionReadyResolved = false;
  private readonly sessionReady: Promise<void>;
  private resolveEnded!: () => void;
  private readonly endedPromise: Promise<void>;

  constructor(private readonly onFinish: () => void) {
    this.sessionReady = new Promise<void>(resolve => { this.resolveSessionReady = resolve; });
    this.endedPromise = new Promise<void>(resolve => { this.resolveEnded = resolve; });
  }

  get ended(): boolean {
    return this.isEnded;
  }

  setSessionId(sessionId: string): void {
    this.sessionId = sessionId;
    if (!this.sessionReadyResolved) {
      this.sessionReadyResolved = true;
      this.resolveSessionReady();
    }
  }

  waitForSession(): Promise<void> {
    return this.sessionReady;
  }

  async waitForEnd(timeoutMs: number): Promise<boolean> {
    if (this.isEnded) return true;
    let timer: NodeJS.Timeout | undefined;
    try {
      return await Promise.race([
        this.endedPromise.then(() => true),
        new Promise<boolean>(resolve => {
          timer = setTimeout(() => resolve(false), timeoutMs);
          timer.unref?.();
        }),
      ]);
    } finally {
      if (timer) clearTimeout(timer);
    }
  }

  push(batch: AgentEvent[]): void {
    if (!batch.length) return;
    this.queue.push(...batch);
    this.wake?.();
    this.wake = undefined;
  }

  finish(batch: AgentEvent[]): void {
    if (this.isEnded) return;
    this.isEnded = true;
    if (!this.sessionReadyResolved) {
      this.sessionReadyResolved = true;
      this.resolveSessionReady();
    }
    this.resolveEnded();
    this.push(batch);
    this.wake?.();
    this.wake = undefined;
    this.onFinish();
  }

  async *drain(): AsyncGenerator<AgentEvent> {
    while (!this.isEnded || this.queue.length) {
      if (this.queue.length) yield this.queue.shift()!;
      else await new Promise<void>(resolve => { this.wake = resolve; });
    }
  }
}

interface TrackedTool {
  name: string;
  output: string;
  isError: boolean;
}

export interface AgyAcpProtocolOptions {
  cwd: string;
  sandbox: CodexSandboxMode;
  answerIncludesInterimText: boolean;
  onInvalidJson?: (reason: string, line: string) => void;
}

/** Routes `agy acp` stdout JSON-RPC frames: responses, server requests, and session updates. */
export class AgyAcpProtocol {
  private readonly answeredServerRequests = new Set<unknown>();
  private readonly startedTools = new Set<string>();
  private readonly finishedTools = new Set<string>();
  private readonly tools = new Map<string, TrackedTool>();
  private readonly textSegments: string[] = [''];
  private hasInterveningActivity = false;
  private executorError: string | undefined;
  private sessionEmitted = false;
  private hasUsage = false;
  private inputTokens = 0;
  private outputTokens = 0;
  private cachedInputTokens = 0;
  private cacheWriteInputTokens = 0;
  private reasoningOutputTokens = 0;
  private contextTokens: number | undefined;
  private contextWindowTokens: number | undefined;

  constructor(
    private readonly state: AgyAcpRunState,
    private readonly rpc: AgyAcpRpc,
    private readonly options: AgyAcpProtocolOptions,
  ) {}

  markServerRequestAnswered(id: unknown): void {
    this.answeredServerRequests.add(id);
  }

  recordStderrNotice(line: string): void {
    if (this.state.ended) return;
    if (/denied|requires? approval|permission.*(?:reject|block|allow)/i.test(line)) {
      this.state.push([{ type: 'status', code: 'tool-permission-denied', content: line.slice(0, 2000) }]);
    }
  }

  emitSessionStarted(sessionId: string, model?: string): void {
    if (!sessionId) return;
    this.state.setSessionId(sessionId);
    if (model) this.state.model = model;
    if (this.sessionEmitted) return;
    this.sessionEmitted = true;
    this.state.push([{
      type: 'system',
      sessionId,
      cwd: this.options.cwd,
      ...(this.state.model ? { model: this.state.model } : {}),
    }]);
  }

  recordPromptUsage(raw: unknown): void {
    const usage = object(raw);
    const input = nonNegativeNumber(usage.inputTokens);
    const output = nonNegativeNumber(usage.outputTokens);
    const cachedRead = nonNegativeNumber(usage.cachedReadTokens);
    const cachedWrite = nonNegativeNumber(usage.cachedWriteTokens);
    const thought = nonNegativeNumber(usage.thoughtTokens);
    if (input === undefined && output === undefined && cachedRead === undefined
      && cachedWrite === undefined && thought === undefined) return;
    this.hasUsage = true;
    this.inputTokens += input ?? 0;
    this.outputTokens += output ?? 0;
    this.cachedInputTokens += cachedRead ?? 0;
    this.cacheWriteInputTokens += cachedWrite ?? 0;
    this.reasoningOutputTokens += thought ?? 0;
  }

  handleLine(line: string, unterminated = false): void {
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      const reason = unterminated
        ? 'its output ended in the middle of a record'
        : 'a line of its output is not a record';
      this.options.onInvalidJson?.(reason, line);
      return;
    }
    this.handleMessage(parsed);
  }

  handleMessage(value: unknown): void {
    const message = object(value);
    const hasId = message.id !== undefined && message.id !== null;
    const method = text(message.method);
    if (hasId && !method) {
      this.rpc.handleResponse(message.id, message);
      return;
    }
    if (hasId && method) {
      this.handleServerRequest(message.id, method, object(message.params));
      return;
    }
    if (method === 'session/update') {
      this.handleSessionUpdate(object(message.params));
    }
  }

  buildCompletionEvents(stopReason: string): AgentEvent[] {
    const events: AgentEvent[] = [...this.flushOpenTools()];
    const usageEvent = this.buildUsageEvent();
    if (usageEvent) events.push(usageEvent);
    if (stopReason === 'cancelled') {
      events.push({ type: 'done', sessionId: this.state.sessionId, terminationReason: 'interrupted' });
      return events;
    }
    if (this.executorError) {
      events.push(...this.buildErrorEvents(
        this.executorError,
        undefined,
        classifyAcpFailure(this.executorError),
      ));
      return events;
    }
    const nonEmpty = this.textSegments.map(seg => seg.trim()).filter(Boolean);
    let finalContent: string;
    if (!this.options.answerIncludesInterimText && this.hasInterveningActivity && nonEmpty.length >= 2) {
      for (const seg of nonEmpty.slice(0, -1)) {
        events.push({ type: 'interim_answer', content: seg });
      }
      finalContent = nonEmpty[nonEmpty.length - 1]!;
    } else {
      finalContent = this.textSegments.join('');
    }
    const limited = stopReason === 'max_tokens' || stopReason === 'max_turn_requests';
    if (limited || stopReason === 'refusal') {
      if (finalContent.trim()) events.push({ type: 'final_text', content: finalContent });
      const message = limited
        ? `agy acp response is incomplete (${stopReason})`
        : 'agy acp model refused the request (refusal)';
      events.push(...this.buildErrorEvents(message, undefined, 'runtime'));
    } else {
      events.push(
        { type: 'final_text', content: finalContent },
        { type: 'done', sessionId: this.state.sessionId, terminationReason: 'normal' },
      );
    }
    return events;
  }

  buildInterruptedEvents(reason: 'interrupted' | 'timeout'): AgentEvent[] {
    return [
      ...this.flushOpenTools(),
      { type: 'done', sessionId: this.state.sessionId, terminationReason: reason },
    ];
  }

  buildErrorEvents(message: string, code?: unknown, explicitKind?: AgentFailureKind): AgentEvent[] {
    const failureKind: AgentFailureKind = explicitKind ?? classifyAcpFailure(message, code);
    return [
      ...this.flushOpenTools(),
      {
        type: 'error',
        message: message.slice(0, 4096),
        terminationReason: 'failed',
        failureKind,
      },
    ];
  }

  private handleServerRequest(id: unknown, method: string, params: ObjectValue): void {
    if (this.answeredServerRequests.has(id)) return;
    if (method === 'session/request_permission') {
      this.handlePermissionRequest(id, params);
      return;
    }
    this.rpc.respondError(id, -32601, `ACP server request "${method}" is not supported by this bridge`);
  }

  private handlePermissionRequest(id: unknown, params: ObjectValue): void {
    const rawOptions = Array.isArray(params.options) ? params.options.map(object) : [];
    const allow = this.options.sandbox === 'danger-full-access';
    const picked = allow
      ? rawOptions.find(opt => text(opt.kind) === 'allow_once')
        ?? rawOptions.find(opt => text(opt.kind).startsWith('allow'))
      : rawOptions.find(opt => text(opt.kind) === 'reject_once')
        ?? rawOptions.find(opt => text(opt.kind).startsWith('reject'));
    const optionId = text(picked?.optionId);
    if (optionId) {
      this.rpc.respond(id, { outcome: { outcome: 'selected', optionId } });
    } else {
      this.rpc.respond(id, { outcome: { outcome: 'cancelled' } });
    }
    if (!allow) {
      const toolCall = object(params.toolCall);
      const label = text(toolCall.name) || text(toolCall.title) || 'tool';
      this.state.push([{
        type: 'status',
        code: 'tool-permission-denied',
        content: `Permission denied for ${label} under ${this.options.sandbox} policy`,
      }]);
    }
  }

  private handleSessionUpdate(params: ObjectValue): void {
    if (this.state.ended) return;
    const eventSessionId = text(params.sessionId);
    if (eventSessionId && this.state.sessionId && eventSessionId !== this.state.sessionId) return;
    const update = object(params.update);
    const kind = text(update.sessionUpdate);
    switch (kind) {
      case 'agent_message_chunk': {
        const delta = extractTextBlock(update.content);
        if (!delta) return;
        const executorError = extractAcpExecutorError(delta);
        if (executorError) {
          this.executorError = executorError;
          return;
        }
        if (delta.trim()) this.executorError = undefined;
        this.textSegments[this.textSegments.length - 1] += delta;
        this.state.push([{ type: 'text', delta }]);
        return;
      }
      case 'agent_thought_chunk': {
        const delta = extractTextBlock(update.content);
        if (!delta) return;
        this.state.push([{ type: 'thinking', delta }]);
        return;
      }
      case 'tool_call':
      case 'tool_call_update': {
        this.handleToolUpdate(update);
        return;
      }
      case 'usage_update': {
        const used = nonNegativeNumber(update.used);
        const size = nonNegativeNumber(update.size);
        if (used !== undefined) this.contextTokens = used;
        if (size !== undefined) this.contextWindowTokens = size;
        return;
      }
    }
  }

  private handleToolUpdate(update: ObjectValue): void {
    const id = text(update.toolCallId);
    if (!id) return;
    const status = text(update.status);
    const name = text(update.name) || text(update.title) || text(update.kind) || 'tool';
    const events: AgentEvent[] = [];

    if (!this.startedTools.has(id)) {
      if (this.textSegments[this.textSegments.length - 1]!.trim()) {
        this.textSegments.push('');
      }
      this.hasInterveningActivity = true;
      this.startedTools.add(id);
      this.tools.set(id, { name, output: '', isError: false });
      events.push({
        type: 'tool_use',
        id,
        name,
        input: update.rawInput ?? update.args ?? {},
      });
    }

    const tracked = this.tools.get(id)!;
    const output = extractToolOutput(update.rawOutput, update.content);
    if (output) tracked.output = output;
    if (status === 'failed' || hasToolError(update.rawOutput)) tracked.isError = true;

    if ((status === 'completed' || status === 'failed') && !this.finishedTools.has(id)) {
      this.finishedTools.add(id);
      events.push({
        type: 'tool_result',
        id,
        output: tracked.output,
        isError: tracked.isError,
      });
    }
    this.state.push(events);
  }

  private flushOpenTools(): AgentEvent[] {
    const flushed: AgentEvent[] = [];
    for (const id of this.startedTools) {
      if (this.finishedTools.has(id)) continue;
      this.finishedTools.add(id);
      const tracked = this.tools.get(id);
      flushed.push({
        type: 'tool_result',
        id,
        output: tracked?.output ?? '',
        isError: tracked?.isError ?? false,
      });
    }
    return flushed;
  }

  private buildUsageEvent(): AgentEvent | undefined {
    const hasContext = this.contextTokens !== undefined && this.contextTokens > 0;
    if (!this.hasUsage && !hasContext) return undefined;
    return {
      type: 'usage',
      ...(this.hasUsage ? {
        inputTokens: this.inputTokens,
        outputTokens: this.outputTokens,
        cachedInputTokens: this.cachedInputTokens,
        ...(this.cacheWriteInputTokens > 0 ? { cacheWriteInputTokens: this.cacheWriteInputTokens } : {}),
        reasoningOutputTokens: this.reasoningOutputTokens,
      } : {}),
      ...(hasContext ? { contextTokens: this.contextTokens } : {}),
      ...(this.contextWindowTokens ? { contextWindowTokens: this.contextWindowTokens } : {}),
    };
  }
}

function extractTextBlock(raw: unknown): string {
  const block = object(raw);
  if (block.type !== undefined && block.type !== 'text') return '';
  return text(block.text);
}

function extractAcpExecutorError(delta: string): string | undefined {
  const match = /^\s*⚠\s*agent executor error:\s*(.+)$/s.exec(delta);
  const detail = match?.[1]?.trim();
  return detail || undefined;
}

function classifyAcpFailure(message: string, code?: unknown): AgentFailureKind {
  if (code === -32000 || /sign in|log ?in|not authenticated|authentication required/i.test(message)) {
    return 'authentication';
  }
  const base = classifyAgentFailure(message);
  if (base !== 'runtime') return base;
  if (/\bError\s+429\b|\bStatus:\s*RESOURCE_EXHAUSTED\b/i.test(message)) return 'rate_limit';
  if (/\bError\s+(?:408|500|502|503|504|529)\b|\bStatus:\s*(?:INTERNAL|UNAVAILABLE|DEADLINE_EXCEEDED)\b|upstream returned an error response/i.test(message)) {
    return 'transient';
  }
  return 'runtime';
}

function hasToolError(rawOutput: unknown): boolean {
  if (!rawOutput || typeof rawOutput !== 'object' || Array.isArray(rawOutput)) return false;
  const out = rawOutput as ObjectValue;
  if (out.error) return true;
  if (typeof out.exit_code === 'number' && out.exit_code !== 0) return true;
  if (typeof out.exitCode === 'number' && out.exitCode !== 0) return true;
  return false;
}

function extractToolOutput(rawOutput: unknown, content: unknown): string {
  if (typeof rawOutput === 'string' && rawOutput) return rawOutput;
  if (rawOutput && typeof rawOutput === 'object' && !Array.isArray(rawOutput)) {
    const out = rawOutput as ObjectValue;
    const direct = text(out.output) || text(object(out.error).message) || text(out.error);
    if (direct) return direct;
  }
  if (Array.isArray(content)) {
    const parts: string[] = [];
    for (const item of content) {
      const entry = object(item);
      const direct = extractTextBlock(entry);
      if (direct) {
        parts.push(direct);
        continue;
      }
      const nested = extractTextBlock(entry.content);
      if (nested) parts.push(nested);
    }
    if (parts.length) return parts.join('\n');
  }
  if (rawOutput && typeof rawOutput === 'object') {
    const serialized = JSON.stringify(rawOutput);
    if (serialized && serialized !== '{}') return serialized;
  }
  return '';
}
