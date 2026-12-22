import type { ChildProcess } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFile, rm } from 'node:fs/promises';
import { join } from 'node:path';
import type { AgentRun } from '../types';
import { writeFileAtomic } from '../../platform/atomic-write';
import { log } from '../../core/logger';
import { spawnProcess } from '../../platform/spawn';
import { terminateChild } from '../../platform/terminate';
import { liveRunHosts } from '../run-host';
import type { ManagedCodexConfig } from './managed-config';

const COMMAND_TIMEOUT_MS = 30_000;
const OUTPUT_LIMIT = 32_000;

export interface CodexAppServerDaemonStatus {
  status: 'running' | 'started';
  /** A required restart was postponed because runs are still attached. */
  restartDeferred?: boolean;
  backend?: string;
  pid?: number;
  managedCodexPath?: string;
  managedCodexVersion?: string;
  socketPath?: string;
  cliVersion?: string;
  appServerVersion?: string;
}

interface DaemonCommandResult {
  exitCode: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  stderr: string;
}

const inFlight = new Map<string, Promise<void>>();
const preparing = new Map<string, number>();
const generations = new Map<string, { socketPath?: string; attachmentFingerprint?: string }>();
/** Runs attached to each daemon in this process; an env change restarts the daemon only at zero. */
const attached = new Map<string, number>();
const deferredLogged = new Set<string>();
const idleListeners = new Set<() => void>();

/** Runs currently attached to the daemon for this binary and Codex home. */
export function attachedDaemonRuns(binary: string, codexHome: string | undefined): number {
  return attached.get(daemonKey({ binary, env: { CODEX_HOME: codexHome } })) ?? 0;
}

/** Adapter replacement must also wait for attempts still resolving launch settings. */
export function busyDaemonRuns(binary: string, home: string): number {
  const key = daemonKey({ binary, env: { CODEX_HOME: home } });
  return attachedDaemonRuns(binary, home) + (preparing.get(key) ?? 0);
}

/** Notified whenever a daemon's last attached run or preparation finishes. */
export function onDaemonIdle(listener: () => void): () => void {
  idleListeners.add(listener);
  return () => { idleListeners.delete(listener); };
}
/** Records the launch environment the running daemon was started with. */
const FINGERPRINT_FILE = '.bridge-app-server-env';

function daemonKey(input: { binary: string; env: NodeJS.ProcessEnv }): string {
  return `${input.binary}\0${input.env.CODEX_HOME ?? '<default-codex-home>'}`;
}

/** Tags hosted runs connected to this daemon, which outlive the bridge process that counted them. */
export function codexDaemonHostTag(input: { binary: string; env: NodeJS.ProcessEnv }): string {
  return `codex-daemon:${createHash('sha256').update(daemonKey(input)).digest('hex').slice(0, 32)}`;
}

/** Stable digest of the environment a config edit can change (launch env, provider env, CODEX_HOME). */
export function daemonEnvironmentFingerprint(env: Readonly<NodeJS.ProcessEnv>): string {
  const entries = Object.entries(env).filter(([, value]) => value !== undefined).sort(([a], [b]) => a.localeCompare(b));
  return createHash('sha256').update(JSON.stringify(entries)).digest('hex');
}

function countRun(counts: Map<string, number>, key: string) {
  counts.set(key, (counts.get(key) ?? 0) + 1);
  let released = false;
  return () => {
    if (released) return;
    released = true;
    const left = (counts.get(key) ?? 1) - 1;
    if (left > 0) { counts.set(key, left); return; }
    counts.delete(key);
    if (attached.has(key) || preparing.has(key)) return;
    for (const listener of [...idleListeners]) {
      try { listener(); } catch (error) { log.warn('codex', 'daemon-idle-listener-failed', { err: String(error) }); }
    }
  };
}

export function trackDaemonPreparation(binary: string, home: string): () => void {
  return countRun(preparing, daemonKey({ binary, env: { CODEX_HOME: home } }));
}

