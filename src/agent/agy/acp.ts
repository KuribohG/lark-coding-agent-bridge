import { readFileSync } from 'node:fs';
import { basename } from 'node:path';
import type { Readable, Writable } from 'node:stream';
import { getBuildInfo } from '../../build-info';
import type { CodexSandboxMode } from '../../config/permissions';
import { log } from '../../core/logger';
import { spawnProcess, type SpawnedProcessByStdio } from '../../platform/spawn';
import { terminateChild } from '../../platform/terminate';
import { readJsonLines } from '../jsonl';
import { parseEffort } from '../model-settings';
import { hostedProcessOf, readRunHostInput, spawnAgentProcess } from '../run-host';
import type { AgentInput, AgentInputReceipt, AgentRunOptions, NativeAgentRun } from '../types';
import { AgyAcpProtocol, AgyAcpRunState } from './acp-protocol';
import { AgyAcpRpc, AgyAcpRpcError, errorMessage, object, text, type ObjectValue } from './acp-rpc';

const DEFAULT_ACK_TIMEOUT_MS = 15_000;
const EPHEMERAL_CLEANUP_TIMEOUT_MS = 5_000;
const AGY_SESSION_ID_RE = /^[a-zA-Z0-9][a-zA-Z0-9_-]{0,255}$/;
const EFFORT_ORDER = ['low', 'medium', 'high', 'xhigh', 'max'] as const;

const ACP_IMAGE_MIME: Record<string, string> = {
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  gif: 'image/gif',
  webp: 'image/webp',
};

export interface AgyAcpRunInput {
  binary: string;
  opts: AgentRunOptions;
  env: NodeJS.ProcessEnv;
  sandbox: CodexSandboxMode;
  additionalDirs?: readonly string[];
  model?: string;
  instructions?: string;
  stopGraceMs: number;
  ackTimeoutMs?: number;
}

interface InFlightPrompt {
  id: number;
  messageId?: string;
}

interface SteerWaiter {
  prevId: number;
  steerId: number;
  messageId: string;
  timer: NodeJS.Timeout;
  resolve(receipt: AgentInputReceipt): void;
}

/**
 * Runs one `agy acp` JSON-RPC process over stdio. Keeps stdin open so
 * follow-up messages steer the active turn (`session/prompt` while a turn
 * runs hands off the prior prompt and joins the running turn) and detaches
 * cleanly under `bin/run-host.mjs` on bridge shutdown.
 */
