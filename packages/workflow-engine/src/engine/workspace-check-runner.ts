import { mkdirSync } from 'node:fs';
import { rm } from 'node:fs/promises';
import { join } from 'node:path';
import { workflowDigest } from './digest';
import type { WorkflowProcesses } from './ports';
import { boundedInteger, scriptText } from './script-contract';
import type { WorkspaceChecks, WorkspaceCommands } from './workspace-types';
import { nodeProcesses, workspaceCommand } from './workspace-process';

export const CHECK_TIMEOUT_DEFAULT_MS = 300_000;
export const CHECK_TIMEOUT_MAX_MS = 4 * 3_600_000;

/**
 * What a check runs with, a precheck in a member's worktree and the checks on a train alike. Its Git commands that
 * only read, `git status` above all, leave the index unlocked: by default they lock it to save what they refreshed,
 * and a check that is stopped at that moment (its train makes way, or its time is up) can leave the lock behind, on
 * which the next Git command in the worktree fails. On a train that is the reset every run starts with.
 */
export function workspaceCheckEnvironment(): Record<string, string> {
  const clean = Object.fromEntries(
    Object.entries(process.env)
      .filter(([key]) => !key.startsWith('GIT_') && !key.startsWith('AGENT_WORKFLOW_'))
      .flatMap(([key, value]) => value === undefined ? [] : [[key, value]]),
  );
  return { ...clean, GIT_TERMINAL_PROMPT: '0', GIT_LFS_SKIP_SMUDGE: '1', GIT_OPTIONAL_LOCKS: '0' };
}

const CHECK_FAILURE_LINE = /(?:\b(?:FAILED|FAIL|ERROR|fatal|panicked at)\b|(?:^|\s)(?:error|Error):\s|^_{3,} .+ _{3,}$|undefined (?:hidden )?symbol|short test summary info)/i;

/** Keep both ends of a long command result; the first failing test and the final summary commonly sit at opposite ends. */
function commandExcerpt(text: string, limit = 8000): string {
  if (text.length <= limit) return text;
  const head = Math.floor(limit / 2);
  const rest = limit - head;
  return `${text.slice(0, head)}\n…[${text.length - head - rest} characters omitted]…\n${text.slice(-rest)}`;
}

/**
 * Owns one concern: turn declarative workspace checks into bounded evidence. A completed run retains both ends, the
 * first failure-like lines seen in the stream, and a private full log. Keeping this out of the workspace/lifecycle
 * service makes a check's semantics testable with a process alone, without a Git checkout, daemon, or landing train.
 */
export class WorkspaceCheckRunner {
  private sequence = 0;

  constructor(
    private readonly directory: string,
    private readonly processes: WorkflowProcesses = nodeProcesses,
  ) {}

  commands(value: unknown): WorkspaceCommands {
    if (!Array.isArray(value) || !value.length || value.length > 4) {
      throw new Error('Checks require 1–4 foreground commands');
    }
    return value.map(raw => {
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) throw new Error('Invalid check command');
      const item = raw as Record<string, unknown>;
      if (Object.keys(item).some(key => !['argv', 'timeoutMs'].includes(key))
        || !Array.isArray(item.argv) || !item.argv.length || item.argv.length > 64) {
        throw new Error('Check commands require an argv array');
      }
      return {
        argv: item.argv.map(arg => scriptText(arg, 'command argument', 4000)),
        timeoutMs: boundedInteger(item.timeoutMs, CHECK_TIMEOUT_DEFAULT_MS, 100, CHECK_TIMEOUT_MAX_MS),
      };
    });
  }

  /** Run commands in order and stop at the first non-zero exit. */
  async run(
    path: string,
    commands: WorkspaceCommands,
    signal: AbortSignal,
    deadlineAt: number,
    extraEnv?: NodeJS.ProcessEnv,
  ): Promise<WorkspaceChecks['commands']> {
    const results: WorkspaceChecks['commands'] = [];
    const env = extraEnv ? { ...workspaceCheckEnvironment(), ...extraEnv } : workspaceCheckEnvironment();
    const logDir = join(this.directory, 'check-logs', workflowDigest(path).slice(0, 16));
    mkdirSync(logDir, { recursive: true, mode: 0o700 });
    for (const command of commands) {
      // A build may print as much as it likes without putting an unbounded string into the workflow database.
      const logPath = join(logDir, `${Date.now()}-${process.pid}-${++this.sequence}.log`);
      const result = await workspaceCommand(
        command.argv[0]!,
        command.argv.slice(1),
        path,
        signal,
        Math.max(1, Math.min(command.timeoutMs, deadlineAt - Date.now())),
        env,
        this.processes,
        {
          keep: 'both',
          bytes: 32_768,
          capture: { pattern: CHECK_FAILURE_LINE, lines: 24, bytes: 12_000 },
          logFile: { path: logPath },
        },
      ).catch((error: unknown) => {
        throw new Error(`${error instanceof Error ? error.message : String(error)}; log: ${logPath}`);
      });
      if (!result.code) await rm(logPath, { force: true }).catch(() => undefined);
      results.push({
        argv: command.argv,
        code: result.code,
        stdout: result.stdout,
        stderr: result.stderr,
        ...(result.diagnostics?.length ? { diagnostics: result.diagnostics } : {}),
        ...(result.code && result.log ? { log: result.log } : {}),
      });
      if (result.code) break;
    }
    return results;
  }

  /** Bound evidence before it enters workflow state; retain the first and last parts of every stream. */
  summarize(results: WorkspaceChecks['commands']): WorkspaceChecks['commands'] {
    return results.map(result => ({
      ...result,
      stdout: commandExcerpt(result.stdout),
      stderr: commandExcerpt(result.stderr),
      ...(result.diagnostics?.length
        ? { diagnostics: result.diagnostics.map(line => line.slice(0, 1000)).slice(0, 24) }
        : {}),
    }));
  }

  /** The diagnostic shown to an operator, without discarding the first failure or the full-log reference. */
  failure(command: WorkspaceChecks['commands'][number], limit = 1800): string {
    const marked = command.diagnostics?.length ? command.diagnostics.join('\n') + '\n' : '';
    const output = marked + (command.stderr || command.stdout || '');
    const log = command.log ? `\nlog: ${command.log.path}${command.log.truncated ? ' (truncated)' : ''}` : '';
    return commandExcerpt(output.trim(), limit) + log;
  }
}