/** Release on stream completion, stop or exit so an unconsumed stream cannot pin the daemon forever. */
export function trackDaemonRun(input: { binary: string; env: NodeJS.ProcessEnv }, run: AgentRun): AgentRun {
  const release = countRun(attached, daemonKey(input));
  const events = (async function* () {
    try { for await (const event of run.events) yield event; }
    finally { release(); }
  })();
  const stop: AgentRun['stop'] = async (reason) => {
    try { await run.stop(reason); } finally { release(); }
  };
  const waitForExit: AgentRun['waitForExit'] = async (timeoutMs) => {
    const exited = await run.waitForExit(timeoutMs);
    if (exited) release();
    return exited;
  };
  return new Proxy(run, {
    get(target, property) {
      if (property === 'events') return events;
      if (property === 'stop') return stop;
      if (property === 'waitForExit') return waitForExit;
      const value = Reflect.get(target, property, target);
      return typeof value === 'function' ? value.bind(target) : value;
    },
  });
}

interface DaemonCheck {
  binary: string;
  env: NodeJS.ProcessEnv;
  cwd?: string;
  timeoutMs?: number;
  restart?: boolean;
  /** Digest of the launch environment; see {@link daemonEnvironmentFingerprint}. */
  fingerprint?: string;
}

/** Serialize changes to a daemon, but never reuse another caller's result or failure. */
function serializeDaemon<T>(input: DaemonCheck, operation: () => Promise<T>): Promise<T> {
  const key = daemonKey(input);
  const pending = (inFlight.get(key) ?? Promise.resolve()).then(operation);
  const release = () => {
    if (inFlight.get(key) === tail) inFlight.delete(key);
  };
  const tail = pending.then(release, release);
  inFlight.set(key, tail);
  return pending;
}

/**
 * Ensure the official Codex app-server daemon is alive. The daemon owns
 * background memory work; individual Bridge runs attach through a proxy.
 */
export function ensureCodexAppServerDaemon(input: DaemonCheck): Promise<CodexAppServerDaemonStatus> {
  return serializeDaemon(input, () => checkOrStart(input));
}

/** The file snapshot, restart decision and activation receipt belong to one queue entry. */
export function activateCodexDaemon(
  input: DaemonCheck & { attachmentFingerprint: string },
  plan: () => Promise<ManagedCodexConfig>,
) {
  return serializeDaemon(input, async () => {
    const key = daemonKey(input);
    const previous = generations.get(key);
    const config = await plan();
    const status = await checkOrStart({ ...input, restart: config.changed || input.restart }, config);
    // A prepared handle can be abandoned without starting. It must neither pin
    // the daemon indefinitely nor attach to a replacement after async validation.
    // A frontend-only restart is compatible on the same socket: those
    // bindings are independently supplied to each thread.
    const compatible = !config.changed && !input.restart && previous?.attachmentFingerprint === input.attachmentFingerprint;
    const generation = previous && previous.socketPath === status.socketPath && (generations.has(key) || compatible)
      ? previous : { socketPath: status.socketPath, attachmentFingerprint: status.restartDeferred ? undefined : input.attachmentFingerprint };
    generations.set(key, generation);
    const assertCurrent = () => {
      if (generations.get(key) !== generation) throw new Error('Codex daemon changed after preparation; prepare the run again');
    };
    return { config, status, assertCurrent };
  });
}

