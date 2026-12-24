import type { LarkChannel, NormalizedMessage } from '@larksuite/channel';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';
import { CodexAdapter } from '../../../src/agent/codex/adapter';
import type { AgentRunOptions } from '../../../src/agent/types';
import { modelRunArguments } from '../../../src/agent/model-settings';
import { createWebPlugin } from '../../../src/channels/web/server';
import { startLarkChannel } from '../../../src/channels/lark/channel';
import * as sdk from '../../../src/channels/lark/sdk';
import type { Controls } from '../../../src/commands';
import { documentToRoot, parseDocument } from '../../../src/config/document';
import { createDefaultProfileConfig } from '../../../src/config/profile-schema';
import { runtimeProfileConfig } from '../../../src/config/profile-store';
import { ModelProviderRegistry } from '../../../src/model-provider/provider';
import { createConversationRuntime } from '../../../src/runtime/conversation';
import { ProfileExecutionController } from '../../../src/runtime/execution-controller';
import { resolveRunModelSettings } from '../../../src/runtime/model-settings';
import { SessionStore } from '../../../src/session/store';
import { WorkspaceStore } from '../../../src/workspace/store';
import { encodeFixture } from '../../helpers/config-fixture';
import { FakeAgentAdapter } from '../../helpers/fake-agent';
import { createFakeChannel } from '../../helpers/fake-channel';
import { createTmpProfile } from '../../helpers/tmp-profile';

const cleanups: Array<() => Promise<void>> = [];
afterEach(async () => {
  for (const close of cleanups.splice(0).reverse()) await close();
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
});

function expectPiRoute(options: AgentRunOptions, provider: string, model: string) {
  if (provider === 'native') {
    expect(options.modelProvider).toBeUndefined();
    expect(options.model).toBe(model);
  } else {
    expect(options.modelProvider).toMatchObject({ id: provider, pi: { baseUrl: `https://${provider}.example/v1`, model: { id: model } } });
    expect(options.model).toBe(`${options.modelProvider!.pi!.providerId}/${model}`);
  }
}

async function fixture(provider = 'a', names = ['a', 'b']) {
  const tmp = await createTmpProfile('routing-');
  cleanups.push(tmp.cleanup);
  vi.stubEnv('ROUTING_FIXTURE_KEY', 'fixture');
  const profile = createDefaultProfileConfig({
    agentKind: 'pi', pi: { binaryPath: 'pi', agentDir: tmp.profile },
    accounts: { app: { id: 'fixture', secret: 'fixture', tenant: 'feishu' } },
    permissions: { defaultAccess: 'full', maxAccess: 'full' },
    access: { allowedChats: ['chat'], admins: ['owner'] },
    preferences: { modelProvider: provider, model: 'base' },
  });
  profile.workspaces.default = tmp.workspace;
  const toml = encodeFixture({ schemaVersion: 2, activeProfile: 'test', preferences: {}, profiles: { test: profile },
    modelServices: Object.fromEntries(names.map(id => [id, { protocol: 'responses', baseUrl: `https://${id}.example/v1`,
      model: 'default-id', apiKey: { source: 'env', id: 'ROUTING_FIXTURE_KEY' } }])) });
  const configPath = join(tmp.root, 'config.toml');
  await writeFile(configPath, toml);
  const root = documentToRoot(parseDocument(toml));
  const config = root.profiles.test!;
  const controls: Controls = { profile: 'test', profileConfig: config, configPath, cfg: runtimeProfileConfig(root, 'test'),
    processId: 'test', botOwnerId: 'owner', ownerRefreshState: 'ok', async refreshOwner() {}, async restart() {}, async exit() {} };
  const providers = new ModelProviderRegistry(root.modelServices);
  const agent = new FakeAgentAdapter({ id: 'pi', events: [{ type: 'final_text', content: 'ok' }, { type: 'done', terminationReason: 'normal' }] });
  const prepare = vi.spyOn(agent, 'prepareRun');
  const execution = new ProfileExecutionController({ profileConfig: config, appPaths: { profileDir: tmp.profile },
    modelProviders: providers, hostAdapters: { pi: () => agent } });
  return { tmp, config, controls, providers, agent, prepare, execution };
}

