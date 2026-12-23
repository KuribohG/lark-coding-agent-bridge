import type { AgentAvailability } from './preflight';
import type { ClaudePermissionMode, CodexSandboxMode } from '../config/permissions';
import type { ExecSandboxSettings } from '../platform/exec-sandbox';
import type { ResolvedModelProvider } from '../model-provider/types';

export type { ClaudePermissionMode } from '../config/permissions';

/** Execution semantics, independent of native session identity and permission policy. */
export interface AgentExecutionCapabilities {
  readonly finalAnswer: 'separate-event' | 'stream';
  readonly input: 'active-turn' | 'active-session' | 'unsupported';
  readonly lifecycle?: 'process' | 'session';
}

export interface StopSettlement {
  state: 'requested' | 'quiescent' | 'unknown';
  reason?: string;
}

/** Trusted host-only turn data. It is never decoded from agent output. */
export interface NativeTurnBinding {
  session: any;
  turnId: string;
  input: any;
  invocation: any;
  signal?: AbortSignal;
  onEvent(event: any): void;
}

export type AgentFailureKind = 'rate_limit' | 'transient' | 'quota' | 'authentication' | 'delivery_unknown' | 'runtime';

export interface AgentInput {
  text: string;
  messageId: string;
  /**
   * Absolute paths of local images to attach natively to this input. The text
   * still lists every attachment, so a transport that cannot carry images
   * degrades to the agent's own file-reading tools instead of losing them.
   */
  images?: readonly string[];
}

/** Accepted means acknowledged by the transport, not yet processed by the model. */
export type AgentInputReceipt =
  | { status: 'accepted'; messageId: string; scope: 'active-turn' | 'active-session' }
  | { status: 'inactive' | 'unsupported'; messageId: string }
  | { status: 'unknown'; messageId: string; message: string };

export interface AgentQuestionOption {
  label: string;
  description?: string;
}

export interface AgentQuestion {
  question: string;
  header?: string;
  options: AgentQuestionOption[];
  multiSelect?: boolean;
}

/**
 * `async`: the run keeps going and an answer is ordinary follow-up input.
 * `blocking`: the run waits until the host calls answerUserInput for this id.
 */
export type AgentQuestionMode = 'async' | 'blocking';

/** One entry per question: the chosen labels or free text. */
export type AgentQuestionAnswer = { answers: string[][] } | { declined: string };

/** What a native background task is: a scripted multi-agent workflow, one subagent, a shell command, or anything else. */
export type AgentTaskKind = 'workflow' | 'agent' | 'shell' | 'other';
export type AgentTaskState = 'running' | 'paused' | 'completed' | 'failed' | 'stopped';
/** One agent of a native workflow, as the harness reports its progress; strings are previews. */
export interface AgentTaskMember {
  index: number;
  label?: string;
  phaseIndex?: number;
  phase?: string;
  /** The harness's own member state, e.g. start, done or error. */
  state?: string;
  agentId?: string;
  model?: string;
  prompt?: string;
  result?: string;
  error?: string;
  startedAt?: number;
  updatedAt?: number;
}