async function checkOrStart(input: DaemonCheck, config?: ManagedCodexConfig): Promise<CodexAppServerDaemonStatus> {
  const timeoutMs = input.timeoutMs ?? COMMAND_TIMEOUT_MS;
  const current = await runDaemonCommand(input, ['app-server', 'daemon', 'version'], timeoutMs);
  const recorded = await readFingerprint(input.env);
  const status = current.exitCode === 0 ? parseDaemonStatus(current.stdout, current.stderr) : undefined;
  // Never certify a daemon Bridge did not launch: an unknown environment must be replaced.
  const stale = Boolean(input.fingerprint && recorded !== input.fingerprint);
  if (status && !stale && !input.restart) return status;

  const key = daemonKey(input);
  // Check local attachments after the last asynchronous probe. Invalidate old
  // handles synchronously with that check, before yielding to publish the file.
  if (await liveRunHosts(codexDaemonHostTag(input)) > 0 || attached.has(key)) {
    if (!status) throw new Error('Cannot verify the Codex daemon while runs are attached');
    if (!deferredLogged.has(`${key}\0${input.fingerprint}\0${input.restart}`)) {
      deferredLogged.add(`${key}\0${input.fingerprint}\0${input.restart}`);
      log.warn('codex', 'app-server-daemon-restart-deferred', { attachedRuns: attached.get(key),
        reason: input.restart ? 'provider' : 'environment', action: 'restart-when-idle' });
    }
    return { ...status, restartDeferred: true };
  }

  generations.delete(key);
  await config?.apply?.();
  try {
    if (status) {
      if (stale) log.info('codex', 'app-server-daemon-env-changed', { action: 'restart' });
      const stopped = await runDaemonCommand(input, ['app-server', 'daemon', 'stop'], timeoutMs);
      if (stopped.exitCode !== 0) throw new Error(`Codex app-server daemon failed to stop${formatCommandFailure(stopped)}`);
    }
    // If start succeeds but verification or commit fails, the old receipt must
    // not let a subsequent caller adopt a daemon with unknown configuration.
    if (input.fingerprint && recorded && input.env.CODEX_HOME) {
      await rm(join(input.env.CODEX_HOME, FINGERPRINT_FILE), { force: true });
    }
    return await startDaemon(input, timeoutMs, config);
  } catch (error) {
    if (config?.apply) await config.revert();
    throw error;
  }
}

async function startDaemon(input: DaemonCheck, timeoutMs: number, config?: ManagedCodexConfig) {
  const started = await runDaemonCommand(input, ['app-server', 'daemon', 'start'], timeoutMs);
  if (started.exitCode !== 0) {
    throw new Error(
      `Codex app-server daemon failed to start${formatCommandFailure(started)}`,
    );
  }

  const verified = await runDaemonCommand(input, ['app-server', 'daemon', 'version'], timeoutMs);
  if (verified.exitCode !== 0) {
    throw new Error(
      `Codex app-server daemon did not become ready${formatCommandFailure(verified)}`,
    );
  }
  const status = parseDaemonStatus(verified.stdout, verified.stderr);
  if (!status) {
    throw new Error('Codex app-server daemon returned no readable running status');
  }

  if (!status.socketPath) throw new Error('Codex app-server daemon returned no socket path');
  await config?.commit?.();
  if (input.fingerprint) await writeFingerprint(input.env, input.fingerprint);
  log.info('codex', 'app-server-daemon-started', {
    pid: status.pid,
    socketPath: status.socketPath,
    cliVersion: status.cliVersion,
    appServerVersion: status.appServerVersion,
    managedCodexVersion: status.managedCodexVersion,
  });
  return status;
}

async function readFingerprint(env: NodeJS.ProcessEnv): Promise<string | undefined> {
  if (!env.CODEX_HOME) return undefined;
  return (await readFile(join(env.CODEX_HOME, FINGERPRINT_FILE), 'utf8').catch(() => '')).trim() || undefined;
}

async function writeFingerprint(env: NodeJS.ProcessEnv, fingerprint: string): Promise<void> {
  if (!env.CODEX_HOME) return;
  await writeFileAtomic(join(env.CODEX_HOME, FINGERPRINT_FILE), `${fingerprint}\n`, { mode: 0o600 })
    .catch((error) => log.warn('codex', 'app-server-daemon-fingerprint-write-failed', { err: String(error) }));
}