export function startAgyAcpRun(input: AgyAcpRunInput): NativeAgentRun {
  const { opts, sandbox } = input;
  const args = buildAcpArgs(sandbox, input.additionalDirs);
  const child = spawnAgentProcess(input.binary, args, {
    cwd: opts.cwd,
    env: input.env,
    stdio: ['pipe', 'pipe', 'pipe'],
  }, {
    agent: 'agy',
    deadlineAt: opts.deadlineAt,
    host: opts.host,
    execSandbox: opts.execSandbox,
    signalCell: opts.signalCell,
  }) as SpawnedProcessByStdio<Writable, Readable, Readable>;

  const hosted = hostedProcessOf(child);
  const attached = Boolean(hosted && opts.host?.attach);
  const ackTimeoutMs = input.ackTimeoutMs ?? DEFAULT_ACK_TIMEOUT_MS;
  let stopping = false;
  let stopPromise: Promise<void> | undefined;
  let exited = false;
  let ephemeralForkSessionId: string | undefined;
  let stderr = '';
  let stderrLine = '';
  let resolveExit!: () => void;
  const exit = new Promise<void>(resolve => { resolveExit = resolve; });

  const state = new AgyAcpRunState(() => {
    if (!hosted?.detached && !child.stdin.destroyed && !child.stdin.writableEnded) {
      child.stdin.end();
    }
  });
  const rpc = new AgyAcpRpc(
    line => {
      if (child.stdin.destroyed || child.stdin.writableEnded) return false;
      try {
        child.stdin.write(line, 'utf8', error => {
          if (error) {
            rpc.failPending(new Error('agy acp stdin write failed; delivery is unknown'));
            failAllWaiters('agy acp stdin write failed; delivery is unknown');
          }
        });
        return true;
      } catch {
        return false;
      }
    },
    () => exited || state.ended || child.stdin.destroyed || child.stdin.writableEnded,
  );

  const inFlight: InFlightPrompt[] = [];
  const deliveries = new Map<string, Promise<AgentInputReceipt>>();
  const waiters = new Set<SteerWaiter>();

  function settleWaiter(waiter: SteerWaiter, receipt: AgentInputReceipt): void {
    if (!waiters.delete(waiter)) return;
    clearTimeout(waiter.timer);
    waiter.resolve(receipt);
  }

  function waitForSteer(messageId: string, prevId: number, steerId: number): Promise<AgentInputReceipt> {
    return new Promise<AgentInputReceipt>(resolve => {
      const timer = setTimeout(() => {
        settleWaiter(waiter, {
          status: 'unknown',
          messageId,
          message: 'agy acp did not acknowledge the steering prompt; delivery is unknown',
        });
      }, ackTimeoutMs);
      timer.unref?.();
      const waiter: SteerWaiter = { prevId, steerId, messageId, timer, resolve };
      waiters.add(waiter);
    });
  }

  function failAllWaiters(message: string): void {
    for (const waiter of [...waiters]) {
      settleWaiter(waiter, { status: 'unknown', messageId: waiter.messageId, message });
    }
  }

  function removeInFlight(promptId: number): boolean {
    const idx = inFlight.findIndex(entry => entry.id === promptId);
    if (idx < 0) return false;
    inFlight.splice(idx, 1);
    return true;
  }

  type Settlement = { promptId: number; stopReason: string } | { promptId: number; error: Error };
  let latestSettlement: Settlement | undefined;
  function settlePrompt(outcome: Settlement): void {
    removeInFlight(outcome.promptId);
    // IDs increase with submission. A late response or RPC error from a
    // previous prompt must not overwrite the steered turn's outcome.
    if (!latestSettlement || outcome.promptId > latestSettlement.promptId) latestSettlement = outcome;
    if (inFlight.length > 0 || state.ended) return;
    if (stopping) {
      state.finish(protocol.buildInterruptedEvents('interrupted'));
    } else if ('error' in latestSettlement) {
      const { error } = latestSettlement;
      state.finish(protocol.buildErrorEvents(
        errorMessage(error),
        error instanceof AgyAcpRpcError ? error.code : undefined,
      ));
    } else {
      state.finish(latestSettlement.stopReason === 'cancelled'
        ? protocol.buildInterruptedEvents('interrupted')
        : protocol.buildCompletionEvents(latestSettlement.stopReason));
    }
  }

  function onPromptSettled(promptId: number, result: ObjectValue): void {
    protocol.recordPromptUsage(result.usage);
    const stopReason = text(result.stopReason) || 'end_turn';
    const cancelled = stopping || stopReason === 'cancelled';

    for (const waiter of [...waiters]) {
      if (waiter.prevId === promptId || waiter.steerId === promptId) {
        settleWaiter(waiter, cancelled
          ? { status: 'inactive', messageId: waiter.messageId }
          : { status: 'accepted', messageId: waiter.messageId, scope: 'active-turn' });
      }
    }

    settlePrompt({ promptId, stopReason });
  }

  function onPromptFailed(promptId: number, error: Error): void {
    for (const waiter of [...waiters]) {
      if (waiter.steerId === promptId) {
        const inactive = isAcpSteerInactive(error);
        settleWaiter(waiter, inactive
          ? { status: 'inactive', messageId: waiter.messageId }
          : { status: 'unknown', messageId: waiter.messageId, message: errorMessage(error) });
      }
    }
    settlePrompt({ promptId, error });
  }

  const protocol = new AgyAcpProtocol(state, rpc, {
    cwd: opts.cwd!,
    sandbox,
    answerIncludesInterimText: opts.answerIncludesInterimText === true,
    onInvalidJson(reason, line) {
      log.warn('agent', 'invalid-json', {
        agent: 'agy',
        pid: child.pid,
        ...(hosted ? { runHost: hosted.key } : {}),
        chars: line.length,
        head: line.slice(0, 160),
      });
      state.finish(protocol.buildErrorEvents(`agy emitted invalid JSON: ${reason}`));
      terminateChild(child, 'SIGKILL');
    },
  });

  child.stderr.on('data', (chunk: Buffer) => {
    const str = chunk.toString('utf8');
    stderr = (stderr + str).slice(-65_536);
    stderrLine += str;
    for (;;) {
      const nl = stderrLine.indexOf('\n');
      if (nl < 0) break;
      const line = stderrLine.slice(0, nl).trim();
      stderrLine = stderrLine.slice(nl + 1);
      if (line) {
        log.warn('agent', 'stderr', { agent: 'agy', line });
        protocol.recordStderrNotice(line);
      }
    }
    stderrLine = stderrLine.slice(-65_536);
  });

  child.stdin.on('error', error => {
    if ((error as NodeJS.ErrnoException).code !== 'EPIPE') {
      log.warn('agent', 'stdin-error', { agent: 'agy', message: error.message });
    }
    rpc.failPending(new Error('agy acp input closed; delivery is unknown'));
    failAllWaiters('agy acp input closed; delivery is unknown');
  });

  const stdoutEnd = { unterminated: false };
  const stdoutDone = (async () => {
    try {
      for await (const line of readJsonLines(child.stdout.iterator({ destroyOnReturn: false }), stdoutEnd)) {
        if (state.ended || !line.trim()) continue;
        protocol.handleLine(line, stdoutEnd.unterminated);
      }
    } catch (error) {
      if (!state.ended && !stopping) {
        state.finish(protocol.buildErrorEvents(`agy acp stdout error: ${errorMessage(error)}`));
      }
    } finally {
      child.stdout.resume();
    }
  })();

  let spawnError: Error | undefined;
  child.once('error', error => {
    spawnError = error;
  });

  child.once('close', (code, signal) => {
    void stdoutDone.finally(() => {
      if (exited) return;
      exited = true;
      if (stderrLine.trim()) protocol.recordStderrNotice(stderrLine.trim());
      log.info('agent', 'exit', { agent: 'agy', pid: child.pid, code, signal });
      resolveExit();
      const cleanupId = !hosted?.detached ? ephemeralForkSessionId : undefined;
      ephemeralForkSessionId = undefined;
      if (cleanupId) cleanupEphemeralAgySession(input.binary, cleanupId, input.env);
      rpc.failPending(new Error('agy acp disconnected; delivery is unknown'));
      failAllWaiters('agy acp disconnected; delivery is unknown');
      if (!state.ended) {
        const timedOut = opts.deadlineAt !== undefined && code === 124;
        const interrupted = stopping || signal === 'SIGINT' || signal === 'SIGTERM';
        if (timedOut) {
          state.finish(protocol.buildInterruptedEvents('timeout'));
        } else if (interrupted) {
          state.finish(protocol.buildInterruptedEvents('interrupted'));
        } else {
          const message = spawnError?.message
            || stderr.trim()
            || `agy acp exited with code ${code} without a result`;
          state.finish(protocol.buildErrorEvents(message));
        }
      }
    });
  });

  log.info('agent', attached ? 'attach' : 'spawn', {
    agent: 'agy',
    transport: 'acp',
    pid: child.pid,
    cwd: opts.cwd,
    ...(hosted ? { runHost: hosted.key } : {}),
  });

  const ready = attached
    ? restoreHostedRequests(opts.host!.key, rpc, protocol, state, inFlight, onPromptSettled, onPromptFailed,
      (messageId, prevId, steerId) => deliveries.set(messageId, waitForSteer(messageId, prevId, steerId)))
    : startSessionAndPrompt(
      input,
      rpc,
      protocol,
      inFlight,
      onPromptSettled,
      onPromptFailed,
      () => stopping,
      forkId => { ephemeralForkSessionId = forkId; },
    );

  void ready.catch(error => {
    if (state.ended) return;
    if (!stopping) {
      log.warn('agy', 'acp-startup-failed', {
        message: errorMessage(error),
        ...(error instanceof AgyAcpRpcError ? { method: error.method, code: error.code } : {}),
      });
    }
    state.finish(stopping
      ? protocol.buildInterruptedEvents('interrupted')
      : protocol.buildErrorEvents(
        errorMessage(error),
        error instanceof AgyAcpRpcError ? error.code : undefined,
      ));
  });

  async function waitForExit(timeoutMs: number): Promise<boolean> {
    if (exited) return true;
    let timer: NodeJS.Timeout | undefined;
    try {
      return await Promise.race([
        exit.then(() => true),
        new Promise<boolean>(resolve => { timer = setTimeout(() => resolve(false), timeoutMs); }),
      ]);
    } finally {
      if (timer) clearTimeout(timer);
    }
  }

  function deliverSteer({ text: promptText, messageId, images }: AgentInput): Promise<AgentInputReceipt> {
    const previous = deliveries.get(messageId);
    if (previous) return previous;
    const promise = (async (): Promise<AgentInputReceipt> => {
      try {
        await ready;
      } catch {
        return { status: 'inactive', messageId };
      }
      if (state.ended || stopping || !state.sessionId || inFlight.length === 0) {
        return { status: 'inactive', messageId };
      }
      const prevId = inFlight[inFlight.length - 1]!.id;
      const content = buildAcpPrompt(promptText, images, false);
      const sent = rpc.sendRequest('session/prompt', {
        sessionId: state.sessionId,
        prompt: content,
        // ACP acknowledges steering by settling the previous prompt. Preserve both
        // IDs in the same journal record, including when earlier steers failed.
        ...(hosted ? { _meta: { 'lark-channel-bridge/steer': { messageId, prevId } } } : {}),
      }, 0);
      if (sent.id < 0) {
        void sent.promise.catch(() => {});
        return { status: 'inactive', messageId };
      }
      const steerId = sent.id;
      inFlight.push({ id: steerId, messageId });

      const receiptPromise = waitForSteer(messageId, prevId, steerId);

      void sent.promise.then(
        result => onPromptSettled(steerId, result),
        error => onPromptFailed(steerId, error instanceof Error ? error : new Error(String(error))),
      );

      return receiptPromise;
    })();
    deliveries.set(messageId, promise);
    return promise;
  }

  return {
    runId: opts.runId,
    ...(hosted ? { detachOnShutdown: true } : {}),
    events: { [Symbol.asyncIterator]: () => state.drain() },
    sendInput: deliverSteer,
    stop(reason) {
      if (stopPromise) return stopPromise;
      stopping = true;
      if (hosted && reason === 'shutdown') {
        stopPromise = hosted.detach().then(() => waitForExit(input.stopGraceMs)).then(() => {});
        return stopPromise;
      }
      stopPromise = (async () => {
        if (!exited && !state.ended && state.sessionId) {
          rpc.notify('session/cancel', { sessionId: state.sessionId });
        }
        const cancelWindowMs = Math.min(input.stopGraceMs, 1000);
        if (!state.ended && !exited) {
          await Promise.race([
            state.waitForEnd(cancelWindowMs),
            exit,
          ]);
        }
        if (!child.stdin.destroyed && !child.stdin.writableEnded) {
          child.stdin.end();
        }
        if (await waitForExit(input.stopGraceMs)) return;
        terminateChild(child, 'SIGINT');
        if (await waitForExit(input.stopGraceMs)) return;
        terminateChild(child, 'SIGKILL');
        await waitForExit(input.stopGraceMs);
      })();
      return stopPromise;
    },
    waitForExit,
  };
}

