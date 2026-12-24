import { existsSync, readFileSync } from 'node:fs';
import { chmod, mkdtemp, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AgyAdapter } from '../../src/agent/agy/adapter';
import { newRunHostKey, probeRunHost, readRunHostInput } from '../../src/agent/run-host';
import type { AgentEvent } from '../../src/agent/types';
import { retryingRun } from '../../src/runtime/retrying-run';
import { isolateRunHosts } from '../helpers/run-hosts';

const dirs: string[] = [];
afterEach(async () => { await Promise.all(dirs.splice(0).map(path => rm(path, { recursive: true, force: true, maxRetries: 5, retryDelay: 25 }))); });
const initial = { event: 'init', conversation_id: 'native-session', init: {} };
const completed = { event: 'result', result: { status: 'SUCCESS', conversation_id: 'native-session', response: 'answer' } };

async function fixture(body: string, version = '1.4.10') {
  const dir = await realpath(await mkdtemp(join(tmpdir(), 'agy-adapter-'))); dirs.push(dir);
  const binary = join(dir, 'agy');
  await writeFile(binary, `#!/usr/bin/env node
import { writeFileSync } from 'node:fs';
const argv = process.argv.slice(2);
if (argv.includes('--version')) { console.log(${JSON.stringify(version)}); process.exit(0); }
const emit = value => process.stdout.write(JSON.stringify(value) + '\\n');
let input = '';
process.stdin.on('data', chunk => { input += chunk; });
process.stdin.on('end', () => {
  writeFileSync(${JSON.stringify(join(dir, 'request.json'))}, JSON.stringify({ argv, input, env: process.env.LARK_CHANNEL_PROFILE }));
  ${body}
});
`);
  await chmod(binary, 0o755);
  return { dir, binary, options: { runId: 'run', cwd: dir, prompt: '/model literal-user-input', sandbox: 'danger-full-access' as const } };
}

async function collect(events: AsyncIterable<AgentEvent>): Promise<AgentEvent[]> {
  const all: AgentEvent[] = [];
  for await (const event of events) all.push(event);
  return all;
}

describe('Antigravity stream-json process contract', () => {
  it('uses one stdin turn, resumes the exact session, carries host context and drains trailing stdout', async () => {
    const h = await fixture(`emit(${JSON.stringify(initial)}); emit(${JSON.stringify(completed)});
      setTimeout(() => process.stdout.write('x'.repeat(200000), () => process.exit(0)), 30);`);
    const adapter = new AgyAdapter({ binary: h.binary, transport: 'stream-json', systemPrompt: identity => 'Host identity: ' + identity?.openId,
      env: { LARK_CHANNEL_PROFILE: 'isolated-profile' } });
    adapter.setBotIdentity({ openId: 'bot-id' });
    const run = (await adapter.prepareRun({ ...h.options, sessionId: 'parent-id', model: 'gemini-future-high', reasoningEffort: 'high', images: ['/private/image.png'] })).start();
    expect(run.capabilities).toEqual({ input: 'unsupported', finalAnswer: 'separate-event' });
    expect(await collect(run.events)).toContainEqual({ type: 'final_text', content: 'answer' });
    expect(await run.waitForExit(1000)).toBe(true);
    const record = JSON.parse(await readFile(join(h.dir, 'request.json'), 'utf8'));
    expect(record.argv).toEqual(expect.arrayContaining(['--conversation', 'parent-id', '--model', 'gemini-future-high', '--effort', 'high', '--disable-slash-commands']));
    expect(record.argv).not.toContain(h.options.prompt);
    const request = JSON.parse(record.input);
    expect(request.event).toBe('user');
    expect(request.message.content).toContain('Host identity: bot-id');
    expect(request.message.content).toContain('/private/image.png');
    expect(request.message.content).toContain(h.options.prompt);
    expect(record.env).toBe('isolated-profile');
  });

  it('stops an active native turn and reports interruption', async () => {
    const h = await fixture(`emit(${JSON.stringify(initial)}); process.on('SIGINT', () => process.exit(0)); setInterval(() => {}, 1000);`);
    const run = (await new AgyAdapter({ binary: h.binary, transport: 'stream-json' }).prepareRun(h.options)).start();
    const events = run.events[Symbol.asyncIterator]();
    expect((await events.next()).value).toMatchObject({ type: 'system' });
    await run.stop();
    expect(await collect({ [Symbol.asyncIterator]: () => events })).toEqual([
      { type: 'done', sessionId: 'native-session', terminationReason: 'interrupted' },
    ]);
    expect(await run.waitForExit(1000)).toBe(true);
  });

  it('enforces the independent deadline on a silent process', async () => {
    const h = await fixture('setInterval(() => {}, 1000);');
    // Allow headroom for the version check subprocess on slower Windows runners before the run starts.
    const run = (await new AgyAdapter({ binary: h.binary, transport: 'stream-json' }).prepareRun({ ...h.options, deadlineAt: Date.now() + 2000 })).start();
    expect(await collect(run.events)).toEqual([{ type: 'done', sessionId: undefined, terminationReason: 'timeout' }]);
    expect(await run.waitForExit(3000)).toBe(true);
  });

  it.each([['process.stdout.write("bad-json\\n");', 'invalid JSON'], ['', 'without a result']])('fails closed for broken native output', async (body, message) => {
    const h = await fixture(body);
    const run = (await new AgyAdapter({ binary: h.binary, transport: 'stream-json' }).prepareRun(h.options)).start();
    expect(await collect(run.events)).toEqual([expect.objectContaining({ type: 'error', message: expect.stringContaining(message) })]);
    expect(await run.waitForExit(1000)).toBe(true);
  });

  it('rejects an older CLI before executing a task', async () => {
    const h = await fixture('', '1.3.0');
    await expect(new AgyAdapter({ binary: h.binary, transport: 'stream-json' }).prepareRun(h.options)).rejects.toMatchObject({ code: 'agent-version-unsupported' });
  });

  it('maps read-only, workspace-write, and danger-full-access sandboxes cleanly and rejects unsafe modes', async () => {
    const readOnlyH = await fixture(`emit(${JSON.stringify(initial)}); emit(${JSON.stringify(completed)});`);
    const readOnlyRun = (await new AgyAdapter({ binary: readOnlyH.binary, transport: 'stream-json' }).prepareRun({
      ...readOnlyH.options, sandbox: 'read-only',
    })).start();
    await collect(readOnlyRun.events);
    await readOnlyRun.waitForExit(1000);
    const readOnlyRecord = JSON.parse(await readFile(join(readOnlyH.dir, 'request.json'), 'utf8'));
    expect(readOnlyRecord.argv).toContain('--mode');
    expect(readOnlyRecord.argv[readOnlyRecord.argv.indexOf('--mode') + 1]).toBe('plan');
    expect(readOnlyRecord.argv).not.toContain('--dangerously-skip-permissions');
    expect(readOnlyRecord.argv).not.toContain('--sandbox');
    const readOnlySettings = JSON.parse(readOnlyRecord.argv[readOnlyRecord.argv.indexOf('--settings') + 1]);
    expect(readOnlySettings.allowNonWorkspaceAccess).toBe(false);

    const wsH = await fixture(`emit(${JSON.stringify(initial)}); emit(${JSON.stringify(completed)});`);
    const extraDir = join(wsH.dir, 'extra-dir');
    const wsRun = (await new AgyAdapter({ binary: wsH.binary, transport: 'stream-json' }).prepareRun({
      ...wsH.options, sandbox: 'workspace-write', additionalDirs: [extraDir],
    })).start();
    await collect(wsRun.events);
    await wsRun.waitForExit(1000);
    const wsRecord = JSON.parse(await readFile(join(wsH.dir, 'request.json'), 'utf8'));
    expect(wsRecord.argv).toContain('--sandbox');
    expect(wsRecord.argv).toContain('--dangerously-skip-permissions');
    expect(wsRecord.argv).toContain('--add-dir');
    expect(wsRecord.argv[wsRecord.argv.indexOf('--add-dir') + 1]).toBe(extraDir);
    const wsSettings = JSON.parse(wsRecord.argv[wsRecord.argv.indexOf('--settings') + 1]);
    expect(wsSettings.allowNonWorkspaceAccess).toBe(false);

    const fullH = await fixture(`emit(${JSON.stringify(initial)}); emit(${JSON.stringify(completed)});`);
    const fullRun = (await new AgyAdapter({ binary: fullH.binary, transport: 'stream-json' }).prepareRun({
      ...fullH.options, sandbox: 'danger-full-access',
    })).start();
    await collect(fullRun.events);
    await fullRun.waitForExit(1000);
    const fullRecord = JSON.parse(await readFile(join(fullH.dir, 'request.json'), 'utf8'));
    expect(fullRecord.argv).toContain('--dangerously-skip-permissions');
    expect(fullRecord.argv).not.toContain('--sandbox');
    const fullSettings = JSON.parse(fullRecord.argv[fullRecord.argv.indexOf('--settings') + 1]);
    expect(fullSettings.allowNonWorkspaceAccess).toBe(true);

    const adapter = new AgyAdapter({ transport: 'stream-json' });
    const options = { runId: 'run', prompt: 'hello', cwd: '/repo' };
    await expect(async () => (await adapter.prepareRun({ ...options, sandbox: 'invalid' as never })).start()).rejects.toThrow('unsafe sandbox mode');
    await expect(async () => (await adapter.prepareRun({ ...options, additionalDirs: ['relative/dir'] })).start()).rejects.toThrow('additionalDirs');
    await expect(async () => (await adapter.prepareRun({ ...options, forkSession: true })).start()).rejects.toThrow('forks');
    await expect(async () => (await adapter.prepareRun({ ...options, sessionId: '--invalid' })).start()).rejects.toThrow('conversation ID');
  });

  it('handles 1M context differently between OAuth native 1M and api_key gateway [1m]', async () => {
    const oauthH = await fixture(`emit(${JSON.stringify(initial)}); emit(${JSON.stringify(completed)});`);
    const oauthRun = (await new AgyAdapter({ binary: oauthH.binary, transport: 'stream-json', authMode: 'oauth' }).prepareRun({
      ...oauthH.options, model: 'gemini-pro-orchestrator-neon', context1m: true,
    })).start();
    await collect(oauthRun.events);
    await oauthRun.waitForExit(1000);
    const oauthRecord = JSON.parse(await readFile(join(oauthH.dir, 'request.json'), 'utf8'));
    expect(oauthRecord.argv[oauthRecord.argv.indexOf('--model') + 1]).toBe('gemini-pro-orchestrator-neon');

    const apiH = await fixture(`emit(${JSON.stringify(initial)}); emit(${JSON.stringify(completed)});`);
    const apiRun = (await new AgyAdapter({
      binary: apiH.binary,
      transport: 'stream-json',
      authMode: 'api_key',
      apiKey: 'gk-test',
      baseUrl: 'https://gw.example/v1',
    }).prepareRun({
      ...apiH.options, model: 'gemini-4-pro', context1m: true,
    })).start();
    await collect(apiRun.events);
    await apiRun.waitForExit(1000);
    const apiRecord = JSON.parse(await readFile(join(apiH.dir, 'request.json'), 'utf8'));
    expect(apiRecord.argv[apiRecord.argv.indexOf('--model') + 1]).toBe('gemini-4-pro[1m]');
    const apiSettings = JSON.parse(apiRecord.argv[apiRecord.argv.indexOf('--settings') + 1]);
    expect(apiSettings.customModelsConfig.customModels['gemini-4-pro[1m]'].maxTokens).toBe(1_048_576);

    const offH = await fixture(`emit(${JSON.stringify(initial)}); emit(${JSON.stringify(completed)});`);
    const offRun = (await new AgyAdapter({
      binary: offH.binary,
      transport: 'stream-json',
      authMode: 'api_key',
      apiKey: 'gk-test',
    }).prepareRun({
      ...offH.options, model: 'gemini-4-pro[1m]', context1m: false,
    })).start();
    await collect(offRun.events);
    await offRun.waitForExit(1000);
    const offRecord = JSON.parse(await readFile(join(offH.dir, 'request.json'), 'utf8'));
    expect(offRecord.argv[offRecord.argv.indexOf('--model') + 1]).toBe('gemini-4-pro');
  });
});

