import type { AgentEvent, AgentTaskKind, AgentTaskState } from '../agent/types';

export type ProgressPhase =
  | 'starting'
  | 'thinking'
  | 'tool_running'
  | 'streaming'
  | 'retrying'
  | 'waiting_input'
  | 'finishing'
  | 'completed'
  | 'interrupted'
  | 'error'
  | 'timeout';

export interface ActiveToolProgress {
  id: string;
  name: string;
  input: unknown;
  startedAt: number;
}

export interface CompletedToolProgress {
  id: string;
  name: string;
  input: unknown;
  status: 'done' | 'error';
  startedAt: number;
  finishedAt: number;
  durationMs: number;
  outputPreview?: string;
}

export interface ProgressTextEntry {
  text: string;
  at: number;
}

export interface ProgressNoticeEntry {
  code?: string;
  content: string;
  at: number;
}

export interface ProgressRetryInfo {
  attempt: number;
  maxAttempts: number;
  delayMs: number;
  failureKind?: 'rate_limit' | 'transient' | 'authentication';
  at: number;
}

export interface ProgressTaskEntry {
  id: string;
  kind?: AgentTaskKind;
  state: AgentTaskState;
  name?: string;
  description?: string;
  summary?: string;
  lastTool?: string;
  error?: string;
  updatedAt: number;
}

export interface ProgressUsageInfo {
  inputTokens?: number;
  outputTokens?: number;
  cachedInputTokens?: number;
  contextTokens?: number;
  contextWindowTokens?: number;
  costUsd?: number;
  updatedAt: number;
}

export interface RunProgressSnapshot {
  runId: string;
  scopeId: string;
  agentId: string;
  agentName: string;
  model?: string;
  reasoningEffort?: string;
  startedAt: number;
  endedAt?: number;
  lastEventAt: number;
  snapshotAt: number;
  phase: ProgressPhase;
  toolTotal: number;
  toolCompleted: number;
  toolFailed: number;
  textSegments: number;
  retryCount: number;
  inFlightTools: readonly ActiveToolProgress[];
  recentTools: readonly CompletedToolProgress[];
  tasks: readonly ProgressTaskEntry[];
  recentTexts: readonly ProgressTextEntry[];
  thinkingPreview?: string;
  activeRetry?: ProgressRetryInfo;
  recentNotices: readonly ProgressNoticeEntry[];
  waitingQuestion?: string;
  usage?: ProgressUsageInfo;
  errorMessage?: string;
}

export interface RunProgressTrackerOptions {
  runId: string;
  scopeId: string;
  agentId: string;
  agentName: string;
  model?: string;
  reasoningEffort?: string;
  startedAt: number;
  now?: () => number;
}

const MAX_IN_FLIGHT_TOOLS = 20;
const MAX_RECENT_TOOLS = 8;
const MAX_TASKS = 20;
const MAX_RECENT_TEXTS = 3;
const MAX_RECENT_NOTICES = 3;
const MAX_TEXT_BUFFER_CHARS = 1200;
const MAX_TEXT_ENTRY_CHARS = 450;
const MAX_THINKING_CHARS = 500;
const MAX_ERROR_OUTPUT_CHARS = 220;
const MAX_NOTICE_CHARS = 300;
const MAX_QUESTION_CHARS = 160;
const MAX_TOOL_INPUT_FIELD_CHARS = 200;
const MAX_TOOL_INPUT_KEYS = 8;

const PREFERRED_TOOL_INPUT_KEYS = [
  'command',
  'CommandLine',
  'file_path',
  'path',
  'Path',
  'pattern',
  'url',
  'query',
  'description',
  'subagent_type',
  'TargetFile',
  'DirectoryPath',
  'Query',
  'SearchPath',
] as const;

/**
 * Bounded, read-only observer of one active agent run's event stream.
 * Designed for multi-hour runs: memory stays O(1) regardless of how many
 * tool calls or text deltas the run produces.
 */
export class RunProgressTracker {
  private readonly runId: string;
  private readonly scopeId: string;
  private readonly agentId: string;
  private readonly agentName: string;
  private readonly startedAt: number;
  private readonly now: () => number;
  private model?: string;
  private reasoningEffort?: string;
  private endedAt?: number;
  private lastEventAt: number;
  private phase: ProgressPhase = 'starting';
  private toolTotal = 0;
  private toolCompleted = 0;
  private toolFailed = 0;
  private textSegments = 0;
  private retryCount = 0;
  private readonly inFlightTools = new Map<string, ActiveToolProgress>();
  private readonly recentTools: CompletedToolProgress[] = [];
  private readonly tasks = new Map<string, ProgressTaskEntry>();
  private readonly recentTexts: ProgressTextEntry[] = [];
  private readonly recentNotices: ProgressNoticeEntry[] = [];
  private currentText = '';
  private currentTextAt?: number;
  private thinkingBuffer = '';
  private thinkingActive = false;
  private activeRetry?: ProgressRetryInfo;
  private waitingQuestion?: string;
  private usage?: ProgressUsageInfo;
  private errorMessage?: string;