it('maps TOML run.provider into run arguments only for the profile engine', async () => {
  const { controls, providers } = await fixture();
  const settings = await resolveRunModelSettings(controls, 'chat');
  expect(settings).toMatchObject({ provider: 'a', providerSource: 'profile' });
  expect(await providers.resolveRun('pi', modelRunArguments(settings))).toMatchObject({ id: 'a' });
  expect(await resolveRunModelSettings(controls, 'chat', undefined, 'dsh')).toMatchObject({ providerSource: 'cli' });
});

async function lark(provider?: string, names?: string[]) {
  const h = await fixture(provider, names);
  const { controls, execution, tmp } = h;
  controls.cfg.channels = { lark: { message_debounce_ms: 0, progress: 'off', reply_mode: 'text' } };
  const handlers: { message?: (msg: NormalizedMessage) => Promise<void> } = {};
  const channel = Object.assign(createFakeChannel(), {
    on(next: typeof handlers) { Object.assign(handlers, next); }, async connect() {}, async disconnect() {},
    async getAppInfo() { return { ownerId: 'owner' }; }, async getChatMode() { return 'group'; }, async listChats() { return []; },
    async addReaction() { return 'reaction'; }, async removeReaction() {},
    botIdentity: { openId: 'bot', name: 'Test' }, getConnectionStatus() { return { state: 'connected' }; },
  });
  Object.assign(channel.rawClient.im.v1.message, { async list() { return { data: { items: [] } }; } });
  vi.spyOn(sdk, 'createProfileChannel').mockReturnValue(channel as unknown as LarkChannel);
  const bridge = await startLarkChannel({ controls, execution, cfg: controls.cfg,
    sessions: new SessionStore(join(tmp.profile, 'sessions.json')), workspaces: new WorkspaceStore(join(tmp.profile, 'workspaces.json')),
    appPaths: { mediaDir: join(tmp.profile, 'media'), secretsFile: join(tmp.profile, 'secrets.json'), keystoreSaltFile: join(tmp.profile, 'salt') } });
  cleanups.push(() => bridge.disconnect());
  const message = (content: string) => handlers.message!({ chatId: 'chat', threadId: 'topic', messageId: content,
    senderId: 'owner', chatType: 'group', content, createTime: Date.now(), rawContentType: 'text', resources: [], mentions: [],
    mentionedBot: true, mentionAll: false } as NormalizedMessage);
  return { ...h, message, channel };
}

it('shows the default provider and routes a Lark model prefix to the selected Pi binding', async () => {
  const h = await lark();
  await h.message('/effort high');
  expect.soft(JSON.stringify(h.channel.sent)).toContain('Provider：`a`');
  await h.message('/model b/next');
  await h.message('run');
  await vi.waitFor(() => expect(h.prepare).toHaveBeenCalledTimes(1));
  expectPiRoute(h.prepare.mock.calls[0]![0], 'b', 'next');
});

it.each(['b', 'native'])('passes the Lark profile provider %s to an ordinary run', async provider => {
  const h = await lark(provider, provider === 'native' ? ['a'] : ['a', 'b']);
  await h.message('run');
  await vi.waitFor(() => expect(h.prepare).toHaveBeenCalledTimes(1));
  expectPiRoute(h.prepare.mock.calls[0]![0], provider, 'base');
});

it.each(['b', 'native'])('submits a conversation with the selected provider %s', async provider => {
  const h = await fixture('a', provider === 'native' ? ['a'] : ['a', 'b']);
  const runtime = await createConversationRuntime({ execution: h.execution, config: h.config, channelId: 'web',
    namespace: 'test', stateDir: h.tmp.profile, modelChoice: { providers: h.providers }, authorize: async () => true });
  cleanups.push(() => runtime.close());
  const identity = { actorId: 'owner', conversationId: 'topic' };
  await runtime.setModelSettings(identity, { model: 'next', provider });
  const result = await runtime.start({ ...identity, prompt: 'run' }, {
    id: 'test', async render({ events }) { for await (const _event of events) { /* drain */ } },
  });
  if (!result.ok) throw new Error(result.rejectReason.code);
  await result.done;
  expect(h.prepare).toHaveBeenCalledTimes(1);
  expectPiRoute(h.prepare.mock.calls[0]![0], provider, 'next');
});

