import { spawn } from 'node:child_process';
import { createWriteStream } from 'node:fs';
import type { WorkflowProcesses } from './ports';

/** `signal` names what killed the command, when something did: it then has no exit code of its own, and `code` is -1. */
export interface CommandResult {
  code: number;
  stdout: string;
  stderr: string;
  signal?: string;
  /** Lines selected while the command ran, for failures that occur before a long output's retained tail. */
  diagnostics?: string[];
  /** A bounded copy of the command's combined output, kept for a failed check so it can be inspected after the fact. */
  log?: { path: string; bytes: number; truncated: boolean };
}

/**
 * What is held of a command's output. It is held in this process's memory, next to the output of every other command
 * of every workflow, so it is bounded whatever the command prints. By default the whole output is the result, and a
 * command that prints more than OUTPUT_LIMIT fails: a caller that reads a list out of the output must not be handed
 * part of the list. A caller that reads only one end of it says so with `keep`, and one that can take stdout as it
 * arrives passes `scan`; either way the command prints as much as it likes.
 */
export interface CommandOutput {
  /** Optional input for a command such as git update-ref --stdin. All other commands get an empty stdin. */
  input?: string;
  /** Names the command when it is refused for printing too much. */
  name?: string;
  /** Holds only the first, last, or both ends of each stream. */
  keep?: 'head' | 'tail' | 'both';
  bytes?: number;
  /** Takes stdout chunk by chunk; none of it is held. It may throw, which stops the command with that error. */
  scan?(chunk: Buffer): void;
  /** Keeps the first matching lines while the command runs, without retaining all of its output. */
  capture?: { pattern: RegExp; lines?: number; bytes?: number };
  /** Copies the combined output to a file, stopping at `bytes` so a failing command cannot fill the disk. */
  logFile?: { path: string; bytes?: number };
}
const OUTPUT_LIMIT = 2_000_000;
const KEPT_BYTES = 65_536;
const LOG_BYTES = 64 * 1024 * 1024;
/**
 * How long a command that is being stopped has to end by itself before it is killed. It is asked first because of
 * what it may be in the middle of: a Git that is killed leaves its lock files behind, and the next Git command in
 * that worktree fails on them until someone removes them, while a Git that is asked to stop removes them itself.
 */
export const STOP_GRACE_MS = 3_000;
/** How long after the kill the processes of a stopped command are waited for; one that is gone but not reaped still counts as there. */
const STOP_REAP_MS = 1_000;

/** Calls `each` with the records of a stream as its chunks arrive; every record ends with the separator. */
export function records(each: (record: string) => void, separator = '\0'): (chunk: Buffer) => void {
  let rest: Buffer | undefined;
  return chunk => {
    const data = rest ? Buffer.concat([rest, chunk]) : chunk;
    let start = 0;
    for (let end = data.indexOf(separator, start); end >= 0; end = data.indexOf(separator, start)) {
      each(data.toString('utf8', start, end)); start = end + 1;
    }
    rest = start < data.length ? data.subarray(start) : undefined;
    // A path or a status line is far shorter; anything else is not the list the caller asked for.
    if (rest && rest.length > OUTPUT_LIMIT) throw new Error('Workspace command printed a record without an end');
  };
}