  constructor(opts: RunProgressTrackerOptions) {
    this.runId = opts.runId;
    this.scopeId = opts.scopeId;
    this.agentId = opts.agentId;
    this.agentName = opts.agentName;
    this.model = opts.model;
    this.reasoningEffort = opts.reasoningEffort;
    this.startedAt = opts.startedAt;
    this.lastEventAt = opts.startedAt;
    this.now = opts.now ?? Date.now;
  }

  get ended(): boolean {
    return this.endedAt !== undefined;
  }

  observe(event: AgentEvent): void {
    const ts = this.now();
    this.lastEventAt = ts;

    if (this.activeRetry && event.type !== 'retry' && event.type !== 'usage') {
      this.activeRetry = undefined;
    }

    switch (event.type) {
      case 'system': {
        if (event.model) this.model = event.model;
        return;
      }

      case 'usage': {
        this.usage = {
          inputTokens: event.inputTokens ?? this.usage?.inputTokens,
          outputTokens: event.outputTokens ?? this.usage?.outputTokens,
          cachedInputTokens: event.cachedInputTokens ?? this.usage?.cachedInputTokens,
          contextTokens: event.contextTokens ?? this.usage?.contextTokens,
          contextWindowTokens: event.contextWindowTokens ?? this.usage?.contextWindowTokens,
          costUsd: event.costUsd ?? this.usage?.costUsd,
          updatedAt: ts,
        };
        return;
      }

      case 'task': {
        this.thinkingActive = false;
        this.waitingQuestion = undefined;
        const existing = this.tasks.get(event.id);
        if (!existing && this.tasks.size >= MAX_TASKS) {
          const oldest = this.tasks.keys().next().value;
          if (oldest !== undefined) this.tasks.delete(oldest);
        }
        const merged: ProgressTaskEntry = {
          id: event.id,
          kind: event.kind ?? existing?.kind,
          state: event.state ?? existing?.state ?? 'running',
          name: event.name ? compactWhitespace(event.name, 120) : existing?.name,
          description: event.description ? compactWhitespace(event.description, 160) : existing?.description,
          summary: event.summary ? compactWhitespace(event.summary, 200) : existing?.summary,
          lastTool: event.lastTool ? compactWhitespace(event.lastTool, 80) : existing?.lastTool,
          error: event.error ? compactWhitespace(event.error, 200) : existing?.error,
          updatedAt: ts,
        };
        this.tasks.delete(event.id);
        this.tasks.set(event.id, merged);
        if (merged.state === 'running' && this.phase === 'starting') {
          this.phase = 'tool_running';
        }
        return;
      }

      case 'thinking': {
        this.flushCurrentText(ts);
        this.waitingQuestion = undefined;
        if (!this.thinkingActive) {
          this.thinkingBuffer = '';
          this.thinkingActive = true;
        }
        this.thinkingBuffer = appendBoundedTail(this.thinkingBuffer, event.delta, MAX_THINKING_CHARS);
        if (this.inFlightTools.size === 0) this.phase = 'thinking';
        return;
      }

      case 'text': {
        this.thinkingActive = false;
        this.waitingQuestion = undefined;
        if (!this.currentText) this.currentTextAt = ts;
        this.currentText = appendBoundedTail(this.currentText, event.delta, MAX_TEXT_BUFFER_CHARS);
        this.currentTextAt = ts;
        this.phase = 'streaming';
        return;
      }

      case 'interim_answer': {
        this.flushCurrentText(ts);
        this.thinkingActive = false;
        this.waitingQuestion = undefined;
        this.pushTextEntry(event.content, ts);
        return;
      }

      case 'tool_use': {
        this.flushCurrentText(ts);
        this.thinkingActive = false;
        this.waitingQuestion = undefined;
        this.toolTotal += 1;
        if (this.inFlightTools.size >= MAX_IN_FLIGHT_TOOLS && !this.inFlightTools.has(event.id)) {
          const oldest = this.inFlightTools.keys().next().value;
          if (oldest !== undefined) this.inFlightTools.delete(oldest);
        }
        this.inFlightTools.set(event.id, {
          id: event.id,
          name: event.name,
          input: compactToolInput(event.input),
          startedAt: ts,
        });
        this.phase = 'tool_running';
        return;
      }

      case 'tool_result': {
        this.thinkingActive = false;
        const active = this.inFlightTools.get(event.id);
        this.inFlightTools.delete(event.id);
        if (event.isError) this.toolFailed += 1;
        else this.toolCompleted += 1;
        const startedAt = active?.startedAt ?? ts;
        const entry: CompletedToolProgress = {
          id: event.id,
          name: active?.name ?? 'tool',
          input: active?.input,
          status: event.isError ? 'error' : 'done',
          startedAt,
          finishedAt: ts,
          durationMs: Math.max(0, ts - startedAt),
          ...(event.isError && event.output
            ? { outputPreview: compactErrorPreview(event.output, MAX_ERROR_OUTPUT_CHARS) }
            : {}),
        };
        this.recentTools.push(entry);
        if (this.recentTools.length > MAX_RECENT_TOOLS) this.recentTools.shift();
        if (this.inFlightTools.size === 0 && this.phase === 'tool_running') {
          this.phase = 'thinking';
        }
        return;
      }

      case 'retry': {
        this.flushCurrentText(ts);
        this.thinkingActive = false;
        this.waitingQuestion = undefined;
        this.inFlightTools.clear();
        this.retryCount += 1;
        this.activeRetry = {
          attempt: event.attempt,
          maxAttempts: event.maxAttempts,
          delayMs: event.delayMs,
          failureKind: event.failureKind,
          at: ts,
        };
        this.phase = 'retrying';
        return;
      }

      case 'status': {
        this.flushCurrentText(ts);
        const content = compactWhitespace(event.content, MAX_NOTICE_CHARS);
        if (content) {
          this.recentNotices.push({
            ...(event.code ? { code: event.code } : {}),
            content,
            at: ts,
          });
          if (this.recentNotices.length > MAX_RECENT_NOTICES) this.recentNotices.shift();
        }
        return;
      }

      case 'user_input': {
        this.flushCurrentText(ts);
        this.thinkingActive = false;
        const firstQuestion = event.questions[0]?.question;
        this.waitingQuestion = firstQuestion
          ? compactWhitespace(firstQuestion, MAX_QUESTION_CHARS)
          : '等待回复';
        this.phase = 'waiting_input';
        return;
      }

      case 'final_text': {
        this.flushCurrentText(ts);
        this.pushTextEntry(event.content, ts);
        return;
      }

      case 'done': {
        this.flushCurrentText(ts);
        const terminal: ProgressPhase =
          event.terminationReason === 'interrupted'
            ? 'interrupted'
            : event.terminationReason === 'timeout'
              ? 'timeout'
              : 'completed';
        this.markEnded(terminal, undefined, ts);
        return;
      }

      case 'error': {
        this.flushCurrentText(ts);
        const terminal: ProgressPhase =
          event.terminationReason === 'interrupted'
            ? 'interrupted'
            : event.terminationReason === 'timeout'
              ? 'timeout'
              : 'error';
        this.markEnded(terminal, event.message, ts);
        return;
      }
    }
  }