it.each(['a/custom', 'b/custom'])('does not reinterpret a stored Pi model ID %s as a service selection', async model => {
  const h = await fixture();
  const runtime = await createConversationRuntime({ execution: h.execution, config: h.config, channelId: 'web',
    namespace: 'test', stateDir: h.tmp.profile, modelChoice: { providers: h.providers }, authorize: async () => true });
  cleanups.push(() => runtime.close());
  const identity = { actorId: 'owner', conversationId: 'topic' };
  await expect(runtime.setModelSettings(identity, { provider: 'b', model: 'a/custom' })).rejects.toThrow('不一致');
  expect(await runtime.setModelSettings(identity, { model: `b/${model}` })).toMatchObject({ provider: 'b', model });
  const result = await runtime.start({ ...identity, prompt: 'run' }, {
    id: 'test', async render({ events }) { for await (const _event of events) { /* drain */ } },
  });
  if (!result.ok) throw new Error(result.rejectReason.code);
  await result.done;
  expectPiRoute(h.prepare.mock.calls[0]![0], 'b', model);
});

it.each(['a/custom', 'b/custom'])('copies the complete saved Pi ID %s into a new Web conversation', async model => {
  const h = await fixture();
  const web = await createWebPlugin({ execution: h.execution, config: h.config, namespace: 'test', stateDir: h.tmp.profile,
    modelChoice: { providers: h.providers } }).connect();
  cleanups.push(() => web.close());
  const url = new URL(web.url);
  const headers = { 'x-ui-token': new URLSearchParams(url.hash.slice(1)).get('token')! };
  const post = (path: string, body: object) => fetch(url.origin + path, { method: 'POST', headers, body: JSON.stringify(body) });
  expect((await post('/api/model', { conversationId: 'first', model: 'a/custom', provider: 'b' })).status).toBe(400);
  const selected = await post('/api/model', { conversationId: 'first', model: `b/${model}` });
  expect(await selected.json()).toMatchObject({ overrides: { model, provider: 'b' } });
  expect((await post('/api/send', { conversationId: 'second', text: 'run' })).status).toBe(200);
  await vi.waitFor(() => expect(h.prepare).toHaveBeenCalledTimes(1));
  expectPiRoute(h.prepare.mock.calls[0]![0], 'b', model);
});

it('keeps Codex on the launch provider when a saved conversation requests another service', async () => {
  const { execution, providers, tmp } = await fixture();
  const adapter = new CodexAdapter({
    binary: join(tmp.root, 'codex'), profileStateDir: tmp.profile, codexHome: join(tmp.root, 'codex-home'),
    startupProvider: () => providers.resolveStartup('codex', 'startup-model', 'a'),
  });
  vi.spyOn(adapter, 'checkAvailability').mockResolvedValue({ ok: true });
  const nested = await execution.resolveModelProvider('codex', 'a/custom', 'b');
  expect(nested).toMatchObject({ id: 'b', model: 'a/custom', env: {} });
  const requested = await execution.resolveModelProvider('codex', 'other-model', 'b');
  expect(requested?.id).toBe('b');
  expect(requested?.env).toEqual({});
  const prepared = await adapter.prepareRun({
    runId: 'codex-route', cwd: tmp.workspace, prompt: 'run', model: 'other-model', modelProvider: requested,
  });
  expect(prepared.provider).toEqual({ id: 'a', requestedId: 'b' });
  expect(prepared.modelSettings.model).toBe('startup-model');
  expect(await adapter.modelProviderState()).toMatchObject({ id: 'a', fixedUntilRestart: true });
});