function buildAcpArgs(sandbox: CodexSandboxMode, additionalDirs?: readonly string[]): string[] {
  const args = ['acp'];
  if (sandbox === 'workspace-write') {
    args.push('--sandbox', '--dangerously-skip-permissions');
    const dirs = [...new Set((additionalDirs ?? []).map(d => d.trim()).filter(Boolean))];
    for (const dir of dirs) args.push('--add-dir', dir);
  } else if (sandbox === 'danger-full-access') {
    args.push('--dangerously-skip-permissions');
  }
  return args;
}

async function startSessionAndPrompt(
  input: AgyAcpRunInput,
  rpc: AgyAcpRpc,
  protocol: AgyAcpProtocol,
  inFlight: InFlightPrompt[],
  onPromptSettled: (promptId: number, result: ObjectValue) => void,
  onPromptFailed: (promptId: number, error: Error) => void,
  isStopping: () => boolean,
  onEphemeralFork: (forkId: string) => void,
): Promise<void> {
  const { opts, sandbox } = input;
  const initResult = await rpc.request('initialize', {
    protocolVersion: 1,
    clientCapabilities: {},
    clientInfo: {
      name: 'lark-channel-bridge',
      version: getBuildInfo().version,
    },
  });
  if (isStopping()) return;
  if (opts.forkSession) {
    assertAcpForkSupported(initResult);
  }

  if (input.env.GEMINI_API_KEY?.trim()) {
    await rpc.request('authenticate', { methodId: 'gemini-api-key' });
    if (isStopping()) return;
  }

  const meta = input.instructions?.trim()
    ? { _meta: { antigravity: { systemPrompt: { append: input.instructions } } } }
    : {};
  const openMethod = opts.sessionId
    ? (opts.forkSession ? 'session/fork' : 'session/resume')
    : 'session/new';
  let sessionResult: ObjectValue;
  try {
    sessionResult = await rpc.request(openMethod, {
      ...(opts.sessionId ? { sessionId: opts.sessionId } : {}),
      cwd: opts.cwd,
      mcpServers: [],
      ...meta,
    });
  } catch (error) {
    if (
      openMethod === 'session/fork'
      && error instanceof AgyAcpRpcError
      && (error.code === -32601 || /method not found|unknown method|not supported/i.test(error.message))
    ) {
      throw new AgyAcpRpcError(
        `${error.message} (Antigravity ACP session/fork requires agy >= 1.5.23)`,
        { method: error.method, code: error.code, data: error.data },
      );
    }
    throw error;
  }

  const returnedSessionId = text(sessionResult.sessionId);
  if (opts.forkSession && opts.ephemeralSession && returnedSessionId && returnedSessionId !== opts.sessionId) {
    onEphemeralFork(returnedSessionId);
  }
  if (isStopping()) return;

  if (opts.forkSession) {
    if (!returnedSessionId) {
      throw new Error('agy acp session/fork did not return a forked sessionId');
    }
    if (returnedSessionId === opts.sessionId) {
      throw new Error('agy acp session/fork returned the parent sessionId instead of a distinct fork');
    }
  }
  const sessionId = returnedSessionId || opts.sessionId;
  if (!sessionId) throw new Error(`agy acp ${openMethod} did not return a sessionId`);

  if (sandbox === 'read-only') {
    await rpc.request('session/set_config_option', {
      sessionId,
      configId: 'mode',
      value: 'plan',
    });
    if (isStopping()) return;
  }

  const effectiveModel = await configureModelAndEffort(
    rpc,
    sessionId,
    sessionResult,
    input.model,
    opts.reasoningEffort ? parseEffort(opts.reasoningEffort, 'agy') : undefined,
    isStopping,
  );
  if (isStopping()) return;

  protocol.emitSessionStarted(
    sessionId,
    effectiveModel || text(object(sessionResult.models).currentModelId) || undefined,
  );

  const promptContent = buildAcpPrompt(opts.prompt, opts.images, true);
  const sent = rpc.sendRequest('session/prompt', {
    sessionId,
    prompt: promptContent,
  }, 0);
  if (sent.id < 0) {
    void sent.promise.catch(() => {});
    throw new Error('agy acp connection closed before prompt submission');
  }
  inFlight.push({ id: sent.id });
  void sent.promise.then(
    result => onPromptSettled(sent.id, result),
    error => onPromptFailed(sent.id, error instanceof Error ? error : new Error(String(error))),
  );
}