  markEnded(
    terminal: 'completed' | 'interrupted' | 'error' | 'timeout',
    errorMessage?: string,
    at = this.now(),
  ): void {
    if (this.endedAt !== undefined) return;
    this.flushCurrentText(at);
    this.endedAt = at;
    this.lastEventAt = Math.max(this.lastEventAt, at);
    this.thinkingActive = false;
    this.inFlightTools.clear();
    this.activeRetry = undefined;
    this.waitingQuestion = undefined;
    this.phase = terminal;
    if (errorMessage) this.errorMessage = compactWhitespace(errorMessage, MAX_NOTICE_CHARS);
  }

  snapshot(at = this.now(), opts: { stopping?: boolean } = {}): RunProgressSnapshot {
    const texts = [...this.recentTexts];
    const pendingText = trimTextEntry(this.currentText, MAX_TEXT_ENTRY_CHARS);
    if (pendingText && texts[texts.length - 1]?.text !== pendingText) {
      texts.push({ text: pendingText, at: this.currentTextAt ?? this.lastEventAt });
      while (texts.length > MAX_RECENT_TEXTS) texts.shift();
    }
    const thinking = this.thinkingBuffer.trim();
    const phase: ProgressPhase =
      this.endedAt === undefined && opts.stopping ? 'finishing' : this.phase;
    return {
      runId: this.runId,
      scopeId: this.scopeId,
      agentId: this.agentId,
      agentName: this.agentName,
      ...(this.model ? { model: this.model } : {}),
      ...(this.reasoningEffort ? { reasoningEffort: this.reasoningEffort } : {}),
      startedAt: this.startedAt,
      ...(this.endedAt !== undefined ? { endedAt: this.endedAt } : {}),
      lastEventAt: this.lastEventAt,
      snapshotAt: at,
      phase,
      toolTotal: this.toolTotal,
      toolCompleted: this.toolCompleted,
      toolFailed: this.toolFailed,
      textSegments: this.textSegments + (pendingText ? 1 : 0),
      retryCount: this.retryCount,
      inFlightTools: [...this.inFlightTools.values()].map(tool => ({ ...tool })),
      recentTools: this.recentTools.map(tool => ({ ...tool })),
      tasks: [...this.tasks.values()].map(task => ({ ...task })),
      recentTexts: texts,
      ...(thinking ? { thinkingPreview: trimTextEntry(thinking, MAX_THINKING_CHARS) } : {}),
      ...(this.activeRetry ? { activeRetry: { ...this.activeRetry } } : {}),
      recentNotices: this.recentNotices.map(notice => ({ ...notice })),
      ...(this.waitingQuestion ? { waitingQuestion: this.waitingQuestion } : {}),
      ...(this.usage ? { usage: { ...this.usage } } : {}),
      ...(this.errorMessage ? { errorMessage: this.errorMessage } : {}),
    };
  }

