import { mkdir } from 'node:fs/promises';
import { defaultWorkspaceFor } from '../agent/state-layout';
import type { AgentCapability } from '../agent/capability';
import { resolveModelArg } from '../agent/models';
import type { AgentAdapter, AgentEvent } from '../agent/types';
import type { RunProfileConfig } from '../config/profile-schema';
import type { AccessDecision } from '../policy/access';
import {
  evaluateRunPolicy,
  type AgentAttachment,
  type RunPolicyAllow,
  type RunPolicyReject,
  type ScopeContext,
} from '../policy/run-policy';
import {
  resolveWorkingDirectory,
  type WorkingDirectoryRejectReason,
  type WorkingDirectoryResolveResult,
} from '../policy/workspace';
import type { RunExecution, RunExecutor } from '../runtime/run-executor';
import { RunRejected, type RunRejectedCode } from '../runtime/errors';
import type { SessionCatalog } from '../session/catalog';
import { flushSessionState, SESSION_SAVE_FAILED } from '../session/persistence';
import type { SessionStore } from '../session/store';
import type { WorkspaceStore } from '../workspace/store';

export interface RunFlowContextInput {
  scopeId: string;
  fork?: {
    executionScopeId: string;
    prompt(parentId: string, policy: RunPolicyAllow): string;
    /** Do not keep the forked session on disk. */
    ephemeral?: boolean;
  };
  scope: ScopeContext;
  prompt: string;
  systemPrompt?: string;
  attachments: AgentAttachment[];
  access: AccessDecision;
  capability: AgentCapability;
  profileConfig: RunProfileConfig;
  sessions: SessionStore;
  sessionCatalog?: SessionCatalog;
  workspaces: WorkspaceStore;
  now: number;
}

export interface StartRunFlowInput extends RunFlowContextInput {
  /** Called on acceptance or when the executor cannot rule out submission, before the error is translated. */
  onPossibleSubmission?(): void;
  /** Snapshot the adapter before asynchronous policy checks and queue waits. */
  agent?: AgentAdapter;
  env?: Readonly<Record<string, string>>;
  signal?: AbortSignal;
  executionId?: string;
  deadlineAt?: number;
  modelSettings?: import('../agent/model-settings').ModelSettings;
  context1m?: boolean;
  additionalDirs?: readonly string[];
  executor: RunExecutor;
  stopGraceMs?: number;
  userQuestions?: boolean;
  answerIncludesInterimText?: boolean;
  rawThinking?: boolean;
  host?: import('../agent/run-host').RunHostBinding;
  observability?: {
    profile: string;
    agent: string;
    source: string;
    stage: string;
  };
}

export type RunFlowRejectCode =
  | 'parent-session-missing'
  | 'session-persist-failed'
  | WorkingDirectoryRejectReason
  | RunPolicyReject['rejectReason']['code']
  | RunRejectedCode;

export type StartRunFlowResult =
  | {
      ok: true;
      execution: RunExecution;
      policy: RunPolicyAllow;
      cwdRealpath: string;
      resumeFrom?: string;
    }
  | {
      ok: false;
      rejectReason: {
        code: RunFlowRejectCode;
        userVisible: string;
      };
      workspace?: WorkingDirectoryResolveResult;
    };

export type RunFlowContextResult =
  | {
      ok: true;
      policy: RunPolicyAllow;
      workspace: Extract<WorkingDirectoryResolveResult, { ok: true }>;
      sessionId?: string;
      threadId?: string;
      resumeFrom?: string;
    }
  | Extract<StartRunFlowResult, { ok: false }>;

export interface RecordRunSessionEventInput {
  scopeId: string;
  sessions: SessionStore;
  sessionCatalog?: SessionCatalog;
  capability: AgentCapability;
  policy: RunPolicyAllow;
  event: AgentEvent;
}