async function configureModelAndEffort(
  rpc: AgyAcpRpc,
  sessionId: string,
  sessionResult: ObjectValue,
  requestedModel: string | undefined,
  requestedEffort: string | undefined,
  isStopping: () => boolean,
): Promise<string | undefined> {
  let configOptions = Array.isArray(sessionResult.configOptions)
    ? sessionResult.configOptions.map(object)
    : [];
  const availableModels = Array.isArray(object(sessionResult.models).availableModels)
    ? (object(sessionResult.models).availableModels as unknown[]).map(raw => text(object(raw).modelId)).filter(Boolean)
    : [];

  let appliedModel = requestedModel;
  if (requestedModel) {
    const modelOptionValues = optionValuesFor(configOptions, 'model');
    if (modelOptionValues.includes(requestedModel)) {
      const updated = await rpc.request('session/set_config_option', {
        sessionId,
        configId: 'model',
        value: requestedModel,
      });
      if (Array.isArray(updated.configOptions)) {
        configOptions = updated.configOptions.map(object);
      }
    } else if (availableModels.includes(requestedModel)) {
      await rpc.request('session/set_model', {
        sessionId,
        modelId: requestedModel,
      });
    } else {
      try {
        const updated = await rpc.request('session/set_config_option', {
          sessionId,
          configId: 'model',
          value: requestedModel,
        });
        if (Array.isArray(updated.configOptions)) {
          configOptions = updated.configOptions.map(object);
        }
      } catch (error) {
        if (error instanceof AgyAcpRpcError && error.code === -32602) {
          throw new AgyAcpRpcError(
            `${error.message} (Antigravity ACP only accepts built-in model IDs; use transport = "stream-json" for customModelsConfig models)`,
            { method: error.method, code: error.code, data: error.data },
          );
        }
        throw error;
      }
    }
    if (isStopping()) return appliedModel;
  }

  if (requestedEffort) {
    const thoughtOptions = optionValuesFor(configOptions, 'thought_level');
    const selectedEffort = selectThoughtLevel(requestedEffort, thoughtOptions);
    await rpc.request('session/set_config_option', {
      sessionId,
      configId: 'thought_level',
      value: selectedEffort,
    });
  }

  return appliedModel;
}