export type AgentEvent =
  | { type: 'system'; sessionId?: string; threadId?: string; cwd?: string; model?: string }
  /**
   * Background work the native agent runs on its own, such as a Claude Code workflow and its agents.
   * Events are partial: a field an event leaves out keeps its last value, so hosts merge them by id.
   */
  | {
      type: 'task';
      id: string;
      parentId?: string;
      kind?: AgentTaskKind;
      /** The harness's own task type. */
      nativeType?: string;
      state?: AgentTaskState;
      name?: string;
      description?: string;
      background?: boolean;
      summary?: string;
      error?: string;
      lastTool?: string;
      usage?: { tokens?: number; toolUses?: number; durationMs?: number };
      /** Members reported in this event, merged by index. */
      members?: AgentTaskMember[];
      membersOmitted?: number;
    }
  | { type: 'text'; delta: string }
  | { type: 'final_text'; content: string }
  /** Answer text ready before the run ends; the eventual final_text does not repeat it. */
  | { type: 'interim_answer'; content: string }
  | { type: 'thinking'; delta: string }
  | {
      type: 'user_input';
      id: string;
      mode: AgentQuestionMode;
      questions: AgentQuestion[];
      threadId?: string;
      sessionId?: string;
    }
  | { type: 'retry'; attempt: number; maxAttempts: number; delayMs: number; failureKind?: 'rate_limit' | 'transient' | 'authentication' }
  | {
      type: 'tool_use'; id: string; name: string; input: unknown;
      /**
       * How long the agent lets this call run before stopping it itself, when the adapter knows. A caller waiting
       * on the call may take one that is still out well past this for hung.
       */
      timeoutMs?: number;
    }
  | { type: 'tool_result'; id: string; output: string; isError: boolean }
  | {
      type: 'usage';
      inputTokens?: number;
      outputTokens?: number;
      cachedInputTokens?: number;
      /** Prompt tokens written to the provider cache by this run. */
      cacheWriteInputTokens?: number;
      reasoningOutputTokens?: number;
      /** Single-call / current-turn context occupancy tokens (separate from cumulative turn totals). */
      contextTokens?: number;
      contextWindowTokens?: number;
      costUsd?: number;
    }
  | { type: 'status'; content: string; code?: string }
  | {
      type: 'done';
      sessionId?: string;
      threadId?: string;
      terminationReason: 'normal' | 'interrupted' | 'timeout';
    }
  | { type: 'error'; message: string; terminationReason: 'failed' | 'interrupted' | 'timeout'; failureKind?: AgentFailureKind };

export const CLAUDE_DEFAULT_PERMISSION_MODE: ClaudePermissionMode = 'bypassPermissions';

export interface AgentRunOptions {
  nativeTurn?: NativeTurnBinding;
  /** Trusted per-run host bindings, never model-supplied environment overrides. */
  env?: Readonly<Record<string, string>>;
  /** Optional provisional answer deltas, separate from the authoritative final_text event. */
  onMessageDelta?: (itemId: string, delta: string) => void;
  /** Absolute hard deadline, enforced by the adapter's independent watchdog. */
  deadlineAt?: number;
  runId: string;
  prompt: string;
  /** Trusted host instructions; overrides the adapter default for this run. */
  systemPrompt?: string;
  cwd?: string;
  sessionId?: string;
  threadId?: string;
  /** Run a side question from a snapshot; never append to the parent session. */
  forkSession?: boolean;
  /** Leave no resumable session behind; for forks whose answer is all that matters. */
  ephemeralSession?: boolean;
  model?: string;
  /** Backend-specific routing for a provider-qualified model selection. */
  modelProvider?: ResolvedModelProvider;
  /** Original selection, including native or a service that no longer exists. */
  requestedProviderId?: string;
  reasoningEffort?: import('./model-settings').ReasoningEffort;
  /** Enable 1M context window routing for this run when supported. */
  context1m?: boolean;
  /** Additional workspace directories to grant read/write access when supported (e.g. AGY `--add-dir`). */
  additionalDirs?: readonly string[];
  images?: readonly string[];
  sandbox?: CodexSandboxMode;
  permissionMode?: ClaudePermissionMode;
  /** Kernel-level (Landlock) write allowlist for this run and its descendants. */
  execSandbox?: ExecSandboxSettings;
  /**
   * Grace period (ms) between SIGTERM and SIGKILL when stop() is called on
   * the returned run. Lets the agent (and any subprocess it spawned, e.g.
   * lark-cli mid-OAuth) clean up before the kernel reaps the tree.
   * Adapters that don't kill via signals are free to ignore this. Defaults
   * are adapter-specific.
  */
  stopGraceMs?: number;
  /** The host can present questions to a user and answer them; enables blocking question tools. */
  userQuestions?: boolean;
  /** Deliver text written before tool calls as part of the final answer (backends without a commentary channel). */
  answerIncludesInterimText?: boolean;
  /**
   * Report the model's own thinking as `thinking` events where the backend otherwise keeps it back. For a host
   * that folds reasoning away until someone asks for it: shown in line, it buries the answer.
   */
  rawThinking?: boolean;
  /** Run under a detached run host so a bridge restart can reattach; ignored by adapters without host support. */
  host?: import('./run-host').RunHostBinding;
  /**
   * Keep the signals of this run's processes among the runs of one cell; ignored by adapters whose agent does not run
   * as a process of its own on this machine.
   */
  signalCell?: import('../platform/signal-cell').SignalCell;
}