/** Resolve policy, workspace, and resumable identity without spawning an agent. */
export async function resolveRunFlowContext(
  input: RunFlowContextInput,
): Promise<RunFlowContextResult> {
  const scopedCwd = input.workspaces.cwdFor(input.scopeId);
  const fallbackCwd = scopedCwd ? undefined : defaultWorkspaceFor(input.profileConfig, input.capability.agentId);
  if (fallbackCwd) await mkdir(fallbackCwd, { recursive: true, mode: 0o700 }).catch(() => undefined);
  const requestedCwd = scopedCwd ?? fallbackCwd ?? '';
  const workspace = await resolveWorkingDirectory(requestedCwd);
  if (!workspace.ok) {
    return {
      ok: false,
      rejectReason: {
        code: workspace.reason,
        userVisible: workspace.userVisible,
      },
      workspace,
    };
  }

  const policy = evaluateRunPolicy({
    scope: input.scope,
    attachments: input.attachments,
    prompt: input.prompt,
    systemPrompt: input.systemPrompt,
    requestedCwd,
    cwdRealpath: workspace.cwdRealpath,
    access: input.access,
    capability: input.capability,
    profileConfig: input.profileConfig,
    now: input.now,
  });
  if (!policy.ok) {
    return {
      ok: false,
      rejectReason: policy.rejectReason,
      workspace,
    };
  }

  let resumeFrom: string | undefined;
  let sessionId: string | undefined;
  let threadId: string | undefined;
  if (input.sessionCatalog) {
    const catalogEntry = input.sessionCatalog.activeFor({
      scopeId: input.scopeId,
      agentId: input.capability.agentId,
      cwdRealpath: workspace.cwdRealpath,
      policyFingerprint: policy.policyFingerprint,
    });
    if (input.capability.sessionIdField === 'sessionId' && catalogEntry?.sessionId) {
      sessionId = catalogEntry.sessionId;
      resumeFrom = sessionId;
    } else if (input.capability.sessionIdField === 'threadId' && catalogEntry?.threadId) {
      threadId = catalogEntry.threadId;
      resumeFrom = threadId;
    }
  }
  if (!resumeFrom && input.capability.legacySessionStore && input.scope.source !== 'channel'
    && !input.sessionCatalog?.hasHistory({
      scopeId: input.scopeId,
      agentId: input.capability.agentId,
      cwdRealpath: workspace.cwdRealpath,
    })) {
    resumeFrom = input.sessions.resumeFor(input.scopeId, workspace.cwdRealpath);
    sessionId = resumeFrom;
    const stale = input.sessions.getRaw(input.scopeId);
    if (!input.fork && !resumeFrom && stale?.cwd && stale.cwd !== workspace.cwdRealpath) {
      input.sessions.clear(input.scopeId);
    }
  }

  if (input.fork) {
    if (input.fork.executionScopeId === input.scopeId) throw new Error('fork must use a separate execution scope');
    if (!resumeFrom) return {
      ok: false,
      rejectReason: { code: 'parent-session-missing', userVisible: '当前还没有可用的主会话，请先在这里发送一条普通消息，再使用 /btw。' },
    };
    policy.prompt = input.fork.prompt(resumeFrom, policy);
  }

  return {
    ok: true,
    policy,
    workspace,
    ...(resumeFrom ? { resumeFrom } : {}),
    ...(sessionId ? { sessionId } : {}),
    ...(threadId ? { threadId } : {}),
  };
}