function optionValuesFor(configOptions: readonly ObjectValue[], configId: string): string[] {
  const entry = configOptions.find(opt => text(opt.id) === configId);
  if (!entry || !Array.isArray(entry.options)) return [];
  return entry.options.map(raw => text(object(raw).value)).filter(Boolean);
}

/** Clamps a requested effort level into a model's advertised ACP thought_level options. */
export function selectThoughtLevel(requested: string, available: readonly string[]): string {
  if (available.length === 0 || available.includes(requested)) return requested;
  const reqRank = EFFORT_ORDER.indexOf(requested as typeof EFFORT_ORDER[number]);
  if (reqRank < 0) return requested;
  let bestBelow: string | undefined;
  let bestBelowRank = -1;
  let lowestAbove: string | undefined;
  let lowestAboveRank = Number.POSITIVE_INFINITY;
  for (const candidate of available) {
    const rank = EFFORT_ORDER.indexOf(candidate as typeof EFFORT_ORDER[number]);
    if (rank < 0) continue;
    if (rank <= reqRank && rank > bestBelowRank) {
      bestBelow = candidate;
      bestBelowRank = rank;
    }
    if (rank > reqRank && rank < lowestAboveRank) {
      lowestAbove = candidate;
      lowestAboveRank = rank;
    }
  }
  return bestBelow ?? lowestAbove ?? available[0]!;
}