function holder(keep: 'head' | 'tail' | 'both' | undefined, bytes: number) {
  const head: Buffer[] = [];
  const tail: Buffer[] = [];
  let held = 0;
  let tailHeld = 0;
  let total = 0;
  return {
    add(chunk: Buffer) {
      total += chunk.length;
      if (!keep) { head.push(chunk); held += chunk.length; return; }
      if (keep !== 'tail' && held < bytes) {
        const taken = chunk.subarray(0, bytes - held);
        if (taken.length) { head.push(taken); held += taken.length; }
      }
      if (keep !== 'head') {
        if (chunk.length >= bytes) {
          tail.splice(0, tail.length, chunk.subarray(chunk.length - bytes));
          tailHeld = bytes;
        } else {
          tail.push(chunk);
          tailHeld += chunk.length;
          while (tail.length && tailHeld - tail[0]!.length >= bytes) {
            tailHeld -= tail[0]!.length;
            tail.shift();
          }
          if (tailHeld > bytes) {
            const cut = tailHeld - bytes;
            tail[0] = tail[0]!.subarray(cut);
            tailHeld = bytes;
          }
        }
      }
    },
    text() {
      if (!keep) return Buffer.concat(head).toString();
      const end = Buffer.concat(tail);
      if (keep === 'head') return Buffer.concat(head).toString();
      if (keep === 'tail') return end.subarray(Math.max(0, end.length - bytes)).toString();
      if (total <= bytes) return end.toString();
      const half = Math.floor(bytes / 2);
      const first = Buffer.concat(head).subarray(0, half);
      const last = end.subarray(Math.max(0, end.length - (bytes - half)));
      return `${first.toString()}\n…[${total - first.length - last.length} bytes omitted]…\n${last.toString()}`;
    },
  };
}

function lineCapture(pattern: RegExp, lines: number, bytes: number) {
  const matcher = new RegExp(pattern.source, pattern.flags.replace('g', ''));
  const found: string[] = [];
  let rest = '';
  let held = 0;
  const take = (line: string) => {
    if (found.length >= lines || held >= bytes || !matcher.test(line)) return;
    const text = line.length > bytes - held ? line.slice(0, bytes - held) : line;
    if (!text) return;
    found.push(text);
    held += text.length + 1;
  };
  const split = () => {
    for (let end = rest.indexOf('\n'); end >= 0; end = rest.indexOf('\n')) {
      take(rest.slice(0, end));
      rest = rest.slice(end + 1);
    }
    // A single gigantic line is not worth buffering. Keep its end because generated compiler/test messages often put
    // the useful target at that end.
    if (rest.length > KEPT_BYTES) rest = rest.slice(-KEPT_BYTES);
  };
  return {
    add(chunk: Buffer) { rest += chunk.toString('utf8'); split(); },
    finish() { if (rest) take(rest); return found; },
  };
}

export const nodeProcesses: WorkflowProcesses = { spawn: (command, args, options) => spawn(command, [...args], options), killTree: child => { child.kill('SIGKILL'); } };

/**
 * Foreground, bounded commands. Keep the promise pending until process stdio closes. A command that is stopped (the
 * signal, its time limit, too much output) is sent SIGTERM with everything it started, and SIGKILL when that has not
 * ended it in time; the promise then stays pending until none of those processes is left, since what the caller does
 * next is for the same directory.
 */