describe.skipIf(process.platform === 'win32')('Antigravity stream-json under run hosts', () => {
  let dir: string;
  let restoreHosts: (() => Promise<void>) | undefined;

  beforeEach(async () => {
    dir = await realpath(await mkdtemp(join(tmpdir(), 'agy-run-host-')));
    restoreHosts = isolateRunHosts(join(dir, 'hosts'));
  });

  afterEach(async () => {
    await writeFile(join(dir, 'release'), '').catch(() => {});
    await restoreHosts?.();
    await rm(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  });

  async function hostedAgy() {
    const binary = join(dir, 'agy-hosted.mjs');
    await writeFile(binary, `#!${process.execPath}
import { appendFileSync, existsSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
const argv = process.argv.slice(2);
if (argv.includes('--version')) { console.log('1.5.22'); process.exit(0); }
const dir = ${JSON.stringify(dir)};
const emit = (value, done) => process.stdout.write(JSON.stringify(value) + '\\n', done);
appendFileSync(join(dir, 'pids.log'), process.pid + '\\n');
let input = '';
process.stdin.on('data', chunk => { input += chunk; });
process.stdin.on('end', () => {
  writeFileSync(join(dir, 'request.json'), JSON.stringify({ argv, input }));
  emit({ event: 'init', conversation_id: 'agy-hosted', init: { cwd: process.cwd(), model: 'gemini-4-carbon' } });
  emit({ event: 'step_update', step_update: { conversation_id: 'agy-hosted', step_index: 1, state: 'ACTIVE', step_type: 'tool', tool_name: 'run_command', tool_info: { name: 'run_command', parameters: { CommandLine: 'sleep 5' } } } });
  emit({ event: 'step_update', step_update: { conversation_id: 'agy-hosted', step_index: 2, state: 'ACTIVE', step_type: 'agent_response', text_delta: 'working' } });
  const timer = setInterval(() => {
    if (!existsSync(join(dir, 'release'))) return;
    clearInterval(timer);
    emit({ event: 'step_update', step_update: { conversation_id: 'agy-hosted', step_index: 1, state: 'DONE', step_type: 'tool', tool_name: 'run_command', tool_info: { name: 'run_command', output: 'ok\\n' } } });
    emit({ event: 'step_update', step_update: { conversation_id: 'agy-hosted', step_index: 3, state: 'DONE', step_type: 'agent_response', text_delta: 'finished after restart', usage: { input_tokens: 10, output_tokens: 4, cache_read_tokens: 2, thinking_tokens: 1 } } });
    emit({ event: 'result', result: { status: 'SUCCESS', conversation_id: 'agy-hosted', response: 'finished after restart' } }, () => process.exit(0));
  }, 20);
});
`);
    await chmod(binary, 0o755);
    const adapter = new AgyAdapter({ binary, transport: 'stream-json', systemPrompt: 'HOSTED AGY PROMPT' });
    const pids = async () => (await readFile(join(dir, 'pids.log'), 'utf8')).trim().split('\n').filter(Boolean).map(Number);
    return { adapter, pids };
  }

  async function next<T extends AgentEvent['type']>(
    iterator: AsyncIterator<AgentEvent>,
    type: T,
  ): Promise<Extract<AgentEvent, { type: T }>> {
    for (;;) {
      const result = await iterator.next();
      if (result.done) throw new Error(`stream ended before ${type}`);
      if (result.value.type === type) return result.value as Extract<AgentEvent, { type: T }>;
    }
  }

  async function until(predicate: () => boolean | Promise<boolean>, timeoutMs = 5000): Promise<void> {
    const deadline = Date.now() + timeoutMs;
    while (!await predicate()) {
      if (Date.now() > deadline) throw new Error('condition not reached');
      await new Promise(resolve => setTimeout(resolve, 20));
    }
  }

  function alive(pid: number): boolean {
    try { process.kill(pid, 0); } catch { return false; }
    try { return readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1]?.[0] !== 'Z'; } catch { return true; }
  }

  it('keeps a run alive across a shutdown and replays it to the next bridge process', async () => {
    const agy = await hostedAgy();
    const key = newRunHostKey();
    const options = { runId: 'agy-hosted', prompt: 'hosted prompt', cwd: dir };
    const first = (await agy.adapter.prepareRun({ ...options, host: { key } })).start();
    expect(first.detachOnShutdown).toBe(true);
    const stream = first.events[Symbol.asyncIterator]();
    expect(await next(stream, 'system')).toMatchObject({ sessionId: 'agy-hosted' });
    expect(await next(stream, 'tool_use')).toMatchObject({ name: 'run_command' });
    await until(() => existsSync(join(dir, 'request.json')));

    await first.stop('shutdown');
    const tail: AgentEvent[] = [];
    for (let step = await stream.next(); !step.done; step = await stream.next()) tail.push(step.value);
    expect(tail.at(-1)).toMatchObject({ type: 'done', terminationReason: 'interrupted' });

    const [pid] = await agy.pids();
    expect(alive(pid!)).toBe(true);
    expect(await probeRunHost(key)).toBe('running');

    const second = (await agy.adapter.prepareRun({ ...options, host: { key, attach: true } })).start();
    const replayed = collect(second.events);
    await writeFile(join(dir, 'release'), '');
    const events = await replayed;
    expect(events).toContainEqual({ type: 'system', sessionId: 'agy-hosted', cwd: dir, model: 'gemini-4-carbon' });
    expect(events).toContainEqual({ type: 'final_text', content: 'finished after restart' });
    expect(events.at(-1)).toEqual({ type: 'done', sessionId: 'agy-hosted', terminationReason: 'normal' });
    expect(await second.waitForExit(3000)).toBe(true);
    expect(await agy.pids()).toEqual([pid]);
    expect(readRunHostInput(key).filter(line => line.includes('hosted prompt'))).toHaveLength(1);
  }, 20_000);

  it('delivers a run that finished while no bridge was attached', async () => {
    const agy = await hostedAgy();
    const key = newRunHostKey();
    const options = { runId: 'agy-hosted', prompt: 'hosted prompt', cwd: dir };
    const first = (await agy.adapter.prepareRun({ ...options, host: { key } })).start();
    const stream = first.events[Symbol.asyncIterator]();
    await next(stream, 'system');
    await first.stop('shutdown');
    while (!(await stream.next()).done) { /* drained */ }

    await writeFile(join(dir, 'release'), '');
    await until(async () => await probeRunHost(key) === 'exited');

    const second = (await agy.adapter.prepareRun({ ...options, host: { key, attach: true } })).start();
    const events = await collect(second.events);
    expect(events).toContainEqual({ type: 'final_text', content: 'finished after restart' });
    expect(events.at(-1)).toEqual({ type: 'done', sessionId: 'agy-hosted', terminationReason: 'normal' });
  }, 20_000);

  it('preserves input queued before the first connection when shutdown starts immediately', async () => {
    const agy = await hostedAgy();
    const key = newRunHostKey();
    const options = { runId: 'agy-hosted', prompt: 'hosted prompt', cwd: dir };
    const first = (await agy.adapter.prepareRun({ ...options, host: { key } })).start();
    await first.stop('shutdown');
    expect(readRunHostInput(key).filter(line => line.includes('hosted prompt'))).toHaveLength(1);

    const second = (await agy.adapter.prepareRun({ ...options, host: { key, attach: true } })).start();
    await writeFile(join(dir, 'release'), '');
    const events = await collect(second.events);
    expect(events).toContainEqual({ type: 'final_text', content: 'finished after restart' });
    expect(events.at(-1)).toEqual({ type: 'done', sessionId: 'agy-hosted', terminationReason: 'normal' });
    expect(readRunHostInput(key).filter(line => line.includes('hosted prompt'))).toHaveLength(1);
  }, 20_000);

  it('ends the agent when stopped for a non-shutdown reason', async () => {
    const agy = await hostedAgy();
    const key = newRunHostKey();
    const run = (await agy.adapter.prepareRun({ runId: 'agy-hosted', prompt: 'hosted prompt', cwd: dir, host: { key } })).start();
    const stream = run.events[Symbol.asyncIterator]();
    await next(stream, 'system');
    const [pid] = await agy.pids();
    await run.stop('cancelled');
    while (!(await stream.next()).done) { /* drained */ }
    expect(await run.waitForExit(3000)).toBe(true);
    await until(() => !alive(pid!));
  }, 20_000);
});

