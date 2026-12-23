import { buildLarkChannelEnv } from '../../src/agent/lark-channel-env';
import { buildBridgeSystemPrompt } from '../../src/channels/lark/system-prompt';
import { chmod, mkdir, mkdtemp, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { CodexAdapter, type CodexAdapterOptions } from '../../src/agent/codex/adapter';
import type { AgentEvent, AgentRun } from '../../src/agent/types';
import { createDefaultProfileConfig } from '../../src/config/profile-schema';
import { createConversationRuntime } from '../../src/runtime/conversation';
import { ProfileExecutionController } from '../../src/runtime/execution-controller';
import { ModelProviderRegistry } from '../../src/model-provider/provider';

const dirs: string[] = [];
afterEach(async () => {
  delete process.env.CODEX_PROVIDER_TEST_KEY;
  await Promise.all(dirs.splice(0).map(dir => rm(dir, { recursive: true, force: true })));
});

async function harness(mode = 'normal', options: Partial<CodexAdapterOptions> = {}) {
  const dir = await realpath(await mkdtemp(join(tmpdir(), 'codex-adapter-')));
  dirs.push(dir);
  const binary = join(dir, 'codex');
  const record = join(dir, 'process.json');
  const requestsFile = join(dir, 'requests.jsonl');
  await writeFile(binary, `#!/usr/bin/env node
if (process.argv[2] === '--version') { console.log('codex 0.166.0'); process.exit(0); }
const fs = require('node:fs');
const rl = require('node:readline').createInterface({ input: process.stdin });
fs.writeFileSync(${JSON.stringify(record)}, JSON.stringify({argv:process.argv.slice(2),cwd:process.cwd(),env:Object.fromEntries(
 ['CODEX_HOME','LARK_CHANNEL','LARK_CHANNEL_PROFILE','LARK_CHANNEL_HOME','LARK_CHANNEL_CONFIG','LARKSUITE_CLI_CONFIG_DIR'].map(k=>[k,process.env[k]])),
 providerEnv:Object.entries(process.env).filter(([key])=>key.startsWith('LARK_MODEL_PROVIDER_'))}));
const send = value => process.stdout.write(JSON.stringify(value)+'\\n');
const notify = (method,params) => send({method,params});
rl.on('line', line => {
 const m=JSON.parse(line); fs.appendFileSync(${JSON.stringify(requestsFile)}, line+'\\n');
 if(m.method==='initialize') send({id:m.id,result:{}});
 if(['thread/start','thread/resume','thread/fork'].includes(m.method)) send({id:m.id,result:{thread:{id:'thread-1'}}});
 if(m.method==='turn/start') {
  send({id:m.id,result:{turn:{id:'turn-1'}}});
  notify('turn/started',{threadId:'thread-1',turn:{id:'turn-1'}});
  if(${JSON.stringify(mode)}==='hold') return;
  notify('item/completed',{threadId:'thread-1',turnId:'turn-1',item:{type:'agentMessage',id:'answer',text:'hello user'}});
  if(${JSON.stringify(mode)}==='fail') {console.error('boom'); process.exit(42);}
  notify('turn/completed',{threadId:'thread-1',turn:{id:'turn-1',status:'completed'}});
 }
 if(m.method==='turn/interrupt') {
  send({id:m.id,result:{}});
  notify('turn/completed',{threadId:'thread-1',turn:{id:'turn-1',status:'interrupted'}});
 }
});
rl.on('close',()=>process.exit(0));
`);
  await chmod(binary, 0o700);
  return {
    dir,
    adapter: new CodexAdapter({ binary, profileStateDir: dir, ...options }),
    record: async () => JSON.parse(await readFile(record, 'utf8')),
    requests: async (): Promise<Array<{ method: string; params: any }>> => (await readFile(requestsFile, 'utf8')).trim().split('\n').map(line => JSON.parse(line)),
  };
}
async function collect(run: AgentRun) {
  const events: AgentEvent[] = [];
  for await (const event of run.events) events.push(event);
  expect(await run.waitForExit(2000)).toBe(true);
  return events;
}

describe('CodexAdapter app-server process contract', () => {
  it('starts a duplex run and sends the identity-aware prompt through RPC', async () => {
    const h = await harness('normal', { systemPrompt: buildBridgeSystemPrompt, env: buildLarkChannelEnv() });
    h.adapter.setBotIdentity({ openId: 'ou_test_bot', name: 'Test Bridge' });
    const run = (await h.adapter.prepareRun({ runId: 'fresh', cwd: h.dir, prompt: 'hello from lark', sandbox: 'read-only' })).start();
    expect(run.capabilities).toEqual({ finalAnswer: 'separate-event', input: 'active-turn' });
    expect(await collect(run)).toEqual([
      { type: 'system', threadId: 'thread-1' },
      { type: 'final_text', content: 'hello user' },
      { type: 'done', threadId: 'thread-1', terminationReason: 'normal' },
    ]);
    expect(await run.waitForExit(1000)).toBe(true);
    const record = await h.record();
    expect(record.cwd).toBe(h.dir);
    expect(record.argv).toEqual([
      'app-server', '--listen', 'stdio://',
      '-c', 'approval_policy="never"',
      '-c', 'shell_environment_policy.inherit="all"',
      '-c', 'memories.generate_memories=false',
    ]);
    expect(record.env.LARK_CHANNEL).toBe('1');
    const requests = await h.requests();
    expect(requests.find(r => r.method === 'initialize')?.params.clientInfo).toMatchObject({
      name: 'lark_channel_bridge',
      title: 'Lark Channel Bridge',
    });
    const thread = requests.find(r => r.method === 'thread/start')?.params;
    expect(thread).toMatchObject({
      cwd: h.dir,
      sandbox: 'read-only',
      approvalPolicy: 'never',
      threadSource: 'appServer',
      serviceName: 'lark-channel-bridge',
    });
    expect(thread?.developerInstructions).toContain('ou_test_bot');
    expect(thread?.developerInstructions).toContain('lark-channel-bridge 运行约定');
    const prompt = requests.find(r => r.method === 'turn/start')?.params.input[0].text;
    expect(prompt).toBe('hello from lark');
  });

  it.each([undefined, 'parent'])('forwards model, effort and images with thread=%s', async threadId => {
    const h = await harness();
    await collect((await h.adapter.prepareRun({ runId: 'image', cwd: h.dir, prompt: 'image', threadId,
      images: [join(h.dir, 'image.png')], model: 'private/model-v9', reasoningEffort: 'max' })).start());
    const requests = await h.requests();
    expect(requests.find(r => r.method === (threadId ? 'thread/resume' : 'thread/start'))?.params).toMatchObject({
      model: 'private/model-v9', sandbox: 'danger-full-access', ...(threadId ? { threadId, excludeTurns: true } : {}),
    });
    expect(requests.find(r => r.method === 'turn/start')?.params).toMatchObject({
      effort: 'max', input: [{ type: 'text', text: 'image', text_elements: [] }, { type: 'localImage', path: join(h.dir, 'image.png') }],
    });
  });

  it('forks side questions ephemerally with inherited goals disabled', async () => {
    const h = await harness();
    await collect((await h.adapter.prepareRun({ runId: 'side', cwd: h.dir, prompt: 'side question', threadId: 'parent', forkSession: true })).start());
    expect((await h.record()).argv).toContain('features.goals=false');
    const requests = await h.requests();
    expect(requests.find(r => r.method === 'thread/fork')?.params).toMatchObject({
      threadId: 'parent',
      ephemeral: true,
      threadSource: 'appServer',
    });
    expect(requests.some(r => r.method === 'thread/resume')).toBe(false);
  });

  it('uses native routing for a private home after removing the managed provider', async () => {
    const h = await harness();
    const home = join(h.dir, 'codex-home');
    await mkdir(home);
    const config = join(home, 'config.toml');
    await writeFile(config, 'model_provider="old"\nmodel="old-model"\n[model_providers.old]\nenv_key="LARK_MODEL_PROVIDER_KEY_OLD"\n');
    const prepared = await h.adapter.prepareRun({ runId: 'native', cwd: h.dir, prompt: 'hi' });
    await collect(prepared.start());
    expect(await readFile(config, 'utf8')).not.toContain('old');
    expect(prepared.provider?.id).toBe('openai');
    expect(await h.adapter.modelProviderState()).toMatchObject({ id: 'openai', model: undefined });
    const thread = (await h.requests()).find(r => r.method === 'thread/start')?.params;
    expect(thread.modelProvider).toBe('openai');
    expect(thread.model).toBeUndefined();
  });

  it('applies a Responses provider through app-server config and environment auth', async () => {
    process.env.CODEX_PROVIDER_TEST_KEY = 'private-provider-key';
    const provider = await new ModelProviderRegistry({
      deepseek: {
        protocol: 'responses',
        baseUrl: 'https://gateway.example/v1',
        model: 'deepseek-flash',
        apiKey: { source: 'env', id: 'CODEX_PROVIDER_TEST_KEY' },
      },
    }).resolve('codex', 'deepseek/deepseek-v4-pro');
    const h = await harness('normal', { startupProvider: async () => provider });
    const options = {
      runId: 'provider',
      cwd: h.dir,
      prompt: 'provider',
      model: provider!.model,
      modelProvider: provider,
    };
    await collect((await h.adapter.prepareRun(options)).start());

    const record = await h.record();
    const argv = record.argv.join(' ');
    expect(argv).toContain('model_provider="deepseek"');
    expect(argv).toContain('https://gateway.example/v1');
    expect(argv).toContain('wire_api="responses"');
    expect(argv).not.toContain('private-provider-key');
    if (!provider?.codex) throw new Error('expected API-key provider');
    expect(record.providerEnv).toContainEqual([
      provider.codex.apiKeyEnv,
      'private-provider-key',
    ]);
    expect((await h.requests()).find(r => r.method === 'thread/start')?.params.model).toBe('deepseek-v4-pro');
  });

  it('keeps the launch provider and completes the stdio request after a rejected provider switch', async () => {
    process.env.CODEX_PROVIDER_TEST_KEY = 'fixture';
    const service = { protocol: 'responses' as const, baseUrl: 'https://gateway.example/v1', model: 'startup-model',
      apiKey: { source: 'env' as const, id: 'CODEX_PROVIDER_TEST_KEY' } };
    const registry = new ModelProviderRegistry({ first: service, second: { ...service, baseUrl: 'https://other.example/v1' } });
    const h = await harness('normal', { startupProvider: () => registry.resolveStartup('codex', 'startup-model', 'first') });
    const requested = await registry.resolveRun('codex', { provider: 'second', model: 'new-model' }, false);
    const prepared = await h.adapter.prepareRun({
      runId: 'pinned', cwd: h.dir, prompt: 'hello', model: 'new-model', modelProvider: requested,
    });
    expect(prepared.provider).toEqual({ id: 'first', requestedId: 'second' });
    const events = await collect(prepared.start());
    expect(events).toContainEqual(expect.objectContaining({ type: 'status', code: 'provider-restart-required' }));
    expect(events).toContainEqual({ type: 'final_text', content: 'hello user' });
    expect(events.at(-1)).toMatchObject({ type: 'done', terminationReason: 'normal' });
    expect((await h.requests()).find(r => r.method === 'thread/start')?.params)
      .toMatchObject({ modelProvider: 'first', model: 'startup-model' });
    expect((await h.record()).argv.join(' ')).not.toContain('https://other.example');
  });

  it.each(['deleted', 'incompatible', 'native', 'no-model', 'same', 'model-only'])(
    'keeps a restarted conversation on the launch service with a %s override', async choice => {
      process.env.CODEX_PROVIDER_TEST_KEY = 'fixture';
      const service = { protocol: 'responses' as const, baseUrl: 'https://first.example/v1', model: 'startup',
        apiKey: { source: 'env' as const, id: 'CODEX_PROVIDER_TEST_KEY' } };
      const second = { ...service, baseUrl: 'https://second.example/v1', apiKey: { source: 'env' as const, id: 'UNSET_OLD_KEY' } };
      const h = await harness();
      const config = createDefaultProfileConfig({
        agentKind: 'codex',
        codex: { binaryPath: join(h.dir, 'codex'), codexHome: join(h.dir, 'home'), provider: 'first', appServerMode: 'per-run' },
        accounts: { app: { id: 'fixture', tenant: 'feishu', secret: 'fixture' } },
        permissions: { defaultAccess: 'full', maxAccess: 'full' },
      });
      config.workspaces.default = h.dir;
      const open = (providers: ModelProviderRegistry) => createConversationRuntime({
        execution: new ProfileExecutionController({ profileConfig: config, appPaths: { profileDir: h.dir }, modelProviders: providers }),
        config, channelId: 'web', namespace: 'test', stateDir: h.dir, modelChoice: { providers }, authorize: async () => true,
      });
      const identity = { actorId: 'owner', conversationId: 'topic' };
      const before = await open(new ModelProviderRegistry({ first: service, second }));
      const provider = choice === 'native' ? 'native' : choice === 'same' ? 'first' : 'second';
      try {
        await before.setModelSettings(identity, { model: choice === 'no-model' ? null : 'custom',
          ...(choice === 'model-only' ? {} : { provider }) });
      } finally { await before.close(); }
      const after = await open(new ModelProviderRegistry({ first: service,
        ...(choice === 'deleted' ? {} : { second: choice === 'incompatible' ? { ...second, protocol: 'gemini' } : second }) }));
      const seen: AgentEvent[] = [];
      try {
        const result = await after.start({ ...identity, prompt: 'hello' }, {
          id: 'test', async render({ events }) { for await (const event of events) seen.push(event); },
        });
        if (!result.ok) throw new Error(result.rejectReason.code);
        await result.done;
      } finally { await after.close(); }
      const changed = choice !== 'same' && choice !== 'model-only';
      expect((await h.requests()).find(r => r.method === 'thread/start')?.params)
        .toMatchObject({ modelProvider: 'first', model: changed ? 'startup' : 'custom' });
      expect(seen.some(e => e.type === 'status' && e.code === 'provider-restart-required')).toBe(changed);
      expect(seen).toContainEqual(expect.objectContaining({ type: 'final_text', content: 'hello user' }));
    },
  );

  it.each(['inherited', 'isolated', 'explicit'] as const)('preserves %s Codex home selection and profile environment', async home => {
    const h = await harness('normal', {
      env: { ...buildLarkChannelEnv({ profile: 'codex-test', rootDir: '/bridge-root', configPath: '/bridge-root/config.toml',
        larkCliConfigDir: '/bridge-root/lark-cli', larkCliSourceConfigFile: '/bridge-root/source/config.json' }), CODEX_HOME: '/outer/codex-home' },
      inheritCodexHome: home === 'inherited',
      ...(home === 'explicit' ? { codexHome: '/selected/codex-home' } : {}),
    });
    await collect((await h.adapter.prepareRun({ runId: 'env', cwd: h.dir, prompt: 'home' })).start());
    expect((await h.record()).env).toMatchObject({
      CODEX_HOME: home === 'inherited' ? '/outer/codex-home' : home === 'isolated' ? join(h.dir, 'codex-home') : '/selected/codex-home',
      LARK_CHANNEL: '1', LARK_CHANNEL_PROFILE: 'codex-test', LARK_CHANNEL_HOME: '/bridge-root',
      LARK_CHANNEL_CONFIG: '/bridge-root/source/config.json', LARKSUITE_CLI_CONFIG_DIR: '/bridge-root/lark-cli',
    });
  });

  it('defaults to an independent Codex home when it is absent from the environment', async () => {
    const h = await harness('normal', { env: { CODEX_HOME: undefined } });
    await collect((await h.adapter.prepareRun({ runId: 'home', cwd: h.dir, prompt: 'home' })).start());
    expect((await h.record()).env.CODEX_HOME).toBe(join(h.dir, 'codex-home'));
  });

  it('uses per-run host instructions without adding Lark instructions', async () => {
    const h = await harness('normal', { systemPrompt: buildBridgeSystemPrompt });
    await collect((await h.adapter.prepareRun({ runId: 'web', cwd: h.dir, prompt: 'hello', systemPrompt: 'Web instructions' })).start());
    const requests = await h.requests();
    expect(requests.find(r => r.method === 'thread/start')?.params.developerInstructions)
      .toBe('Web instructions');
    expect(requests.find(r => r.method === 'turn/start')?.params.input[0].text).toBe('hello');
  });

  it('reports stderr and never promotes an incomplete answer on process failure', async () => {
    const h = await harness('fail');
    const events = await collect((await h.adapter.prepareRun({ runId: 'fail', cwd: h.dir, prompt: 'fail' })).start());
    expect(events).toContainEqual(expect.objectContaining({ type: 'error', failureKind: 'runtime', message: expect.stringContaining('boom') }));
    expect(events.some(e => e.type === 'final_text' || e.type === 'done')).toBe(false);
  });

  it('interrupts a running turn and waits for process exit', async () => {
    const h = await harness('hold');
    const run = (await h.adapter.prepareRun({ runId: 'stop', cwd: h.dir, prompt: 'hold', stopGraceMs: 100 })).start();
    const events = collect(run);
    for (let i = 0; i < 100; i++) {
      if ((await h.requests().catch(() => [])).some(r => r.method === 'turn/start')) break;
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    await run.stop();
    expect(await events).toContainEqual(expect.objectContaining({ type: 'done', terminationReason: 'interrupted' }));
    expect(await run.waitForExit(1000)).toBe(true);
  });

  it('passes 1M window config without [1m] suffix in oauth mode, and appends [1m] in api_key mode', async () => {
    const oauthH = await harness('normal', { authMode: 'oauth', inheritCodexHome: false });
    await collect((await oauthH.adapter.prepareRun({
      runId: 'codex-oauth-1m',
      cwd: oauthH.dir,
      prompt: 'long ctx',
      model: 'gpt-6.1-sol',
      context1m: true,
    })).start());
    const oauthRecord = await oauthH.record();
    expect(oauthRecord.argv).toEqual(expect.arrayContaining([
      '-c', 'model_context_window=1000000',
      '-c', 'model_auto_compact_token_limit=900000',
    ]));
    const oauthThread = (await oauthH.requests()).find(r => r.method === 'thread/start')?.params;
    expect(oauthThread.model).toBe('gpt-6.1-sol');
    expect(oauthThread.config).toMatchObject({
      model_context_window: 1_000_000,
      model_auto_compact_token_limit: 900_000,
    });

    const apiH = await harness('normal', { authMode: 'api_key', apiKey: 'sk-test' });
    await collect((await apiH.adapter.prepareRun({
      runId: 'codex-api-1m',
      cwd: apiH.dir,
      prompt: 'long ctx',
      model: 'gpt-6.1-sol',
      context1m: true,
    })).start());
    const apiRecord = await apiH.record();
    expect(apiRecord.argv).toEqual(expect.arrayContaining([
      '-c', 'model_context_window=1000000',
      '-c', 'model_auto_compact_token_limit=900000',
    ]));
    const apiThread = (await apiH.requests()).find(r => r.method === 'thread/start')?.params;
    expect(apiThread.model).toBe('gpt-6.1-sol[1m]');

    const stripH = await harness('normal', { authMode: 'api_key', apiKey: 'sk-test' });
    await collect((await stripH.adapter.prepareRun({
      runId: 'codex-api-off',
      cwd: stripH.dir,
      prompt: 'normal ctx',
      model: 'gpt-6.1-sol[1m]',
      context1m: false,
    })).start());
    const stripThread = (await stripH.requests()).find(r => r.method === 'thread/start')?.params;
    expect(stripThread.model).toBe('gpt-6.1-sol');
  });
});
