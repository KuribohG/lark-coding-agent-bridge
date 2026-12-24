import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ClaudeAdapter } from '../../src/agent/claude/adapter';
import { newRunHostKey, terminateRunHost } from '../../src/agent/run-host';
import type { AgentEvent } from '../../src/agent/types';
import * as termination from '../../src/platform/terminate';

describe('Claude background wait expiry', () => {
  const cleanup: string[] = [];

  afterEach(async () => {
    vi.restoreAllMocks();
    await Promise.all(cleanup.splice(0).map(
      dir => rm(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 25 }),
    ));
  });

  it.skipIf(process.platform === 'win32').each([false, true])(
    'reaps a same-group task when its leader exits on TERM (hosted=%s)', async hosted => {
      const dir = await mkdtemp(join(tmpdir(), 'claude-group-'));
      cleanup.push(dir);
      const binary = join(dir, 'leader.mjs');
      await writeFile(join(dir, 'worker.mjs'), `
        import { writeFileSync } from 'node:fs';
        process.on('SIGTERM', () => {
          writeFileSync('term', String(Date.now()));
          setTimeout(() => { writeFileSync('survived', 'yes'); process.exit(0); }, 600);
        });
        setTimeout(() => process.exit(99), 4000);
        process.send('ready');
      `);
      await writeFile(binary, `#!/usr/bin/env node
        import { fork } from 'node:child_process';
        import { createInterface } from 'node:readline';
        process.once('SIGTERM', () => process.exit(0));
        setTimeout(() => process.exit(99), 4000);
        createInterface({ input: process.stdin }).once('line', line => {
          const task = fork('./worker.mjs', [], { stdio: ['ignore', 'ignore', 'ignore', 'ipc'] });
          task.once('message', () => {
            const emit = event => console.log(JSON.stringify(event));
            emit({ type: 'system', subtype: 'init', session_id: 'group' });
            emit({ type: 'system', subtype: 'task_started', task_id: 'bg', run_id: 'run', is_backgrounded: true });
            emit({ type: 'system', subtype: 'background_tasks_changed', tasks: [{ task_id: 'bg', run_id: 'run' }] });
            emit({ type: 'result', result: 'held', user_message_uuids: [JSON.parse(line).uuid] });
          });
        });
      `, { mode: 0o700 });
      const key = newRunHostKey();
      const run = (await new ClaudeAdapter({ binary, backgroundWaitMs: 150, backgroundDrainGraceMs: 60_000 })
        .prepareRun({ runId: 'group', prompt: 'start', cwd: dir, stopGraceMs: 120, host: hosted ? { key } : undefined })).start();
      try {
        const events: AgentEvent[] = [];
        for await (const event of run.events) events.push(event);
        const settledAt = Date.now();
        expect(await run.waitForExit(500)).toBe(true);
        expect(events.filter(event => event.type === 'status' && event.code === 'background_tasks_expired')).toHaveLength(1);
        expect(events.filter(event => event.type === 'error' || event.type === 'done')).toEqual([expect.objectContaining({ type: 'done' })]);
        const termAt = Number(await readFile(join(dir, 'term'), 'utf8'));
        await delay(700);
        await expect(readFile(join(dir, 'survived'))).rejects.toMatchObject({ code: 'ENOENT' });
        expect(settledAt).toBeGreaterThanOrEqual(termAt + 60);
      } finally {
        await run.stop('cancelled');
        if (hosted) await terminateRunHost(key, 500);
      }
    },
  );

  it.each(['held', 'early-eof', 'late-result', 'pending-input'])('reaps an unresponsive process and settles once (%s)', async mode => {
    const dir = await mkdtemp(join(tmpdir(), 'claude-expiry-'));
    cleanup.push(dir);
    const binary = join(dir, 'fake-claude.mjs');
    const recordPath = join(dir, 'record.json');
    await writeFile(binary, `#!/usr/bin/env node
      import { createInterface } from 'node:readline';
      import { writeFileSync } from 'node:fs';
      const mode = ${JSON.stringify(mode)};
      const record = { signals: [], promptPath: process.argv[process.argv.indexOf('--append-system-prompt-file') + 1] };
      const save = () => writeFileSync(${JSON.stringify(recordPath)}, JSON.stringify(record));
      const emit = event => console.log(JSON.stringify(event));
      process.on('SIGTERM', () => {
        record.signals.push('SIGTERM');
        save();
        if (mode === 'late-result') emit({ type: 'result', is_error: true, result: 'late failure' });
      });
      // Keep running after EOF and SIGTERM, even if the test closes stdin.
      setTimeout(() => process.exit(99), 10_000);
      let inputs = 0;
      createInterface({ input: process.stdin }).on('line', line => {
        const input = JSON.parse(line);
        if (++inputs !== 1) {
          emit({ type: 'command_lifecycle', state: 'queued', command_uuid: input.uuid });
          return;
        }
        save();
        emit({ type: 'system', subtype: 'init', session_id: 'expiry-session' });
        emit({ type: 'system', subtype: 'task_started', task_id: 'bg', run_id: 'run', is_backgrounded: true });
        emit({ type: 'system', subtype: 'background_tasks_changed', tasks: [{ task_id: 'bg', run_id: 'run', description: 'slow job' }] });
        emit({ type: 'assistant', message: { id: 'held', content: [{ type: 'text', text: 'waiting' }] } });
        emit({ type: 'result', session_id: 'expiry-session', result: 'waiting', user_message_uuids: [input.uuid] });
        if (mode === 'early-eof') process.stdout.end();
      });
    `, { mode: 0o700 });

    const signals = vi.spyOn(termination, 'terminateChild');
    const run = (await new ClaudeAdapter({ binary, backgroundWaitMs: 200, backgroundDrainGraceMs: 60_000 })
      .prepareRun({ runId: 'expiry', prompt: 'start', cwd: dir, stopGraceMs: 150 })).start();
    const events: AgentEvent[] = [];
    let delivery: ReturnType<NonNullable<typeof run.sendInput>> | undefined;
    const ended = (async () => {
      for await (const event of run.events) {
        events.push(event);
        if (mode === 'pending-input' && event.type === 'status' && event.code === 'background_tasks') {
          delivery = run.sendInput!({ text: 'new instruction', messageId: 'new-input' });
        }
      }
    })();
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        ended,
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => reject(new Error('background wait did not terminate')), 3_000);
        }),
      ]);
      expect(await run.waitForExit(500)).toBe(true);
      const record = JSON.parse(await readFile(recordPath, 'utf8'));
      expect(record.signals).toEqual(process.platform === 'win32' ? [] : ['SIGTERM']);
      expect(signals.mock.calls.map(([, signal]) => signal)).toEqual(
        process.platform === 'win32' ? ['SIGTERM'] : ['SIGTERM', 'SIGKILL'],
      );
      await expect(readFile(record.promptPath)).rejects.toMatchObject({ code: 'ENOENT' });
      expect(events.filter(event => event.type === 'status' && event.code === 'background_tasks_expired')).toHaveLength(1);
      const terminal = events.filter(event => event.type === 'error' || event.type === 'done');
      const answers = events.filter(event => event.type === 'final_text');
      if (mode === 'pending-input') {
        expect(await delivery).toMatchObject({ status: 'accepted' });
        expect(answers).toEqual([]);
        expect(terminal).toEqual([expect.objectContaining({ type: 'error', failureKind: 'delivery_unknown' })]);
      } else {
        expect(answers).toEqual([{ type: 'final_text', content: 'waiting' }]);
        expect(terminal).toEqual([{ type: 'done', sessionId: 'expiry-session', terminationReason: 'normal' }]);
      }
    } finally {
      clearTimeout(timer);
      await run.stop('cancelled');
      await ended;
    }
  });
});