describe('Antigravity ACP process contract', () => {
  async function acpFixture(mode: string, version = '1.5.23') {
    const dir = await realpath(await mkdtemp(join(tmpdir(), 'agy-acp-'))); dirs.push(dir);
    const binary = join(dir, 'agy');
    const cleanupRecordPath = join(dir, 'acp-cleanups.jsonl');
    await writeFile(binary, `#!${process.execPath}
import { appendFileSync, writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
const argv = process.argv.slice(2);
if (argv.includes('--version')) { console.log(${JSON.stringify(version)}); process.exit(0); }
if (argv[0] === 'conversations') {
  appendFileSync(${JSON.stringify(cleanupRecordPath)}, JSON.stringify(argv) + '\\n');
  process.exit(0);
}
const mode = ${JSON.stringify(mode)};
const recordPath = ${JSON.stringify(join(dir, 'acp-record.json'))};
const messages = [];
const save = () => writeFileSync(recordPath, JSON.stringify({
  argv,
  env: {
    GEMINI_API_KEY: process.env.GEMINI_API_KEY,
    GOOGLE_GEMINI_BASE_URL: process.env.GOOGLE_GEMINI_BASE_URL,
    LARK_CHANNEL_PROFILE: process.env.LARK_CHANNEL_PROFILE,
  },
  messages,
}));
const send = msg => process.stdout.write(JSON.stringify(msg) + '\\n');
const update = (sessionId, upd) => send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update: upd } });
const configOptions = (model = 'gemini-4-carbon', thought = 'medium') => [
  { id: 'model', currentValue: model, options: [{ value: 'gemini-4-carbon' }, { value: 'gemini-4-neon' }] },
  {
    id: 'thought_level',
    currentValue: thought,
    options: model === 'gemini-4-neon'
      ? [{ value: 'low' }, { value: 'medium' }, { value: 'high' }, { value: 'xhigh' }]
      : [{ value: 'low' }, { value: 'medium' }, { value: 'high' }],
  },
  { id: 'mode', currentValue: 'default', options: [{ value: 'default' }, { value: 'plan' }] },
];

let currentModel = 'gemini-4-carbon';
let sessionId = 'acp-session-1';
let activePromptId = null;
let firstPromptText = '';
let permPendingId = null;

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  messages.push(msg);
  save();

  if (msg.method === 'initialize') {
    const sessionCapabilities = mode === 'no-fork-cap'
      ? { resume: {}, close: {} }
      : { resume: {}, close: {}, fork: {} };
    send({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        protocolVersion: 1,
        agentCapabilities: { sessionCapabilities },
        agentInfo: { name: 'antigravity-acp', version: ${JSON.stringify(version)} },
      },
    });
    return;
  }
  if (msg.method === 'authenticate') {
    send({ jsonrpc: '2.0', id: msg.id, result: {} });
    return;
  }
  if (msg.method === 'session/new' || msg.method === 'session/resume' || msg.method === 'session/fork') {
    if (msg.method === 'session/fork' && mode === 'fork-method-not-found') {
      send({ jsonrpc: '2.0', id: msg.id, error: { code: -32601, message: 'Method not found' } });
      return;
    }
    if (msg.method === 'session/fork' && mode === 'fork-empty-id') {
      send({
        jsonrpc: '2.0',
        id: msg.id,
        result: { models: { currentModelId: currentModel, availableModels: [] }, configOptions: configOptions(currentModel) },
      });
      return;
    }
    sessionId = msg.method === 'session/fork'
      ? (mode === 'fork-same-id' ? msg.params?.sessionId : 'forked-session-2')
      : (msg.params?.sessionId || 'acp-session-1');
    send({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        sessionId,
        models: {
          currentModelId: currentModel,
          availableModels: [{ modelId: 'gemini-4-carbon' }, { modelId: 'gemini-4-carbon-high' }],
        },
        configOptions: configOptions(currentModel),
      },
    });
    return;
  }
  if (msg.method === 'session/set_config_option') {
    if (msg.params?.configId === 'model') {
      if (msg.params.value === 'custom-gw-model') {
        send({ jsonrpc: '2.0', id: msg.id, error: { code: -32602, message: 'Unknown model ID: custom-gw-model' } });
        return;
      }
      currentModel = msg.params.value;
    }
    send({ jsonrpc: '2.0', id: msg.id, result: { configOptions: configOptions(currentModel) } });
    return;
  }
  if (msg.method === 'session/set_model') {
    currentModel = msg.params?.modelId || currentModel;
    send({ jsonrpc: '2.0', id: msg.id, result: {} });
    return;
  }
  if (msg.method === 'session/cancel') {
    if (activePromptId !== null) {
      const id = activePromptId;
      activePromptId = null;
      send({ jsonrpc: '2.0', id, result: { stopReason: 'cancelled' } });
    }
    return;
  }
  if (msg.id === 900 && !msg.method) {
    if (permPendingId !== null) {
      const promptId = permPendingId;
      permPendingId = null;
      update(sessionId, { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'permission-handled' } });
      send({ jsonrpc: '2.0', id: promptId, result: { stopReason: 'end_turn' } });
    }
    return;
  }
  if (msg.method === 'session/prompt') {
    if (mode === 'invalid-json') {
      process.stdout.write('{not-valid-json\\n');
      return;
    }
    if (mode === 'normal') {
      update(sessionId, { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'thinking...' } });
      update(sessionId, { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Working on it.' } });
      update(sessionId, { sessionUpdate: 'tool_call', toolCallId: 'tc-1', name: 'run_command', rawInput: { CommandLine: 'ls' }, status: 'in_progress' });
      update(sessionId, { sessionUpdate: 'tool_call_update', toolCallId: 'tc-1', name: 'run_command', status: 'completed', rawOutput: { output: 'file.txt', exit_code: 0 } });
      update(sessionId, { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Final ACP answer' } });
      update(sessionId, { sessionUpdate: 'usage_update', used: 1200, size: 1000000 });
      send({
        jsonrpc: '2.0',
        id: msg.id,
        result: { stopReason: 'end_turn', usage: { inputTokens: 100, outputTokens: 25, cachedReadTokens: 40, thoughtTokens: 12 } },
      });
      return;
    }
    if (mode === 'steer') {
      if (activePromptId === null) {
        activePromptId = msg.id;
        firstPromptText = (msg.params?.prompt?.[0]?.text || '');
        update(sessionId, { sessionUpdate: 'tool_call', toolCallId: 'tc-steer', name: 'run_command', rawInput: { CommandLine: 'sleep 5' }, status: 'in_progress' });
      } else {
        const prevId = activePromptId;
        activePromptId = msg.id;
        // Real agy acp immediately resolves the prior prompt as end_turn when steered mid-turn.
        send({
          jsonrpc: '2.0',
          id: prevId,
          result: { stopReason: 'end_turn', usage: { inputTokens: 100, outputTokens: 5, cachedReadTokens: 20, thoughtTokens: 3 } },
        });
        const blocks = msg.params?.prompt || [];
        const steerText = blocks[0]?.text || '';
        const imageCount = blocks.filter(b => b.type === 'image').length;
        update(sessionId, { sessionUpdate: 'tool_call_update', toolCallId: 'tc-steer', name: 'run_command', status: 'completed', rawOutput: { output: 'done', exit_code: 0 } });
        update(sessionId, { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: \`\${firstPromptText} + \${steerText} (images=\${imageCount})\` } });
        send({
          jsonrpc: '2.0',
          id: msg.id,
          result: { stopReason: 'end_turn', usage: { inputTokens: 50, outputTokens: 15, cachedReadTokens: 10, thoughtTokens: 4 } },
        });
        activePromptId = null;
      }
      return;
    }
    if (mode === 'steer-timeout') {
      if (activePromptId === null) {
        activePromptId = msg.id;
        update(sessionId, { sessionUpdate: 'tool_call', toolCallId: 'tc-hang', name: 'run_command', status: 'in_progress' });
      }
      // Deliberately do not respond to prompt #1 or steer #2.
      return;
    }
    if (mode === 'permission') {
      permPendingId = msg.id;
      send({
        jsonrpc: '2.0',
        id: 900,
        method: 'session/request_permission',
        params: {
          sessionId,
          toolCall: { toolCallId: 'tc-perm', name: 'write_to_file' },
          options: [
            { optionId: 'allow-1', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'reject-1', name: 'Reject once', kind: 'reject_once' },
          ],
        },
      });
      return;
    }
    if (mode === 'cancel') {
      activePromptId = msg.id;
      update(sessionId, { sessionUpdate: 'tool_call', toolCallId: 'tc-cancel', name: 'run_command', status: 'in_progress' });
      return;
    }
  }
});
rl.on('close', () => { save(); process.exit(0); });
`);
    await chmod(binary, 0o755);
    return {
      dir,
      binary,
      record: async () => JSON.parse(await readFile(join(dir, 'acp-record.json'), 'utf8')) as {
        argv: string[];
        env: Record<string, string | undefined>;
        messages: Array<Record<string, unknown>>;
      },
      cleanups: () => existsSync(cleanupRecordPath)
        ? readFileSync(cleanupRecordPath, 'utf8').trim().split('\n').filter(Boolean).map(line => JSON.parse(line) as string[])
        : [],
      options: { runId: 'acp-run', cwd: dir, prompt: 'hello acp', sandbox: 'danger-full-access' as const },
    };
  }

  async function nextEvent<T extends AgentEvent['type']>(
    iterator: AsyncIterator<AgentEvent>,
    type: T,
  ): Promise<Extract<AgentEvent, { type: T }>> {
    for (;;) {
      const step = await iterator.next();
      if (step.done) throw new Error(`stream ended before ${type}`);
      if (step.value.type === type) return step.value as Extract<AgentEvent, { type: T }>;
    }
  }

  it('runs full ACP handshake, clamps effort, attaches base64 images + path fallback, and emits structured events', async () => {
    const h = await acpFixture('normal');
    const imgPath = join(h.dir, 'sample.png');
    await writeFile(imgPath, Buffer.from('fake-png-bytes'));
    const missingImg = join(h.dir, 'missing.png');
    // Default transport (omitted) is ACP.
    const adapter = new AgyAdapter({
      binary: h.binary,
      authMode: 'api_key',
      apiKey: 'gk-acp-test',
      baseUrl: 'https://gw.example',
      systemPrompt: identity => `System for ${identity?.openId}`,
      env: { LARK_CHANNEL_PROFILE: 'acp-profile' },
    });
    adapter.setBotIdentity({ openId: 'bot-acp' });
    const run = (await adapter.prepareRun({
      ...h.options,
      model: 'gemini-4-carbon[1m]',
      reasoningEffort: 'xhigh',
      images: [imgPath, missingImg],
    })).start();
    expect(run.capabilities).toEqual({ input: 'active-turn', finalAnswer: 'separate-event' });

    const events = await collect(run.events);
    expect(await run.waitForExit(2000)).toBe(true);
    expect(events).toContainEqual({ type: 'system', sessionId: 'acp-session-1', cwd: h.dir, model: 'gemini-4-carbon' });
    expect(events).toContainEqual({ type: 'thinking', delta: 'thinking...' });
    expect(events).toContainEqual({ type: 'tool_use', id: 'tc-1', name: 'run_command', input: { CommandLine: 'ls' } });
    expect(events).toContainEqual({ type: 'tool_result', id: 'tc-1', output: 'file.txt', isError: false });
    expect(events).toContainEqual({ type: 'interim_answer', content: 'Working on it.' });
    expect(events).toContainEqual({ type: 'final_text', content: 'Final ACP answer' });
    expect(events).toContainEqual({
      type: 'usage',
      inputTokens: 100,
      outputTokens: 25,
      cachedInputTokens: 40,
      reasoningOutputTokens: 12,
      contextTokens: 1200,
      contextWindowTokens: 1000000,
    });
    expect(events.at(-1)).toEqual({ type: 'done', sessionId: 'acp-session-1', terminationReason: 'normal' });

    const rec = await h.record();
    expect(rec.argv).toEqual(['acp', '--dangerously-skip-permissions']);
    expect(rec.env.GEMINI_API_KEY).toBe('gk-acp-test');
    expect(rec.env.GOOGLE_GEMINI_BASE_URL).toBe('https://gw.example');
    expect(rec.env.LARK_CHANNEL_PROFILE).toBe('acp-profile');
    expect(rec.messages.map(m => m.method)).toEqual([
      'initialize',
      'authenticate',
      'session/new',
      'session/set_config_option',
      'session/set_config_option',
      'session/prompt',
    ]);
    const newReq = rec.messages.find(m => m.method === 'session/new')!;
    expect(newReq.params).toMatchObject({
      cwd: h.dir,
      _meta: { antigravity: { systemPrompt: { append: 'System for bot-acp' } } },
    });
    const effortReq = rec.messages.find(m => m.method === 'session/set_config_option' && (m.params as Record<string, unknown>).configId === 'thought_level')!;
    // gemini-4-carbon only advertises low/medium/high, so xhigh clamps down to high.
    expect((effortReq.params as Record<string, unknown>).value).toBe('high');
    const promptReq = rec.messages.find(m => m.method === 'session/prompt')!;
    const blocks = (promptReq.params as { prompt: Array<Record<string, unknown>> }).prompt;
    expect(blocks[0]).toMatchObject({ type: 'text' });
    expect(String(blocks[0]!.text)).toContain('hello acp');
    expect(String(blocks[0]!.text)).toContain(JSON.stringify(missingImg));
    expect(blocks[1]).toEqual({
      type: 'image',
      data: Buffer.from('fake-png-bytes').toString('base64'),
      mimeType: 'image/png',
    });
  });

  it('steers an active ACP turn with correlated receipts, deduplicates messageId, and sums usage', async () => {
    const h = await acpFixture('steer');
    const steerImg = join(h.dir, 'steer.webp');
    await writeFile(steerImg, Buffer.from('webp-bytes'));
    const adapter = new AgyAdapter({ binary: h.binary, transport: 'acp', authMode: 'oauth' });
    const run = (await adapter.prepareRun({ ...h.options, prompt: 'initial' })).start();
    const iter = run.events[Symbol.asyncIterator]();
    await nextEvent(iter, 'tool_use');

    const r1 = run.sendInput!({ text: 'add token 99', messageId: 'msg-1', images: [steerImg] });
    const dup = run.sendInput!({ text: 'add token 99', messageId: 'msg-1', images: [steerImg] });
    expect(await Promise.all([r1, dup])).toEqual([
      { status: 'accepted', messageId: 'msg-1', scope: 'active-turn' },
      { status: 'accepted', messageId: 'msg-1', scope: 'active-turn' },
    ]);

    const rest = await collect({ [Symbol.asyncIterator]: () => iter });
    expect(await run.waitForExit(2000)).toBe(true);
    expect(rest).toContainEqual({ type: 'final_text', content: 'initial + add token 99 (images=1)' });
    expect(rest).toContainEqual({
      type: 'usage',
      inputTokens: 150,
      outputTokens: 20,
      cachedInputTokens: 30,
      reasoningOutputTokens: 7,
    });
    expect(rest.at(-1)).toEqual({ type: 'done', sessionId: 'acp-session-1', terminationReason: 'normal' });
    expect(await run.sendInput!({ text: 'late', messageId: 'msg-2' })).toEqual({ status: 'inactive', messageId: 'msg-2' });

    const rec = await h.record();
    expect(rec.messages.some(m => m.method === 'authenticate')).toBe(false);
    expect(rec.messages.filter(m => m.method === 'session/prompt')).toHaveLength(2);
  });

  it('returns unknown when an ACP steer is not acknowledged before steerAckTimeoutMs', async () => {
    const h = await acpFixture('steer-timeout');
    const adapter = new AgyAdapter({ binary: h.binary, transport: 'acp', authMode: 'oauth', steerAckTimeoutMs: 120 });
    const run = (await adapter.prepareRun(h.options)).start();
    const iter = run.events[Symbol.asyncIterator]();
    await nextEvent(iter, 'tool_use');

    const receipt = await run.sendInput!({ text: 'unacked steer', messageId: 'msg-timeout' });
    expect(receipt).toMatchObject({ status: 'unknown', messageId: 'msg-timeout' });
    await run.stop('cancelled');
    while (!(await iter.next()).done) { /* drained */ }
    expect(await run.waitForExit(2000)).toBe(true);
  });

  it('supports session/resume, session/fork, session/set_model, and hints when a custom model ID is rejected', async () => {
    const h = await acpFixture('normal');
    const adapter = new AgyAdapter({ binary: h.binary, transport: 'acp', authMode: 'oauth' });

    const forkRun = (await adapter.prepareRun({
      ...h.options,
      sessionId: 'parent-session',
      forkSession: true,
      model: 'gemini-4-carbon-high',
    })).start();
    const forkEvents = await collect(forkRun.events);
    expect(await forkRun.waitForExit(2000)).toBe(true);
    expect(forkEvents).toContainEqual({ type: 'system', sessionId: 'forked-session-2', cwd: h.dir, model: 'gemini-4-carbon-high' });
    const forkRec = await h.record();
    expect(forkRec.messages.some(m => m.method === 'session/fork')).toBe(true);
    expect(forkRec.messages.some(m => m.method === 'session/set_model')).toBe(true);

    const resumeRun = (await adapter.prepareRun({ ...h.options, sessionId: 'existing-session' })).start();
    const resumeEvents = await collect(resumeRun.events);
    expect(await resumeRun.waitForExit(2000)).toBe(true);
    expect(resumeEvents.at(-1)).toEqual({ type: 'done', sessionId: 'existing-session', terminationReason: 'normal' });
    expect((await h.record()).messages.some(m => m.method === 'session/resume')).toBe(true);

    const badModelRun = (await adapter.prepareRun({ ...h.options, model: 'custom-gw-model' })).start();
    const badModelEvents = await collect(badModelRun.events);
    expect(await badModelRun.waitForExit(2000)).toBe(true);
    expect(badModelEvents).toContainEqual(expect.objectContaining({
      type: 'error',
      message: expect.stringContaining('transport = "stream-json"'),
    }));

    await expect(async () => (await adapter.prepareRun({ ...h.options, forkSession: true })).start())
      .rejects.toThrow('requires a parent session');
    expect(h.cleanups()).toEqual([]);
  });

  it('rejects session/fork when server capabilities omit fork or return -32601', async () => {
    const noCapH = await acpFixture('no-fork-cap', '1.5.22');
    const noCapAdapter = new AgyAdapter({ binary: noCapH.binary, transport: 'acp', authMode: 'oauth' });
    const noCapRun = (await noCapAdapter.prepareRun({
      ...noCapH.options,
      sessionId: 'parent-session',
      forkSession: true,
    })).start();
    const noCapEvents = await collect(noCapRun.events);
    expect(await noCapRun.waitForExit(3000)).toBe(true);
    expect(noCapEvents).toContainEqual(expect.objectContaining({
      type: 'error',
      message: expect.stringContaining('requires agy >= 1.5.23'),
    }));
    const noCapRec = await noCapH.record();
    expect(noCapRec.messages.some(m => m.method === 'session/fork')).toBe(false);
    expect(noCapRec.messages.some(m => m.method === 'session/prompt')).toBe(false);

    const notFoundH = await acpFixture('fork-method-not-found', '1.5.22');
    const notFoundAdapter = new AgyAdapter({ binary: notFoundH.binary, transport: 'acp', authMode: 'oauth' });
    const notFoundRun = (await notFoundAdapter.prepareRun({
      ...notFoundH.options,
      sessionId: 'parent-session',
      forkSession: true,
    })).start();
    const notFoundEvents = await collect(notFoundRun.events);
    expect(await notFoundRun.waitForExit(3000)).toBe(true);
    expect(notFoundEvents).toContainEqual(expect.objectContaining({
      type: 'error',
      message: expect.stringContaining('requires agy >= 1.5.23'),
    }));
    expect((await notFoundH.record()).messages.some(m => m.method === 'session/prompt')).toBe(false);
  });

  it.each(['fork-same-id', 'fork-empty-id'] as const)('fails closed on %s without sending a prompt to the parent', async mode => {
    const h = await acpFixture(mode);
    const adapter = new AgyAdapter({ binary: h.binary, transport: 'acp', authMode: 'oauth' });
    const run = (await adapter.prepareRun({
      ...h.options,
      sessionId: 'parent-session',
      forkSession: true,
      ephemeralSession: true,
    })).start();
    const events = await collect(run.events);
    expect(await run.waitForExit(3000)).toBe(true);
    expect(events).toContainEqual(expect.objectContaining({
      type: 'error',
      message: expect.stringContaining('session/fork'),
    }));
    const rec = await h.record();
    expect(rec.messages.some(m => m.method === 'session/prompt')).toBe(false);
    expect(h.cleanups()).toEqual([]);
  });

  it('cleans up ephemeral forked conversations on exit without touching the parent session', async () => {
    const h = await acpFixture('normal');
    const adapter = new AgyAdapter({ binary: h.binary, transport: 'acp', authMode: 'oauth' });
    const run = (await adapter.prepareRun({
      ...h.options,
      sessionId: 'parent-session',
      forkSession: true,
      ephemeralSession: true,
    })).start();
    const events = await collect(run.events);
    expect(await run.waitForExit(3000)).toBe(true);
    expect(events).toContainEqual({ type: 'final_text', content: 'Final ACP answer' });
    await vi.waitFor(() => {
      expect(h.cleanups()).toEqual([['conversations', 'clean', '-y', '--', 'forked-session-2']]);
    }, { timeout: 10_000 });
  });

  it('enforces read-only plan mode permission rejection and workspace-write flags', async () => {
    const roH = await acpFixture('permission');
    const roRun = (await new AgyAdapter({ binary: roH.binary, transport: 'acp', authMode: 'oauth' }).prepareRun({
      ...roH.options, sandbox: 'read-only',
    })).start();
    const roEvents = await collect(roRun.events);
    expect(await roRun.waitForExit(2000)).toBe(true);
    expect(roEvents).toContainEqual(expect.objectContaining({ type: 'status', code: 'tool-permission-denied' }));
    expect(roEvents).toContainEqual({ type: 'final_text', content: 'permission-handled' });
    const roRec = await roH.record();
    expect(roRec.argv).toEqual(['acp']);
    expect(roRec.messages).toContainEqual(expect.objectContaining({
      method: 'session/set_config_option',
      params: { sessionId: 'acp-session-1', configId: 'mode', value: 'plan' },
    }));
    expect(roRec.messages).toContainEqual({
      jsonrpc: '2.0',
      id: 900,
      result: { outcome: { outcome: 'selected', optionId: 'reject-1' } },
    });

    const wsH = await acpFixture('normal');
    const extraDir = join(wsH.dir, 'extra');
    const wsRun = (await new AgyAdapter({ binary: wsH.binary, transport: 'acp', authMode: 'oauth' }).prepareRun({
      ...wsH.options, sandbox: 'workspace-write', additionalDirs: [extraDir],
    })).start();
    await collect(wsRun.events);
    expect(await wsRun.waitForExit(2000)).toBe(true);
    expect((await wsH.record()).argv).toEqual(['acp', '--sandbox', '--dangerously-skip-permissions', '--add-dir', extraDir]);
  });

  it('cancels via session/cancel on stop and fails closed on invalid JSON', async () => {
    const cancelH = await acpFixture('cancel');
    const cancelRun = (await new AgyAdapter({ binary: cancelH.binary, transport: 'acp', authMode: 'oauth' }).prepareRun(cancelH.options)).start();
    const iter = cancelRun.events[Symbol.asyncIterator]();
    await nextEvent(iter, 'tool_use');
    await cancelRun.stop('cancelled');
    const tail = await collect({ [Symbol.asyncIterator]: () => iter });
    expect(await cancelRun.waitForExit(2000)).toBe(true);
    expect(tail.at(-1)).toEqual({ type: 'done', sessionId: 'acp-session-1', terminationReason: 'interrupted' });
    expect((await cancelH.record()).messages.some(m => m.method === 'session/cancel')).toBe(true);

    const badH = await acpFixture('invalid-json');
    const badRun = (await new AgyAdapter({ binary: badH.binary, transport: 'acp', authMode: 'oauth' }).prepareRun(badH.options)).start();
    const badEvents = await collect(badRun.events);
    expect(await badRun.waitForExit(2000)).toBe(true);
    expect(badEvents).toContainEqual(expect.objectContaining({
      type: 'error',
      message: expect.stringContaining('invalid JSON'),
    }));
  });
});

