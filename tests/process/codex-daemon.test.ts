import { chmod, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { createHash, randomUUID } from 'node:crypto';
import { tmpdir } from 'node:os';
import { join, sep } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { WebSocketServer } from 'ws';
import { CodexAdapter } from '../../src/agent/codex/adapter';
import { buildLarkChannelEnv } from '../../src/agent/lark-channel-env';
import type { AgentEvent, AgentRun, AgentRunOptions } from '../../src/agent/types';

const dirs: string[] = [];
const closers: Array<() => Promise<void>> = [];

afterEach(async () => {
  await Promise.all(closers.splice(0).map(close => close()));
  await Promise.all(dirs.splice(0).map(dir => rm(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 })));
});

async function harness() {
  // Leave room for long CI temp roots in the Unix socket path.
  const dir = await mkdtemp(tmpdir() + sep);
  dirs.push(dir);
  const binary = join(dir, process.platform === 'win32' ? 'codex.cmd' : 'codex');
  const script = process.platform === 'win32' ? join(dir, 'codex.cjs') : binary;
  const daemonState = join(dir, 'daemon-running');
  const lifecycle = join(dir, 'lifecycle.jsonl');
  const socketPath = process.platform === 'win32' ? `\\\\.\\pipe\\codex-daemon-${randomUUID()}` : join(dir, 's');
  const requests: Array<{ method: string; params: any }> = [];

  const httpServer = createServer();
  const wsServer = new WebSocketServer({ server: httpServer });
  wsServer.on('connection', ws => {
    ws.on('message', data => {
      const message = JSON.parse(data.toString());
      if (message.method) requests.push({ method: message.method, params: message.params });
      const send = (value: unknown) => ws.send(JSON.stringify(value));
      const notify = (method: string, params: unknown) => send({ method, params });
      if (message.method === 'initialize') send({ id: message.id, result: {} });
      if (['thread/start', 'thread/resume', 'thread/fork'].includes(message.method)) {
        send({ id: message.id, result: { thread: { id: 'thread-1' } } });
      }
      if (message.method === 'turn/start') {
        send({ id: message.id, result: { turn: { id: 'turn-1' } } });
        notify('turn/started', { threadId: 'thread-1', turn: { id: 'turn-1' } });
        notify('item/completed', {
          threadId: 'thread-1',
          turnId: 'turn-1',
          item: { id: 'answer', type: 'agentMessage', text: 'daemon result' },
        });
        notify('turn/completed', { threadId: 'thread-1', turn: { id: 'turn-1', status: 'completed' } });
      }
    });
  });
  await new Promise<void>(resolve => httpServer.listen(socketPath, resolve));
  closers.push(async () => {
    for (const client of wsServer.clients) client.terminate();
    await new Promise<void>(resolve => wsServer.close(() => resolve()));
    await new Promise<void>(resolve => httpServer.close(() => resolve()));
  });

  await writeFile(script, `#!${process.execPath}
const fs = require('node:fs');
const args = process.argv.slice(2);
const record = value => fs.appendFileSync(${JSON.stringify(lifecycle)}, JSON.stringify(value) + '\\n');
record({ args, codexHome: process.env.CODEX_HOME });
if (args[0] === '--version') {
  process.stdout.write('codex 0.162.1\\n');
  process.exit(0);
}
if (args[0] === 'app-server' && args[1] === 'proxy') {
  const socket = require('node:net').connect(args[3]);
  process.stdin.pipe(socket).pipe(process.stdout);
  socket.on('error', () => process.exit(1));
  socket.on('close', () => process.exit(0));
  return;
}
if (args[0] === 'app-server' && args[1] === 'daemon') {
  if (args[2] === 'version') {
    if (!fs.existsSync(${JSON.stringify(daemonState)})) {
      process.stderr.write('failed to connect: daemon not running\\n');
      process.exit(1);
    }
    process.stdout.write('warning before json\\n');
    if (fs.existsSync(${JSON.stringify(join(dir, 'missing-socket'))})) {
      process.stdout.write('{"status":"running"}\\n');
      process.exit(0);
    }
    process.stdout.write(JSON.stringify({ status: 'running', apiVersion: 1, socketPath: ${JSON.stringify(socketPath)} }) + '\\n');
    process.exit(0);
  }
  if (args[2] === 'stop') {
    fs.rmSync(${JSON.stringify(daemonState)}, { force: true });
    process.exit(0);
  }
  if (args[2] === 'start') {
    fs.copyFileSync(${JSON.stringify(join(dir, 'config.toml'))}, ${JSON.stringify(join(dir, 'config-at-start'))});
    if (fs.existsSync(${JSON.stringify(join(dir, 'fail-start'))})) process.exit(1);
    fs.writeFileSync(${JSON.stringify(daemonState)}, String(process.pid));
    process.stdout.write('{"status":"started","pid":4242,"cliVersion":"0.162.1","appServerVersion":"0.162.1"}\\n');
    process.exit(0);
  }
  process.stderr.write('unexpected daemon command\\n');
  process.exit(2);
}
process.stderr.write('unexpected command\\n');
process.exit(2);
`);
  if (process.platform === 'win32') {
    await writeFile(binary, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  }
  await chmod(binary, 0o700);

  const provider = { id: 'probe', displayName: 'Probe', model: 'probe-model', env: { PROBE_API_KEY: 'must-not-be-serialized' }, codex: { providerId: 'probe', name: 'Probe', baseUrl: 'https://probe.example/v1', wireApi: 'responses' as const, apiKeyEnv: 'PROBE_API_KEY' } };
  const other = { ...provider, id: 'other', displayName: 'Other', model: 'other-model',
    codex: { ...provider.codex, providerId: 'other', name: 'Other', baseUrl: 'https://other.example/v1' } };
  return {
    dir,
    binary,
    other,
    otherAdapter: new CodexAdapter({ binary, profileStateDir: dir, codexHome: dir, appServerMode: 'daemon',
      startupProvider: async () => other }),
    frontendAdapter: (profile: string) => new CodexAdapter({
      binary, profileStateDir: dir, codexHome: dir, appServerMode: 'daemon', startupProvider: async () => provider,
      env: buildLarkChannelEnv({ profile, rootDir: dir, larkCliConfigDir: join(dir, 'profiles', profile, 'lark-cli') }),
    }),
    restartAdapter: (key: string) => new CodexAdapter({ binary, profileStateDir: dir, codexHome: dir, appServerMode: 'daemon', startupProvider: async () => ({ ...provider, env: { PROBE_API_KEY: key } }) }),
    adapter: new CodexAdapter({
      startupProvider: async () => provider,
      binary,
      profileStateDir: dir,
      codexHome: dir,
      appServerMode: 'daemon',
    }),
    runOptions(): AgentRunOptions {
      return {
        runId: 'daemon-run',
        cwd: dir,
        prompt: 'use daemon',
        model: 'probe-model',
        modelProvider: provider,
      };
    },
    async records(): Promise<Array<{ args: string[]; codexHome?: string }>> {
      return (await readFile(lifecycle, 'utf8')).trim().split('\n').map(line => JSON.parse(line));
    },
    requests,
  };
}

async function collect(events: AsyncIterable<AgentEvent>): Promise<AgentEvent[]> {
  const output: AgentEvent[] = [];
  for await (const event of events) output.push(event);
  return output;
}

describe('Codex persistent app-server mode', () => {
  it('defers replacement while an old adapter is preparing, including a failed preparation', async () => {
    const h = await harness();
    const current = new CodexAdapter({ binary: h.binary, profileStateDir: h.dir, codexHome: h.dir,
      appServerMode: 'daemon', startupProvider: async () => { throw new Error('transient provider failure'); } });
    const preparing = current.prepareRun(h.runOptions());
    const blocked = await current.replacementBlocker(h.otherAdapter, { providersChanged: true });
    await expect(preparing).rejects.toThrow('transient provider failure');
    expect(blocked).toContain('1 个任务');
    expect(await current.replacementBlocker(h.otherAdapter, { providersChanged: true })).toBeUndefined();
  });

  it('never sends an old prepared request through a replacement daemon', async () => {
    const h = await harness();
    const old = await h.adapter.prepareRun(h.runOptions());
    await h.otherAdapter.prepareRun({ ...h.runOptions(), modelProvider: h.other, model: h.other.model });
    let unexpected: AgentRun | undefined;
    try {
      expect(() => { unexpected = old.start(); }).toThrow(/daemon.*changed/i);
    } finally {
      if (unexpected) await collect(unexpected.events);
    }
    expect(h.requests).toHaveLength(0);
  });

  it('previews a second provider without publishing its configuration over a running daemon', async () => {
    const h = await harness();
    await h.adapter.prepareRun(h.runOptions());
    const original = await readFile(join(h.dir, 'config.toml'), 'utf8');
    await h.otherAdapter.modelProviderState();
    expect(await readFile(join(h.dir, 'config.toml'), 'utf8')).toBe(original);
  });

  it('serves the previous route while busy and activates the actual candidate once idle', async () => {
    const h = await harness();
    const active = (await h.adapter.prepareRun(h.runOptions())).start();
    const signature = () => readFile(join(h.dir, 'bridge-provider.sha256'), 'utf8');
    const original = await signature();
    const next = { ...h.runOptions(), modelProvider: h.other, model: h.other.model, reasoningEffort: 'high' as const,
      systemPrompt: 'next adapter' };
    const deferred = await h.otherAdapter.prepareRun(next);
    const events = await collect(deferred.start().events);
    await collect(active.events);
    const thread = h.requests.find(r => r.method === 'thread/start' && r.params.developerInstructions === 'next adapter');
    expect.soft(thread?.params).toMatchObject({ modelProvider: 'probe', model: 'probe-model' });
    expect.soft(deferred.provider).toEqual({ id: 'probe', requestedId: 'other' });
    expect.soft(deferred.modelSettings).toEqual({ model: 'probe-model', reasoningEffort: undefined });
    expect.soft(await h.otherAdapter.modelProviderState()).toMatchObject({ id: 'probe', model: 'probe-model' });
    expect(events).toContainEqual(expect.objectContaining({ type: 'status', code: 'provider-restart-required' }));
    expect(await signature()).toBe(original);
    expect(await readFile(join(h.dir, 'config.toml'), 'utf8')).toContain('model_provider = "probe"');

    const switched = await h.otherAdapter.prepareRun(next);
    await collect(switched.start().events);
    expect(switched.provider).toEqual({ id: 'other' });
    expect(await h.otherAdapter.modelProviderState()).toMatchObject({ id: 'other', model: 'other-model' });
    expect(h.requests.filter(r => r.method === 'thread/start').at(-1)?.params)
      .toMatchObject({ modelProvider: 'other', model: 'other-model' });
    expect(await signature()).toBe(createHash('sha256').update(JSON.stringify({
      native: h.other.codex, model: h.other.model, env: h.other.env,
    })).digest('hex'));
    expect.soft(await readFile(join(h.dir, 'config-at-start'), 'utf8')).toContain('model_provider = "other"');
    await h.adapter.prepareRun(h.runOptions());
    expect(await signature()).toBe(original);
    expect(await readFile(join(h.dir, 'config-at-start'), 'utf8')).toContain('model_provider = "probe"');
    expect((await h.records()).filter(r => r.args[2] === 'start')).toHaveLength(3);
  });

  it('restores the last configuration after a failed switch and retries the activation', async () => {
    const h = await harness();
    await h.adapter.prepareRun(h.runOptions());
    const original = await readFile(join(h.dir, 'config.toml'), 'utf8');
    const fail = join(h.dir, 'fail-start');
    await writeFile(fail, '');
    const next = { ...h.runOptions(), modelProvider: h.other, model: h.other.model };
    await expect(h.otherAdapter.prepareRun(next)).rejects.toThrow('failed to start');
    expect(await readFile(join(h.dir, 'config.toml'), 'utf8')).toBe(original);
    await rm(fail);
    await h.otherAdapter.prepareRun(next);
    expect(await readFile(join(h.dir, 'config-at-start'), 'utf8')).toContain('model_provider = "other"');
  });

  it('does not certify an unverified launch or let the old adapter adopt it', async () => {
    const h = await harness();
    await h.adapter.prepareRun(h.runOptions());
    const signature = join(h.dir, 'bridge-provider.sha256');
    const original = await readFile(signature, 'utf8');
    const marker = join(h.dir, 'missing-socket');
    await writeFile(marker, '');
    await expect(h.otherAdapter.prepareRun({ ...h.runOptions(), modelProvider: h.other, model: h.other.model }))
      .rejects.toThrow('no socket path');
    expect(await readFile(signature, 'utf8')).toBe(original);
    await rm(marker);
    await h.adapter.prepareRun(h.runOptions());
    expect(await readFile(join(h.dir, 'config-at-start'), 'utf8')).toContain('model_provider = "probe"');
    expect((await h.records()).filter(r => r.args[2] === 'start')).toHaveLength(3);
  });

  it('binds two Lark frontends independently when their threads share a daemon', async () => {
    const h = await harness();
    const a = h.frontendAdapter('frontend-a');
    const b = h.frontendAdapter('frontend-b');
    const preparedA = await a.prepareRun({ ...h.runOptions(), runId: 'a' });
    const preparedB = await b.prepareRun({ ...h.runOptions(), runId: 'b' });
    const results = await Promise.all([collect(preparedA.start().events), collect(preparedB.start().events)]);
    for (const events of results) expect(events).toContainEqual({ type: 'final_text', content: 'daemon result' });
    const bindings = h.requests.filter(request => request.method === 'thread/start')
      .map(request => request.params.config.shell_environment_policy.set);
    expect(bindings).toHaveLength(2);
    for (const profile of ['frontend-a', 'frontend-b']) {
      expect(bindings).toContainEqual({
        ...buildLarkChannelEnv({ profile, rootDir: h.dir, larkCliConfigDir: join(h.dir, 'profiles', profile, 'lark-cli') }),
        CODEX_HOME: h.dir,
      });
    }
    await collect((await a.prepareRun({ ...h.runOptions(), runId: 'resume-a', threadId: 'thread-1' })).start().events);
    expect(h.requests.find(request => request.method === 'thread/resume')?.params.config.shell_environment_policy.set.LARK_CHANNEL_PROFILE).toBe('frontend-a');
  });

  it('binds workflow credentials per thread and replaces them on resume without placing them in daemon arguments', async () => {
    const h = await harness();
    const first = { ...h.runOptions(), env: { AGENT_WORKFLOW_TOKEN: 'turn-one-token', AGENT_WORKFLOW_ENDPOINT: 'http://127.0.0.1:1234/workflow' } };
    const prepared = await h.adapter.prepareRun(first);
    const expectedFirstEnv = { ...first.env, CODEX_HOME: h.dir };
    first.env.AGENT_WORKFLOW_TOKEN = 'mutated-after-prepare';
    await collect(prepared.start().events);
    expect(() => prepared.start()).toThrow('already been started');
    const second = { ...h.runOptions(), runId: 'resume', threadId: 'thread-1', env: { AGENT_WORKFLOW_TOKEN: 'turn-two-token' } };
    await collect((await h.adapter.prepareRun(second)).start().events);
    expect(h.requests.find(request => request.method === 'thread/start')?.params.config.shell_environment_policy.set).toEqual(expectedFirstEnv);
    expect(h.requests.find(request => request.method === 'thread/resume')?.params.config.shell_environment_policy.set).toEqual({ ...second.env, CODEX_HOME: h.dir });
    expect(JSON.stringify(await h.records())).not.toContain('turn-one-token');
    expect(JSON.stringify(await h.records())).not.toContain('turn-two-token');
  });
  it('keeps the startup provider for a rejected switch and still completes the request', async () => {
    const h = await harness();
    const options = h.runOptions();
    options.modelProvider = { ...options.modelProvider!, id: 'other', displayName: 'Other', model: 'other-only-model', env: { OTHER_SECRET: 'do-not-load' } };
    options.model = 'other-only-model';
    const events = await collect((await h.adapter.prepareRun(options)).start().events);
    expect(events).toContainEqual({ type: 'final_text', content: 'daemon result' });
    expect(events).toContainEqual(expect.objectContaining({ type: 'status', code: 'provider-restart-required' }));
    expect(h.requests.find(r => r.method === 'thread/start')?.params).toMatchObject({ modelProvider: 'probe', model: 'probe-model' });
    expect(JSON.stringify(h.requests)).not.toContain('do-not-load');
    expect(await h.adapter.modelProviderState()).toMatchObject({ id: 'probe', displayName: 'Probe', fixedUntilRestart: true });
  });
  it('restarts its private daemon only when startup credentials change', async () => {
    const h = await harness();
    const active = (await h.adapter.prepareRun(h.runOptions())).start();
    const rotated = h.restartAdapter('rotated-private-key');
    const blocked = await h.adapter.replacementBlocker(rotated, { providersChanged: false });
    await collect(active.events);
    expect(blocked).toContain('1 个任务');
    await h.restartAdapter('must-not-be-serialized').prepareRun(h.runOptions());
    await rotated.prepareRun(h.runOptions());
    const records = await h.records();
    const commands = records.filter(record => record.args[1] === 'daemon');
    expect(commands.filter(record => record.args[2] === 'start')).toHaveLength(2);
    expect(commands.filter(record => record.args[2] === 'stop')).toHaveLength(1);
    expect(commands.every(record => record.codexHome === h.dir)).toBe(true);
    expect(JSON.stringify(records)).not.toContain('rotated-private-key');
  });
  it('starts the daemon once for concurrent preparation, then uses a per-run WebSocket connection', async () => {
    const h = await harness();
    const options = h.runOptions();

    const [prepared] = await Promise.all([h.adapter.prepareRun(options), h.adapter.prepareRun(options)]);
    await h.adapter.prepareRun(options);
    const run = prepared.start();
    const events = await collect(run.events);

    expect(events).toContainEqual({ type: 'final_text', content: 'daemon result' });
    expect(events).toContainEqual({ type: 'done', threadId: 'thread-1', terminationReason: 'normal' });
    expect(await run.waitForExit(1000)).toBe(true);

    const records = await h.records();
    const daemonCommands = records
      .map(record => record.args)
      .filter(args => args[0] === 'app-server' && args[1] === 'daemon');
    expect(daemonCommands.filter(args => args[2] === 'start')).toHaveLength(1);
    expect(daemonCommands.some(args => args[2] === 'stop')).toBe(false);

    expect(records.some(record => record.args[1] === 'proxy')).toBe(process.platform === 'win32');
    const threadStart = h.requests.find(request => request.method === 'thread/start');
    expect(threadStart?.params).toMatchObject({
      model: 'probe-model',
      modelProvider: 'probe',
      config: { shell_environment_policy: { inherit: 'all' } },
      approvalPolicy: 'never',
    });
    expect(JSON.stringify(threadStart?.params.config)).not.toContain('must-not-be-serialized');
    expect(JSON.stringify(threadStart?.params.config)).not.toContain('generate_memories');
    expect(records.filter(record => record.args[0] !== '--version').every(record => record.codexHome)).toBe(true);
    const config = await readFile(join(h.dir, 'config.toml'), 'utf8');
    expect(config).toContain('model_provider = \"probe\"');
    expect(config).not.toContain('must-not-be-serialized');
  });
});