/**
 * Restores JSON-RPC requests written by the previous bridge process before a
 * restart so replayed responses reconstruct session identity and in-flight prompts.
 */
async function restoreHostedRequests(
  key: string,
  rpc: AgyAcpRpc,
  protocol: AgyAcpProtocol,
  state: AgyAcpRunState,
  inFlight: InFlightPrompt[],
  onPromptSettled: (promptId: number, result: ObjectValue) => void,
  onPromptFailed: (promptId: number, error: Error) => void,
  restoreSteer: (messageId: string, prevId: number, steerId: number) => void,
): Promise<void> {
  const written = readRunHostInput(key);
  let sawAcp = false;
  let configuredModel: string | undefined;
  for (const line of written) {
    let message: ObjectValue;
    try {
      message = object(JSON.parse(line));
    } catch {
      continue;
    }
    if (message.jsonrpc === '2.0') sawAcp = true;
    if (!sawAcp && message.event === 'user') {
      throw new Error('run host belongs to stream-json transport, not acp');
    }
    if (message.method === undefined) {
      if (message.id !== undefined) protocol.markServerRequestAnswered(message.id);
      continue;
    }
    if (typeof message.id !== 'number') continue;
    const id = message.id;
    const method = text(message.method);
    const params = object(message.params);
    if (method === 'session/set_config_option' && text(params.configId) === 'model') {
      configuredModel = text(params.value) || configuredModel;
    } else if (method === 'session/set_model') {
      configuredModel = text(params.modelId) || configuredModel;
    }
    if (method === 'session/new' || method === 'session/resume' || method === 'session/fork') {
      rpc.restorePending(id, method, result => {
        const sid = text(result.sessionId);
        if (sid) {
          protocol.emitSessionStarted(sid, configuredModel || text(object(result.models).currentModelId) || undefined);
        }
      });
    } else if (method === 'session/prompt') {
      const steer = object(object(params._meta)['lark-channel-bridge/steer']);
      if (typeof steer.messageId === 'string' && typeof steer.prevId === 'number') {
        restoreSteer(steer.messageId, steer.prevId, id);
      }
      inFlight.push({ id });
      rpc.restorePending(
        id,
        method,
        result => onPromptSettled(id, result),
        error => onPromptFailed(id, error),
      );
    } else {
      rpc.restorePending(id, method, () => {});
    }
  }
  await state.waitForSession();
}