describe.skipIf(process.platform === 'win32')('Antigravity ACP under run hosts', () => {
  let dir: string;
  let restoreHosts: (() => Promise<void>) | undefined;

  beforeEach(async () => {
    dir = await realpath(await mkdtemp(join(tmpdir(), 'agy-acp-host-')));
    restoreHosts = isolateRunHosts(join(dir, 'hosts'));
  });

  afterEach(async () => {
    await writeFile(join(dir, 'release'), '').catch(() => {});
    await restoreHosts?.();
    await rm(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  });

  async function hostedAcpAgy() {
    const binary = join(dir, 'agy-acp-hosted.mjs');
    await writeFile(binary, `#!${process.execPath}
import { appendFileSync, existsSync } from 'node:fs';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
const argv = process.argv.slice(2);
if (argv.includes('--version')) { console.log('1.5.22'); process.exit(0); }
const dir = ${JSON.stringify(dir)};
appendFileSync(join(dir, 'pids.log'), process.pid + '\\n');
const send = msg => process.stdout.write(JSON.stringify(msg) + '\\n');
const update = upd => send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId: 'acp-hosted-1', update: upd } });

let activePromptId = null;
const prompts = [];
let timer = null;

function finishWhenReleased() {
  if (timer) return;
  timer = setInterval(() => {
    if (!existsSync(join(dir, 'release'))) return;
    clearInterval(timer);
    timer = null;
    if (activePromptId === null) return;
    const finalId = activePromptId;
    activePromptId = null;
    update({ sessionUpdate: 'tool_call_update', toolCallId: 'tc-host', name: 'run_command', status: 'completed', rawOutput: { output: 'ok', exit_code: 0 } });
    update({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'completed: ' + prompts.join(' | ') } });
    send({ jsonrpc: '2.0', id: finalId, result: { stopReason: 'end_turn', usage: { inputTokens: 20, outputTokens: 8 } } });
  }, 20);
}

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    send({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1 } });
  } else if (msg.method === 'session/new') {
    send({ jsonrpc: '2.0', id: msg.id, result: { sessionId: 'acp-hosted-1', models: { currentModelId: 'gemini-4-carbon' }, configOptions: [] } });
  } else if (msg.method === 'session/prompt') {
    const promptText = msg.params?.prompt?.[0]?.text || '';
    prompts.push(promptText);
    if (activePromptId !== null) {
      const prevId = activePromptId;
      activePromptId = msg.id;
      send({ jsonrpc: '2.0', id: prevId, result: { stopReason: 'end_turn', usage: { inputTokens: 10, outputTokens: 2 } } });
    } else {
      activePromptId = msg.id;
      update({ sessionUpdate: 'tool_call', toolCallId: 'tc-host', name: 'run_command', rawInput: { CommandLine: 'sleep 5' }, status: 'in_progress' });
      finishWhenReleased();
    }
  }
});
rl.on('close', () => {
  if (timer) clearInterval(timer);
  process.exit(0);
});
`);
    await chmod(binary, 0o755);
    const adapter = new AgyAdapter({ binary, authMode: 'oauth' });
    const pids = async () => (await readFile(join(dir, 'pids.log'), 'utf8')).trim().split('\n').filter(Boolean).map(Number);
    return { binary, adapter, pids };
  }

  async function next<T extends AgentEvent['type']>(
    iterator: AsyncIterator<AgentEvent>,
    type: T,
  ): Promise<Extract<AgentEvent, { type: T }>> {
    for (;;) {
      const result = await iterator.next();
      if (result.done) throw new Error(`stream ended before ${type}`);
      if (result.value.type === type) return result.value as Extract<AgentEvent, { type: T }>;
    }
  }

  async function until(predicate: () => boolean | Promise<boolean>, timeoutMs = 5000): Promise<void> {
    const deadline = Date.now() + timeoutMs;
    while (!await predicate()) {
      if (Date.now() > deadline) throw new Error('condition not reached');
      await new Promise(resolve => setTimeout(resolve, 20));
    }
  }

  function alive(pid: number): boolean {
    try { process.kill(pid, 0); } catch { return false; }
    try { return readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1]?.[0] !== 'Z'; } catch { return true; }
  }

  it('survives shutdown detach, supports mid-turn steering after reattach, and auto-detects ACP transport', async () => {
    const agy = await hostedAcpAgy();
    const key = newRunHostKey();
    const options = { runId: 'acp-hosted', prompt: 'initial hosted', cwd: dir };
    const first = (await agy.adapter.prepareRun({ ...options, host: { key } })).start();
    expect(first.detachOnShutdown).toBe(true);
    const stream = first.events[Symbol.asyncIterator]();
    expect(await next(stream, 'system')).toMatchObject({ sessionId: 'acp-hosted-1' });
    expect(await next(stream, 'tool_use')).toMatchObject({ id: 'tc-host', name: 'run_command' });

    await first.stop('shutdown');
    const tail = await collect({ [Symbol.asyncIterator]: () => stream });
    expect(tail.at(-1)).toMatchObject({ type: 'done', terminationReason: 'interrupted' });

    const [pid] = await agy.pids();
    expect(alive(pid!)).toBe(true);
    expect(await probeRunHost(key)).toBe('running');

    // Even if the next bridge instance defaults to stream-json, attach auto-detects the hosted ACP run.
    const reattachAdapter = new AgyAdapter({ binary: agy.binary, transport: 'stream-json', authMode: 'oauth' });
    const second = (await reattachAdapter.prepareRun({ ...options, host: { key, attach: true } })).start();
    expect(second.capabilities).toEqual({ input: 'active-turn', finalAnswer: 'separate-event' });
    const replay = second.events[Symbol.asyncIterator]();
    expect(await next(replay, 'system')).toMatchObject({ sessionId: 'acp-hosted-1' });
    expect(await next(replay, 'tool_use')).toMatchObject({ id: 'tc-host' });

    const receipt = await second.sendInput!({ text: 'steered after restart', messageId: 'steer-after-restart' });
    expect(receipt).toEqual({ status: 'accepted', messageId: 'steer-after-restart', scope: 'active-turn' });

    await writeFile(join(dir, 'release'), '');
    const events = await collect({ [Symbol.asyncIterator]: () => replay });
    expect(events).toContainEqual({ type: 'final_text', content: 'completed: initial hosted | steered after restart' });
    expect(events).toContainEqual({
      type: 'usage',
      inputTokens: 30,
      outputTokens: 10,
      cachedInputTokens: 0,
      reasoningOutputTokens: 0,
    });
    expect(events.at(-1)).toEqual({ type: 'done', sessionId: 'acp-hosted-1', terminationReason: 'normal' });
    expect(await second.waitForExit(3000)).toBe(true);
    await until(() => !alive(pid!));
    expect(await agy.pids()).toEqual([pid]);
  }, 20_000);

  it('delivers an ACP turn that completed while detached and closes stdin so the process exits cleanly', async () => {
    const agy = await hostedAcpAgy();
    const key = newRunHostKey();
    const options = { runId: 'acp-hosted-done', prompt: 'detached completion', cwd: dir };
    const first = (await agy.adapter.prepareRun({ ...options, host: { key } })).start();
    const stream = first.events[Symbol.asyncIterator]();
    await next(stream, 'tool_use');
    await first.stop('shutdown');
    while (!(await stream.next()).done) { /* drained */ }
    const [pid] = await agy.pids();

    // Release while detached; ACP finishes the prompt and stays alive waiting for stdin EOF.
    await writeFile(join(dir, 'release'), '');
    await new Promise(resolve => setTimeout(resolve, 150));

    const second = (await agy.adapter.prepareRun({ ...options, host: { key, attach: true } })).start();
    const events = await collect(second.events);
    expect(events).toContainEqual({ type: 'final_text', content: 'completed: detached completion' });
    expect(events.at(-1)).toEqual({ type: 'done', sessionId: 'acp-hosted-1', terminationReason: 'normal' });
    expect(await second.waitForExit(3000)).toBe(true);
    await until(() => !alive(pid!));
  }, 20_000);
});