  private flushCurrentText(at: number): void {
    const trimmed = this.currentText.trim();
    this.currentText = '';
    const textAt = this.currentTextAt ?? at;
    this.currentTextAt = undefined;
    if (!trimmed) return;
    this.pushTextEntry(trimmed, textAt);
  }

  private pushTextEntry(raw: string, at: number): void {
    const cleaned = trimTextEntry(raw, MAX_TEXT_ENTRY_CHARS);
    if (!cleaned) return;
    if (this.recentTexts[this.recentTexts.length - 1]?.text === cleaned) return;
    this.textSegments += 1;
    this.recentTexts.push({ text: cleaned, at });
    if (this.recentTexts.length > MAX_RECENT_TEXTS) this.recentTexts.shift();
  }
}

function compactToolInput(input: unknown): unknown {
  if (!input || typeof input !== 'object' || Array.isArray(input)) return undefined;
  const record = input as Record<string, unknown>;
  const out: Record<string, string> = {};
  let count = 0;
  for (const key of PREFERRED_TOOL_INPUT_KEYS) {
    const val = record[key];
    if (typeof val === 'string' && val.trim()) {
      out[key] = truncateSingleLine(val, MAX_TOOL_INPUT_FIELD_CHARS);
      count += 1;
      if (count >= MAX_TOOL_INPUT_KEYS) return out;
    }
  }
  if (count > 0) return out;
  for (const [key, val] of Object.entries(record)) {
    if (typeof val === 'string' && val.trim()) {
      out[key] = truncateSingleLine(val, MAX_TOOL_INPUT_FIELD_CHARS);
      count += 1;
      if (count >= 3) break;
    }
  }
  return count > 0 ? out : undefined;
}

function appendBoundedTail(existing: string, delta: string, maxChars: number): string {
  if (!delta) return existing;
  const combined = existing + delta;
  if (combined.length <= maxChars) return combined;
  return `…${combined.slice(-(maxChars - 1))}`;
}

function trimTextEntry(raw: string, maxChars: number): string {
  const normalized = raw.replace(/\r\n/g, '\n').replace(/\n{3,}/g, '\n\n').trim();
  if (!normalized) return '';
  if (normalized.length <= maxChars) return normalized;
  return `${normalized.slice(0, maxChars - 1).trimEnd()}…`;
}

function compactErrorPreview(raw: string, maxChars: number): string {
  const lines = raw
    .replace(/\r\n/g, '\n')
    .split('\n')
    .map(line => line.trim())
    .filter(Boolean);
  if (lines.length === 0) return '';
  const joined = lines.slice(0, 2).join(' | ');
  return joined.length > maxChars ? `${joined.slice(0, maxChars - 1)}…` : joined;
}

function compactWhitespace(raw: string, maxChars: number): string {
  const oneLine = raw.replace(/\s+/g, ' ').trim();
  if (!oneLine) return '';
  return oneLine.length > maxChars ? `${oneLine.slice(0, maxChars - 1)}…` : oneLine;
}

function truncateSingleLine(raw: string, maxChars: number): string {
  const oneLine = raw.replace(/\s+/g, ' ').trim();
  return oneLine.length > maxChars ? `${oneLine.slice(0, maxChars - 1)}…` : oneLine;
}