export async function startRunFlow(input: StartRunFlowInput): Promise<StartRunFlowResult> {
  // A failed switch may have updated only some files. Retry before using the in-memory selection.
  try {
    await flushSessionState(input);
  } catch {
    return { ok: false, rejectReason: { code: 'session-persist-failed', userVisible: SESSION_SAVE_FAILED } };
  }
  const context = await resolveRunFlowContext(input);
  if (!context.ok) return context;
  const { policy, workspace, resumeFrom, sessionId, threadId } = context;

  let execution: RunExecution;
  try {
    execution = await input.executor.submit({
      agent: input.agent,
      // Capability, workspace and session above were resolved for this engine; a fork's own scope
      // (`btw:…`, `cache-keepalive:…`) carries no engine pin, so an unbound submit would fall back
      // to the profile default and resume this engine's session with another CLI.
      ...(input.agent ? {} : { agentKind: input.capability.agentId }),
      env: input.env,
      signal: input.signal,
      executionId: input.executionId,
      deadlineAt: input.deadlineAt,
      scopeId: input.fork?.executionScopeId ?? input.scopeId,
      policy,
      systemPrompt: input.systemPrompt,
      forkSession: Boolean(input.fork),
      ephemeralSession: input.fork?.ephemeral,
      sessionId,
      threadId,
      ...(input.modelSettings ?? {
        model: resolveModelArg(input.capability.agentId, input.profileConfig.preferences.model),
        ...(input.profileConfig.preferences.modelProvider ? { provider: input.profileConfig.preferences.modelProvider } : {}),
        reasoningEffort: input.profileConfig.preferences.reasoningEffort,
      }),
      ...(input.context1m !== undefined
        ? { context1m: input.context1m }
        : input.profileConfig.preferences.context1m !== undefined
          ? { context1m: input.profileConfig.preferences.context1m }
          : {}),
      ...(input.additionalDirs ? { additionalDirs: input.additionalDirs } : {}),
      images:
        input.capability.imageInput === 'paths'
          ? policy.attachments
              .filter((attachment) => attachment.kind === 'image' && attachment.decision === 'accepted')
              .map((attachment) => attachment.path)
              .filter((path): path is string => Boolean(path))
          : undefined,
      stopGraceMs: input.stopGraceMs,
      userQuestions: input.userQuestions,
      answerIncludesInterimText: input.answerIncludesInterimText,
      ...(input.rawThinking ? { rawThinking: true } : {}),
      host: input.host,
      observability: input.observability,
    });
  } catch (err) {
    if ((err as { confirmedNotSubmitted?: boolean } | null)?.confirmedNotSubmitted !== true) input.onPossibleSubmission?.();
    if (err instanceof RunRejected) {
      return {
        ok: false,
        rejectReason: {
          code: err.code,
          userVisible:
            err.code === 'run-cancelled' ? '任务已取消，未启动。'
              : err.code === 'reconnect-in-progress'
              ? '当前 bot 正在重连，稍后会继续处理新消息。'
              : err.code === 'run-already-active'
                ? '当前会话已有运行在执行，请稍后再试或先停止当前运行。'
              : '当前无法发起运行，请稍后重试。',
        },
        workspace,
      };
    }
    throw err;
  }

  input.onPossibleSubmission?.();
  return {
    ok: true,
    execution,
    policy,
    cwdRealpath: workspace.cwdRealpath,
    ...(resumeFrom ? { resumeFrom } : {}),
  };
}

export function recordRunSessionEvent(input: RecordRunSessionEventInput): void {
  if (input.event.type !== 'system') return;
  if (input.capability.sessionIdField === 'sessionId' && input.event.sessionId) {
    const cwdRealpath = input.event.cwd ?? input.policy.cwdRealpath;
    if (input.capability.legacySessionStore) {
      input.sessions.set(input.scopeId, input.event.sessionId, cwdRealpath);
    }
    input.sessionCatalog?.upsertActive({
      scopeId: input.scopeId,
      agentId: input.capability.agentId,
      cwdRealpath,
      policyFingerprint: input.policy.policyFingerprint,
      sessionId: input.event.sessionId,
    });
    return;
  }
  if (input.capability.sessionIdField === 'threadId' && input.event.threadId) {
    input.sessionCatalog?.upsertActive({
      scopeId: input.scopeId,
      agentId: input.capability.agentId,
      cwdRealpath: input.policy.cwdRealpath,
      policyFingerprint: input.policy.policyFingerprint,
      threadId: input.event.threadId,
    });
  }
}