function parseDaemonStatus(stdout: string, stderr: string): CodexAppServerDaemonStatus | undefined {
  for (const output of [stdout, stderr]) {
    const lines = output.trim().split(/\r?\n/).reverse();
    for (const line of lines) {
      let value: unknown;
      try {
        value = JSON.parse(line);
      } catch {
        continue;
      }
      if (!value || typeof value !== 'object' || Array.isArray(value)) continue;
      const record = value as Record<string, unknown>;
      if (record.status !== 'running' && record.status !== 'started') continue;
      return {
        status: record.status,
        ...(typeof record.backend === 'string' ? { backend: record.backend } : {}),
        ...(typeof record.pid === 'number' ? { pid: record.pid } : {}),
        ...(typeof record.managedCodexPath === 'string' ? { managedCodexPath: record.managedCodexPath } : {}),
        ...(typeof record.managedCodexVersion === 'string' ? { managedCodexVersion: record.managedCodexVersion } : {}),
        ...(typeof record.socketPath === 'string' ? { socketPath: record.socketPath } : {}),
        ...(typeof record.cliVersion === 'string' ? { cliVersion: record.cliVersion } : {}),
        ...(typeof record.appServerVersion === 'string' ? { appServerVersion: record.appServerVersion } : {}),
      };
    }
  }
  return undefined;
}

function runDaemonCommand(input: {
  binary: string;
  env: NodeJS.ProcessEnv;
  cwd?: string;
}, args: string[], timeoutMs: number): Promise<DaemonCommandResult> {
  return new Promise((resolve, reject) => {
    let child: ChildProcess;
    try {
      child = spawnProcess(input.binary, args, {
        ...(input.cwd ? { cwd: input.cwd } : {}),
        env: input.env,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
    } catch (error) {
      reject(new Error(`failed to spawn ${input.binary}: ${errorMessage(error)}`));
      return;
    }

    let stdout = '';
    let stderr = '';
    let settled = false;
    let timedOut = false;
    let killTimer: NodeJS.Timeout | undefined;
    const finish = (fn: () => void) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (killTimer) clearTimeout(killTimer);
      fn();
    };
    const timer = setTimeout(() => {
      timedOut = true;
      terminateChild(child, 'SIGTERM');
      killTimer = setTimeout(() => {
        terminateChild(child, 'SIGKILL');
        finish(() => reject(new Error(
          `codex app-server daemon command timed out after ${timeoutMs}ms${formatOutputSuffix(stdout, stderr)}`,
        )));
      }, 1000);
    }, timeoutMs);

    child.stdout?.on('data', (chunk: Buffer) => {
      stdout = appendLimited(stdout, chunk.toString('utf8'));
    });
    child.stderr?.on('data', (chunk: Buffer) => {
      stderr = appendLimited(stderr, chunk.toString('utf8'));
    });
    child.once('error', (error) => {
      finish(() => reject(new Error(`codex app-server daemon command failed: ${error.message}`)));
    });
    child.once('close', (exitCode, signal) => {
      finish(() => {
        if (timedOut) {
          reject(new Error(
            `codex app-server daemon command timed out after ${timeoutMs}ms${formatOutputSuffix(stdout, stderr)}`,
          ));
          return;
        }
        resolve({ exitCode, signal, stdout, stderr });
      });
    });
  });
}

function appendLimited(current: string, chunk: string): string {
  const combined = current + chunk;
  return combined.length > OUTPUT_LIMIT ? combined.slice(-OUTPUT_LIMIT) : combined;
}

function formatCommandFailure(result: DaemonCommandResult): string {
  if (result.signal) return ` (signal ${result.signal})${formatOutputSuffix(result.stdout, result.stderr)}`;
  return ` (exit ${result.exitCode ?? 'unknown'})${formatOutputSuffix(result.stdout, result.stderr)}`;
}

function formatOutputSuffix(stdout: string, stderr: string): string {
  const output = (stderr.trim() || stdout.trim()).replace(/\s+/g, ' ').slice(-1000);
  return output ? `: ${output}` : '';
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