/** The first stop request owns the cause; transport cleanup must not replace it. */
export type RunStopReason = 'cancelled' | 'deadline' | 'idle' | 'shutdown' | 'yield' | 'input' | 'cleanup';

export interface AgentRun {
  readonly runId: string;
  readonly events: AsyncIterable<AgentEvent>;
  /** Consumers must not infer capabilities from the agent name. */
  readonly capabilities: AgentExecutionCapabilities;
  /** stop('shutdown') detaches from the native process, which keeps running for the next bridge process to reattach. */
  readonly detachOnShutdown?: boolean;
  sendInput?(input: AgentInput): Promise<AgentInputReceipt>;
  /** Resolve a pending blocking user_input request; inactive when it is no longer waiting. */
  answerUserInput?(id: string, answer: AgentQuestionAnswer): Promise<'accepted' | 'inactive'>;
  stop(reason?: RunStopReason): Promise<void>;
  /** Native turn drain, independent from process exit and session release. */
  waitForQuiescence?(timeoutMs: number): Promise<StopSettlement>;
  /**
   * Wait up to `timeoutMs` for the agent process to exit on its own.
   * Resolves true if it exited within the window, false if the timer
   * fired first (caller usually wants to fall back to stop()).
   *
   * Use this after a terminal stream event (`done` / `error`): the
   * stream-json `result` line arrives before claude has actually closed
   * stdout — there's a brief telemetry/cleanup tail in between. Calling
   * stop() in that window forces a SIGTERM and the run exits with code
   * 143 instead of 0; waiting it out lets it exit cleanly.
   */
  waitForExit(timeoutMs: number): Promise<boolean>;
}

/** Transport run before `withExecutionContract` attaches capabilities and failure kinds. */
export type NativeAgentRun = Omit<AgentRun, 'capabilities'>;

/**
 * The bridge bot's own IM identity, resolved by the channel after the WS
 * handshake (`/open-apis/bot/v3/info`). Injected into adapters so the agent
 * system prompt can state "this open_id is you" with the real value.
 */
export interface AgentBotIdentity {
  openId: string;
  name?: string;
}

export interface PreparedAgentRun {
  readonly modelSettings: Readonly<import('./model-settings').ModelSettings>;
  readonly provider?: Readonly<{ id: string; requestedId?: string }>;
  start(): AgentRun;
}

export interface AgentAdapter {
  modelProviderState?(): Promise<{ id: string; displayName: string; fixedUntilRestart: boolean; model?: string }>;
  readonly id: string;
  readonly displayName: string;
  readonly capabilities: AgentExecutionCapabilities;
  isAvailable(): Promise<boolean>;
  checkAvailability?(): Promise<AgentAvailability>;
  /** Preparation resolves the effective configuration; only its result can start an attempt. */
  prepareRun(opts: AgentRunOptions): Promise<PreparedAgentRun>;
  /**
   * Late-bound identity injection: the adapter is constructed before the
   * channel connects, so the channel calls this once botIdentity is known.
   * Adapters that don't bake identity into their prompts may omit it.
   */
  setBotIdentity?(identity: AgentBotIdentity): void;
  /**
   * Why replacing this adapter with `next` right now would disrupt active
   * runs (e.g. a shared daemon would have to restart), or undefined when the
   * swap is safe. Hot reload defers the swap until the adapter is idle.
   */
  replacementBlocker?(next: AgentAdapter, context: { providersChanged: boolean }): Promise<string | undefined> | string | undefined;
  /**
   * Release long-lived transport resources (shared daemons, host processes).
   * Called when the bridge drops this adapter; an adapter that keeps serving
   * active runs waits for them instead of cutting them off. `waitMs` bounds
   * that drain, so a stopping process can ask for a short one.
   */
  shutdown?(waitMs?: number): Promise<void>;
}