export function workspaceCommand(command: string, args: string[], cwd: string, signal: AbortSignal,
  timeoutMs = 60_000, env = process.env, processes = nodeProcesses, output: CommandOutput = {}): Promise<CommandResult> {
  signal.throwIfAborted();
  return new Promise((resolve, reject) => {
    const child = processes.spawn(command, args, { cwd, env, shell: false, windowsHide: true,
      detached: process.platform !== 'win32', stdio: [output.input === undefined ? 'ignore' : 'pipe', 'pipe', 'pipe'] });
    // What a scanned command writes to stderr is only ever read as the reason it failed.
    const keep = output.keep ?? (output.scan ? 'tail' : undefined), room = output.bytes ?? KEPT_BYTES;
    const stdout = holder(keep, room), stderr = holder(keep, room);
    const captured = output.capture ? [
      lineCapture(output.capture.pattern, output.capture.lines ?? 24, output.capture.bytes ?? 16_000),
      lineCapture(output.capture.pattern, output.capture.lines ?? 24, output.capture.bytes ?? 16_000),
    ] : undefined;
    const log = output.logFile ? createWriteStream(output.logFile.path, { flags: 'w', mode: 0o600 }) : undefined;
    const logLimit = output.logFile?.bytes ?? LOG_BYTES;
    let logBytes = 0, logTruncated = false, logError = false, logPaused = false;
    log?.on('error', () => {
      logError = true;
      if (logPaused) {
        logPaused = false;
        child.stdout?.resume();
        child.stderr?.resume();
      }
    });
    log?.on('drain', () => {
      if (!logPaused) return;
      logPaused = false;
      child.stdout?.resume();
      child.stderr?.resume();
    });
    const writeLog = (chunk: Buffer) => {
      if (!log || logError || logTruncated) return;
      const left = logLimit - logBytes;
      if (left <= 0) { logTruncated = true; return; }
      const part = chunk.length > left ? chunk.subarray(0, left) : chunk;
      if (!part.length) return;
      logBytes += part.length;
      if (part.length < chunk.length) logTruncated = true;
      if (log.write(part) === false) {
        logPaused = true;
        child.stdout?.pause();
        child.stderr?.pause();
      }
    };
    const closeLog = () => new Promise<void>(resolve => {
      if (!log) { resolve(); return; }
      log.end(() => resolve());
    });
    let bytes = 0, failure: Error | undefined, killer: NodeJS.Timeout | undefined, killedAt: number | undefined;
    // The command leads a process group of its own, so what it started is signalled with it.
    const group = (name: NodeJS.Signals | 0): boolean => { try { process.kill(-child.pid!, name); return true; } catch { return false; } };
    const stop = (reason: Error) => {
      if (failure) return;
      failure = reason;
      if (process.platform === 'win32' || !child.pid) { processes.killTree(child); return; }
      if (!group('SIGTERM')) child.kill('SIGTERM');
      killer = setTimeout(() => { killedAt = Date.now(); if (!group('SIGKILL')) child.kill('SIGKILL'); }, processes.stopGraceMs ?? STOP_GRACE_MS);
    };
    const abort = () => stop(new Error('Workspace command aborted'));
    const timer = setTimeout(() => stop(new Error('Workspace command timed out')), timeoutMs);
    timer.unref(); signal.addEventListener('abort', abort, { once: true });
    if (signal.aborted) abort();
    else if (output.input !== undefined) {
      if (!child.stdin) stop(new Error('Workspace command has no input pipe'));
      else {
        child.stdin.on('error', stop);
        child.stdin.end(output.input);
      }
    }
    const collect = (chunk: Buffer, error: boolean) => {
      if (failure) return;
      if (output.scan && !error) {
        try { output.scan(chunk); } catch (thrown) { stop(thrown instanceof Error ? thrown : new Error(String(thrown))); }
        return;
      }
      if (!keep && (bytes += chunk.length) > OUTPUT_LIMIT) {
        stop(new Error(`Workspace command output limit reached: ${output.name ?? command} printed more than ${OUTPUT_LIMIT / 1e6} MB`));
        return;
      }
      (error ? stderr : stdout).add(chunk);
      captured?.[error ? 1 : 0]!.add(chunk);
      writeLog(chunk);
    };
    child.stdout?.on('data', chunk => collect(chunk, false));
    child.stderr?.on('data', chunk => collect(chunk, true));
    child.once('error', error => { failure = error; });
    child.once('close', async (code, killedBy) => {
      clearTimeout(timer); signal.removeEventListener('abort', abort);
      await closeLog();
      const diagnostics = captured ? [...captured[0]!.finish(), ...captured[1]!.finish()] : [];
      const logResult = log ? { path: output.logFile!.path, bytes: logBytes, truncated: logTruncated || logError } : undefined;
      if (!failure) {
        resolve({ code: code ?? -1, stdout: stdout.text(), stderr: stderr.text(), ...(killedBy ? { signal: killedBy } : {}),
          ...(diagnostics.length ? { diagnostics } : {}), ...(logResult ? { log: logResult } : {}) });
        return;
      }
      const failed = failure;
      // A process that let go of the command's output may still be putting its house in order, or be yet to be killed.
      const ended = () => {
        if (!killer || !group(0) || (killedAt !== undefined && Date.now() - killedAt > STOP_REAP_MS)) { clearTimeout(killer); reject(failed); }
        else setTimeout(ended, 20);
      };
      ended();
    });
  });
}