describe('Antigravity ACP automatic retry on transient status banners', () => {
  afterEach(() => { vi.useRealTimers(); });

  it('retries FAILED_PRECONDITION location errors in a fresh ACP process and resumes the session', async () => {
    const dir = await realpath(await mkdtemp(join(tmpdir(), 'agy-acp-retry-')));
    dirs.push(dir);
    const binary = join(dir, 'agy');
    const recordPath = join(dir, 'attempts.json');
    await writeFile(binary, `#!${process.execPath}
import { readFileSync, writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
if (process.argv.slice(2).includes('--version')) { console.log('1.5.27'); process.exit(0); }
const recordPath = ${JSON.stringify(recordPath)};
let attempts = [];
try { attempts = JSON.parse(readFileSync(recordPath, 'utf8')); } catch {}
const attemptIndex = attempts.length;
const current = { openMethod: null, sessionId: null, prompt: null };
attempts.push(current);
writeFileSync(recordPath, JSON.stringify(attempts));
const send = msg => process.stdout.write(JSON.stringify(msg) + '\\n');
const update = (sid, upd) => send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId: sid, update: upd } });
let sessionId = 'acp-retry-session';
const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    send({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: { sessionCapabilities: { resume: {} } } } });
    return;
  }
  if (msg.method === 'session/new' || msg.method === 'session/resume') {
    current.openMethod = msg.method;
    sessionId = msg.params?.sessionId || sessionId;
    current.sessionId = sessionId;
    writeFileSync(recordPath, JSON.stringify(attempts));
    send({ jsonrpc: '2.0', id: msg.id, result: { sessionId, models: { currentModelId: 'gemini-4-neon', availableModels: [] }, configOptions: [] } });
    return;
  }
  if (msg.method === 'session/prompt') {
    current.prompt = msg.params?.prompt?.[0]?.text || '';
    writeFileSync(recordPath, JSON.stringify(attempts));
    if (attemptIndex === 0) {
      update(sessionId, {
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: '\\n⚠ FAILED_PRECONDITION (code 400): User location is not supported for the API use.\\n' },
      });
      send({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'end_turn' } });
    } else {
      update(sessionId, {
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Recovered on fresh connection' },
      });
      send({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'end_turn' } });
    }
  }
});
rl.on('close', () => process.exit(0));
`);
    await chmod(binary, 0o755);

    vi.useFakeTimers();
    const adapter = new AgyAdapter({ binary, authMode: 'oauth' });
    const options = { runId: 'agy-location-retry', cwd: dir, prompt: 'run check' };
    const run = retryingRun({
      agent: adapter,
      initialRun: (await adapter.prepareRun(options)).start(),
      options,
      exitGraceMs: 1000,
      canRetry: () => true,
    });
    try {
      const iterator = run.events[Symbol.asyncIterator]();
      const events: AgentEvent[] = [];
      for (;;) {
        const next = await iterator.next();
        if (next.done) throw new Error('expected transient retry event');
        events.push(next.value);
        if (next.value.type === 'retry') break;
      }
      expect(events.at(-1)).toMatchObject({
        type: 'retry',
        attempt: 1,
        maxAttempts: 5,
        delayMs: 30_000,
        failureKind: 'transient',
      });
      const resumed = iterator.next();
      await vi.advanceTimersByTimeAsync(30_000);
      events.push((await resumed).value);
      for (;;) {
        const next = await iterator.next();
        if (next.done) break;
        events.push(next.value);
      }
      expect(events.filter(e => e.type === 'error')).toEqual([]);
      expect(events.filter(e => e.type === 'final_text')).toEqual([
        { type: 'final_text', content: 'Recovered on fresh connection' },
      ]);
      expect(events.filter(e => e.type === 'done')).toEqual([
        { type: 'done', sessionId: 'acp-retry-session', terminationReason: 'normal' },
      ]);
      const attempts = JSON.parse(await readFile(recordPath, 'utf8'));
      expect(attempts).toHaveLength(2);
      expect(attempts[0]).toMatchObject({ openMethod: 'session/new', sessionId: 'acp-retry-session', prompt: 'run check' });
      expect(attempts[1]).toMatchObject({ openMethod: 'session/resume', sessionId: 'acp-retry-session', prompt: 'run check' });
      expect(await run.waitForExit(1000)).toBe(true);
    } finally {
      await run.stop();
    }
  }, 15_000);

  it('resumes with a continuation prompt when a location error happens after mid-turn tool progress', async () => {
    const dir = await realpath(await mkdtemp(join(tmpdir(), 'agy-acp-retry-progress-')));
    dirs.push(dir);
    const binary = join(dir, 'agy');
    const recordPath = join(dir, 'attempts.json');
    await writeFile(binary, `#!${process.execPath}
import { readFileSync, writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
if (process.argv.slice(2).includes('--version')) { console.log('1.5.27'); process.exit(0); }
const recordPath = ${JSON.stringify(recordPath)};
let attempts = [];
try { attempts = JSON.parse(readFileSync(recordPath, 'utf8')); } catch {}
const attemptIndex = attempts.length;
const current = { openMethod: null, sessionId: null, prompt: null };
attempts.push(current);
writeFileSync(recordPath, JSON.stringify(attempts));
const send = msg => process.stdout.write(JSON.stringify(msg) + '\\n');
const update = (sid, upd) => send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId: sid, update: upd } });
let sessionId = 'acp-midturn-session';
const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    send({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: { sessionCapabilities: { resume: {} } } } });
    return;
  }
  if (msg.method === 'session/new' || msg.method === 'session/resume') {
    current.openMethod = msg.method;
    sessionId = msg.params?.sessionId || sessionId;
    current.sessionId = sessionId;
    writeFileSync(recordPath, JSON.stringify(attempts));
    send({ jsonrpc: '2.0', id: msg.id, result: { sessionId, models: { currentModelId: 'gemini-4-neon', availableModels: [] }, configOptions: [] } });
    return;
  }
  if (msg.method === 'session/prompt') {
    current.prompt = msg.params?.prompt?.[0]?.text || '';
    writeFileSync(recordPath, JSON.stringify(attempts));
    if (attemptIndex === 0) {
      update(sessionId, { sessionUpdate: 'tool_call', toolCallId: 'tc-1', name: 'read_file', rawInput: { Path: '/repo/a.ts' }, status: 'in_progress' });
      update(sessionId, { sessionUpdate: 'tool_call_update', toolCallId: 'tc-1', name: 'read_file', status: 'completed', rawOutput: { output: 'ok' } });
      update(sessionId, {
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: '⚠ FAILED_PRECONDITION (code 400): User location is not supported for the API use.' },
      });
      send({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'end_turn' } });
    } else {
      update(sessionId, {
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Continued cleanly after tool' },
      });
      send({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'end_turn' } });
    }
  }
});
rl.on('close', () => process.exit(0));
`);
    await chmod(binary, 0o755);

    vi.useFakeTimers();
    const adapter = new AgyAdapter({ binary, authMode: 'oauth' });
    const options = { runId: 'agy-midturn-location-retry', cwd: dir, prompt: 'inspect and summarize' };
    const run = retryingRun({
      agent: adapter,
      initialRun: (await adapter.prepareRun(options)).start(),
      options,
      exitGraceMs: 1000,
      canRetry: () => true,
    });
    try {
      const iterator = run.events[Symbol.asyncIterator]();
      const events: AgentEvent[] = [];
      for (;;) {
        const next = await iterator.next();
        if (next.done) throw new Error('expected transient retry event');
        events.push(next.value);
        if (next.value.type === 'retry') break;
      }
      const resumed = iterator.next();
      await vi.advanceTimersByTimeAsync(30_000);
      events.push((await resumed).value);
      for (;;) {
        const next = await iterator.next();
        if (next.done) break;
        events.push(next.value);
      }
      expect(events.filter(e => e.type === 'error')).toEqual([]);
      expect(events).toContainEqual({ type: 'tool_use', id: 'tc-1', name: 'read_file', input: { Path: '/repo/a.ts' } });
      expect(events.filter(e => e.type === 'final_text')).toEqual([
        { type: 'final_text', content: 'Continued cleanly after tool' },
      ]);
      const attempts = JSON.parse(await readFile(recordPath, 'utf8'));
      expect(attempts).toHaveLength(2);
      expect(attempts[1].openMethod).toBe('session/resume');
      expect(attempts[1].sessionId).toBe('acp-midturn-session');
      expect(attempts[1].prompt).toContain('不要重复执行已完成的操作');
      expect(await run.waitForExit(1000)).toBe(true);
    } finally {
      await run.stop();
    }
  }, 15_000);
});