function buildAcpPrompt(
  promptText: string,
  images: readonly string[] | undefined,
  appendUnattachedPaths: boolean,
): Array<Record<string, unknown>> {
  const imageBlocks: Array<Record<string, unknown>> = [];
  const unattached: string[] = [];
  for (const path of images ?? []) {
    const ext = basename(path).split('.').pop()?.toLowerCase() ?? '';
    const mimeType = ACP_IMAGE_MIME[ext];
    if (!mimeType) {
      unattached.push(path);
      continue;
    }
    try {
      imageBlocks.push({
        type: 'image',
        data: readFileSync(path).toString('base64'),
        mimeType,
      });
    } catch {
      unattached.push(path);
    }
  }
  const fallback = appendUnattachedPaths && unattached.length > 0
    ? `\n\nAttached image files (absolute paths):\n${JSON.stringify(unattached)}`
    : '';
  return [
    { type: 'text', text: `${promptText}${fallback}` },
    ...imageBlocks,
  ];
}

function isAcpSteerInactive(error: Error): boolean {
  if (error instanceof AgyAcpRpcError) {
    if (error.code === -32002) return true;
    return /session.*not found|not active|closed|cancelled|canceled|already ended/i.test(error.message);
  }
  return false;
}

function assertAcpForkSupported(initResult: ObjectValue): void {
  const agentCaps = object(initResult.agentCapabilities);
  const rawSessionCaps = agentCaps.sessionCapabilities ?? agentCaps.session_capabilities;
  if (!rawSessionCaps || typeof rawSessionCaps !== 'object' || Array.isArray(rawSessionCaps)) return;
  const forkCap = (rawSessionCaps as ObjectValue).fork;
  if (forkCap !== undefined && forkCap !== null && forkCap !== false) return;
  const version = text(object(initResult.agentInfo).version);
  const label = version ? `Antigravity ACP server (${version})` : 'Antigravity ACP server';
  throw new AgyAcpRpcError(
    `${label} does not support session/fork (requires agy >= 1.5.23)`,
    { method: 'session/fork', code: -32601 },
  );
}

/**
 * Deletes a throwaway forked conversation once its `agy acp` process has
 * exited so `/btw` and cache-keepalive forks do not accumulate saved DBs.
 */
function cleanupEphemeralAgySession(
  binary: string,
  sessionId: string,
  env: NodeJS.ProcessEnv,
): void {
  if (!AGY_SESSION_ID_RE.test(sessionId)) return;
  try {
    const child = spawnProcess(binary, ['conversations', 'clean', '-y', '--', sessionId], {
      env,
      stdio: 'ignore',
    });
    const timer = setTimeout(() => {
      terminateChild(child, 'SIGKILL');
    }, EPHEMERAL_CLEANUP_TIMEOUT_MS);
    timer.unref?.();
    child.once('error', error => {
      clearTimeout(timer);
      log.warn('agy', 'ephemeral-fork-cleanup-failed', { sessionId, message: errorMessage(error) });
    });
    child.once('close', code => {
      clearTimeout(timer);
      if (code && code !== 0) {
        log.warn('agy', 'ephemeral-fork-cleanup-failed', { sessionId, code });
      }
    });
    child.unref?.();
  } catch (error) {
    log.warn('agy', 'ephemeral-fork-cleanup-failed', { sessionId, message: errorMessage(error) });
  }
}
