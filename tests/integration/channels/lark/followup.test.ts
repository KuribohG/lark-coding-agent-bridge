import { preparedRun } from '../../../../src/agent/prepared-run';
import type { CardActionEvent, NormalizedMessage } from '@larksuite/channel';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type {
  AgentAdapter, AgentEvent, AgentExecutionCapabilities, AgentInput, AgentInputReceipt, AgentRunOptions,
} from '../../../../src/agent/types';
import type { Controls } from '../../../../src/commands';
import { createDefaultProfileConfig, type RootConfig } from '../../../../src/config/profile-schema';
import { runtimeProfileConfig } from '../../../../src/config/profile-store';
import * as atomic from '../../../../src/platform/atomic-write';
import { SessionStore } from '../../../../src/session/store';
import { SessionCatalog } from '../../../../src/session/catalog';
import { WorkspaceStore } from '../../../../src/workspace/store';
import { callWorkflow } from '@kuribohg/agent-workflows';
import { CommandRegistry } from '../../../../src/commands';
import { createWorkflowsPlugin } from '../../../../src/plugins/workflows/plugin';
import { createFakeChannel } from '../../../helpers/fake-channel';
import { createTmpProfile } from '../../../helpers/tmp-profile';

const sdk = vi.hoisted(() => ({ channel: undefined as unknown }));
vi.mock('@larksuite/channel', async (original) => ({
  ...await original<typeof import('@larksuite/channel')>(), createLarkChannel: () => sdk.channel,
}));
import { startChannel } from '../../../../src/channels/lark';
import { FixedExecutionController } from '../../../helpers/fixed-execution';

// Run preparation includes the real debounce timer and profile I/O on the Windows runner.
const runWait = { timeout: process.platform === 'win32' ? 10_000 : 2_500 };
const cleanup: Array<() => Promise<void>> = [];
afterEach(async () => {
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
  for (const fn of cleanup.splice(0).reverse()) await fn();
});

it.each(['slow', 'failed'])('withholds the success reply for a %s follow-up journal write', async mode => {
  const h = await harness();
  await h.message('original task');
  await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
  const write = atomic.writeFileAtomic;
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let journalPath = '';
  vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
    if (path.endsWith('interrupted-turns.json')
      && JSON.parse(String(data)).turns[0]?.messages.some((msg: NormalizedMessage) => msg.messageId === 'supplement')) {
      journalPath = path;
      await gate;
      if (mode === 'failed') throw new Error('disk full');
    }
    await write(path, data, options);
  });
  const receipt = h.message('more context', { messageId: 'supplement' });
  try {
    await vi.waitFor(() => expect(journalPath).toBeTruthy(), runWait);
    expect(JSON.stringify(h.channel.sent)).not.toContain('已送入当前任务');
  } finally {
    release();
    await receipt;
  }
  expect(h.agent.supplements).toHaveLength(1);
  const saved = JSON.parse(await readFile(journalPath, 'utf8')).turns[0].messages.map((msg: NormalizedMessage) => msg.messageId);
  if (mode === 'slow') {
    expect(saved).toContain('supplement');
    expect(JSON.stringify(h.channel.sent)).toContain('已送入当前任务');
  } else {
    expect(saved).not.toContain('supplement');
    expect(JSON.stringify(h.channel.sent)).not.toContain('已送入当前任务');
    expect(JSON.stringify(h.channel.sent)).toContain('恢复记录');
  }
  await h.message('/stop');
});

describe.each(['codex', 'claude'] as const)('in-flight %s IM delivery', agentKind => {
  it('silently merges messages in the debounce window into the same run', async () => {
    const h = await harness(agentKind);
    await h.message('original task', { messageId: 'original' });
    await h.message('additional context', { messageId: 'supplement' });
    expect(h.agent.options).toHaveLength(0);
    expect(h.channel.sent).toHaveLength(0);
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
    expect(h.agent.options[0]!.prompt).toContain('original task');
    expect(h.agent.options[0]!.prompt).toContain('additional context');
    expect(h.agent.supplements).toHaveLength(0);
    await h.message('/stop');
  });
  it('acknowledges input queued behind a batch that is still being prepared', async () => {
    const h = await harness(agentKind);
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const prepare = vi.spyOn(h.agent, 'prepareRun').mockImplementationOnce(async opts => { await gate; return preparedRun({}, () => h.agent.run(opts)); });
    try {
      await h.message('original task', { messageId: 'original' });
      await vi.waitFor(() => expect(prepare).toHaveBeenCalled(), runWait);
      await h.message('queued context', { messageId: 'supplement' });
      expect(h.agent.options).toHaveLength(0);
      expect(h.channel.sent.at(-1)).toMatchObject({
        content: { markdown: '已排队，将在当前任务结束后处理；/stop 会同时取消排队消息。' },
        options: { replyTo: 'supplement', replyInThread: true },
      });
      release();
      await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
      expect(h.agent.options[0]!.prompt).not.toContain('queued context');
      h.agent.finish(0);
      await vi.waitFor(() => expect(h.agent.options).toHaveLength(2), runWait);
      expect(h.agent.options[1]!.prompt).toContain('queued context');
      expect(h.agent.supplements).toHaveLength(0);
      await h.message('/stop');
    } finally {
      release();
    }
  });
  it('delivers ordinary text to the existing turn with scoped acknowledgement', async () => {
    const h = await harness(agentKind);
    await h.message('original task');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
    await h.message('focus on hg02', { messageId: 'supplement' });
    expect(h.agent.options).toHaveLength(1);
    expect(h.agent.stops).toHaveLength(0);
    expect(h.agent.supplements).toHaveLength(1);
    expect(h.agent.supplements[0]).toContain('focus on hg02');
    expect(h.agent.supplements[0]).toContain('补充消息');
    expect(h.channel.sent.at(-1)).toMatchObject({ content: { markdown: '已送入当前任务，等待模型处理。' }, options: { replyTo: 'supplement', replyInThread: true } });
    await h.message('/stop');
    expect(h.agent.stops.length).toBeGreaterThan(0);
  });
  it('steers an image supplement into the active turn and keeps files queued', async () => {
    const h = await harness(agentKind);
    await h.message('original task');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
    await h.message('看看这张图', {
      messageId: 'image-supplement',
      resources: [{ type: 'image', fileKey: 'img-1' }] as never,
    });
    await vi.waitFor(() => expect(h.agent.inputs).toHaveLength(1), { timeout: 2500 });
    expect(h.agent.options).toHaveLength(1);
    const input = h.agent.inputs[0]!;
    expect(input.text).toContain('看看这张图');
    expect(input.images).toHaveLength(1);
    // The prompt lists the path inside a JSON block, where a Windows path is escaped.
    expect(input.text).toContain(JSON.stringify(input.images![0]!).slice(1, -1));
    expect(h.channel.sent.at(-1)).toMatchObject({
      content: { markdown: '已送入当前任务，等待模型处理。' },
      options: { replyTo: 'image-supplement', replyInThread: true },
    });
    await h.message('文件补充', {
      messageId: 'file-supplement',
      resources: [{ type: 'file', fileKey: 'file-1' }] as never,
    });
    expect(JSON.stringify(h.channel.sent.at(-1))).toContain('已排队');
    expect(h.agent.inputs).toHaveLength(1);
    await h.message('/stop');
  });
  it('keeps authorization and mention gates ahead of in-flight delivery', async () => {
    const h = await harness(agentKind);
    await h.message('original');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
    h.controls.profileConfig.access.allowedChats = [];
    await h.message('untrusted', { senderId: 'outsider' });
    await h.message('unmentioned', { mentionedBot: false });
    expect(h.agent.supplements).toHaveLength(0);
  });
  it('cancels queued text before stop acknowledgement and never auto-resumes it', async () => {
    const h = await harness(agentKind); h.agent.supportsSteer = false;
    await h.message('original');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
    await h.message('queued');
    expect(JSON.stringify(h.channel.sent.at(-1))).toContain('已排队');
    await h.message('/stop');
    expect(JSON.stringify(h.channel.sent)).toContain('已取消 1 条排队消息');
    await new Promise(resolve => setTimeout(resolve, 800));
    expect(h.agent.options).toHaveLength(1);
  });
  it('does not spawn after /stop cancels preparation', async () => {
    const h = await harness(agentKind);
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const prepare = vi.spyOn(h.agent, 'prepareRun').mockImplementation(async opts => { await gate; return preparedRun({}, () => h.agent.run(opts)); });
    await h.message('original');
    await vi.waitFor(() => expect(prepare).toHaveBeenCalled(), runWait);
    await h.message('/stop'); release();
    await new Promise(resolve => setTimeout(resolve, 800));
    expect(h.agent.options).toHaveLength(0);
  });
  it('does not spawn the old batch after /new changes session state during preparation', async () => {
    const h = await harness(agentKind);
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const prepare = vi.spyOn(h.agent, 'prepareRun').mockImplementation(async opts => { await gate; return preparedRun({}, () => h.agent.run(opts)); });
    await h.message('original');
    await vi.waitFor(() => expect(prepare).toHaveBeenCalled(), runWait);
    await h.message('/new'); release();
    await new Promise(resolve => setTimeout(resolve, 800));
    expect(h.agent.options).toHaveLength(0);
  });
  it('cancels a debouncing message even when no run has started', async () => {
    const h = await harness(agentKind);
    await h.message('pending'); await h.message('/stop');
    await new Promise(resolve => setTimeout(resolve, 800));
    expect(h.agent.options).toHaveLength(0);
    expect(JSON.stringify(h.channel.sent)).toContain('已取消 1 条排队消息');
  });
});

describe('attachment download feedback', () => {
  it('reports an attachment-only failure and a partial steer to the user and the model', async () => {
    const h = await harness();
    const download = vi.spyOn(h.channel, 'downloadResourceToFile');
    download.mockRejectedValueOnce(new Error('private download error'));
    await h.message('![image](img_secret)', {
      messageId: 'failed', resources: [{ type: 'image', fileKey: 'img_secret' }],
    });
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
    const prompt = h.agent.options[0]!.prompt;
    expect(prompt).toContain('download-failed');
    expect(prompt).toContain('附件下载失败');
    expect(prompt).not.toMatch(/ping|img_secret|private download error/);
    expect(h.agent.options[0]!.images ?? []).toEqual([]);
    expect(h.channel.sent).toContainEqual(expect.objectContaining({
      content: { markdown: expect.stringContaining('附件下载失败') },
      options: { replyTo: 'failed', replyInThread: true },
    }));
    download.mockRejectedValueOnce(new Error('private download error'));
    await h.message('check these', {
      messageId: 'partial', resources: [{ type: 'image', fileKey: 'bad' }, { type: 'image', fileKey: 'ok' }],
    });
    expect(h.agent.inputs[0]!.images).toHaveLength(1);
    expect(h.agent.inputs[0]!.text).toContain('check these');
    expect(h.agent.inputs[0]!.text).toContain('download-failed');
    expect(h.channel.sent.at(-1)).toMatchObject({
      content: { markdown: expect.stringContaining('附件下载失败') },
      options: { replyTo: 'partial', replyInThread: true },
    });
    expect(JSON.stringify(h.channel.sent)).not.toMatch(/img_secret|private download error/);
    h.agent.finish(0);
  });
});

describe('attachment leases', () => {
  it('keeps initial and steered images readable until their run finishes, then allows eviction', async () => {
    const h = await harness();
    h.controls.profileConfig.attachments.cacheMaxBytes = 10;
    vi.spyOn(h.channel, 'downloadResourceToFile').mockImplementation(async (_id, key, _type, dest) => {
      await writeFile(dest, key.repeat(8));
      return { contentType: 'image/png', bytesWritten: 8 };
    });
    const image = (key: string, threadId: string) => h.message('inspect', {
      threadId, messageId: key, resources: [{ type: 'image', fileKey: key }],
    });
    await image('a', 'first');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
    const first = h.agent.options[0]!.images![0]!;
    await image('b', 'first');
    const steer = h.agent.inputs[0]!.images![0]!;
    await image('c', 'second');
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2), runWait);
    expect(await readFile(first, 'utf8')).toBe('aaaaaaaa');
    expect(await readFile(steer, 'utf8')).toBe('bbbbbbbb');
    h.agent.finish(0);
    await vi.waitFor(() => expect(h.bridge.activity?.().turns).toBe(1), runWait);
    await image('d', 'second');
    await expect(readFile(first)).rejects.toMatchObject({ code: 'ENOENT' });
    await expect(readFile(steer)).rejects.toMatchObject({ code: 'ENOENT' });
    h.agent.finish(1);
  });
});

describe('workflow command routing', () => {
  it.each(['start', 'script'])('lets only /workflow %s start a workflow, including mixed queued messages', async operation => {
    const h = await harness('codex', true);
    await h.message('用 Workflow 分析这个问题', { messageId: 'ordinary-before' });
    await h.message(`/workflow ${operation} analyze this task`, { messageId: 'command' });
    await h.message('普通后续问题', { messageId: 'ordinary-after' });
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(1), runWait);
    const ordinary = h.agent.options[0]!;
    expect(ordinary.env?.AGENT_WORKFLOW_TOKEN).toBeUndefined();
    expect(ordinary.prompt).not.toContain('工作流工具通过 shell');
    expect(ordinary.systemPrompt ?? '').not.toContain('run_workflow');
    expect(ordinary.prompt).not.toContain('run_workflow');
    expect(ordinary.prompt).not.toContain('analyze this task');
    await expect(callWorkflow('run_script', { allowStart: true }, ordinary.env ?? {})).rejects.toThrow('bridge-managed workflow');
    await expect(callWorkflow('run_workflow', { workflowTool: true }, ordinary.env ?? {})).rejects.toThrow('bridge-managed workflow');
    h.agent.finish(0);
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(2), runWait);
    const command = h.agent.options[1]!;
    expect(command.env?.AGENT_WORKFLOW_TOKEN).toBeTruthy();
    expect(command.prompt).toContain('analyze this task');
    expect(command.prompt).not.toContain('普通后续问题');
    await expect(callWorkflow('run_script', { operationId: 'explicit-command', goal: 'analyze this task',
      script: 'return 1;', plan: 'Return one.' }, command.env)).resolves.toMatchObject({ status: 'active' });
    h.agent.finish(1);
    await vi.waitFor(() => expect(h.agent.options).toHaveLength(3), runWait);
    expect(h.agent.options[2]!.prompt).toContain('普通后续问题');
    // Once the topic has a workflow, an ordinary turn may inspect and steer it, with the short instructions only.
    const followup = h.agent.options[2]!;
    expect(followup.prompt).toContain('本话题有一个 bridge 管理的工作流');
    expect(followup.prompt).not.toContain('工作流工具通过 shell');
    await expect(callWorkflow('status', {}, followup.env)).resolves.toMatchObject({ status: 'active' });
    await expect(callWorkflow('run_script', { operationId: 'second', goal: 'another', script: 'return 2;', plan: 'Return two.' }, followup.env)).rejects.toThrow('explicit /workflow');
    await expect(callWorkflow('status', {}, command.env)).rejects.toThrow('revoked');
    await h.message('/workflow cancel');
    await h.message('/stop');
  });
});

class GateAgent implements AgentAdapter {
  readonly displayName = 'Test Agent';
  constructor(readonly id: 'codex' | 'claude') {}
  readonly options: AgentRunOptions[] = [];
  readonly supplements: string[] = [];
  readonly inputs: AgentInput[] = [];
  supportsSteer = true;
  get capabilities(): AgentExecutionCapabilities {
    return { finalAnswer: 'stream', input: this.supportsSteer ? 'active-session' : 'unsupported' };
  }
  onSteer?: () => Promise<'accepted' | 'inactive'>;
  readonly stops: string[] = [];
  private finishes: Array<() => void> = [];
  async isAvailable() { return true; }
  async prepareRun(opts: AgentRunOptions) { return preparedRun({}, () => this.run(opts)); }
  finish(index: number) { this.finishes[index]?.(); }
  run(opts: AgentRunOptions) {
    this.options.push(opts);
    let finish!: () => void;
    const done = new Promise<void>((resolve) => { finish = resolve; });
    this.finishes.push(finish);
    const self = this;
    return { runId: opts.runId, capabilities: this.capabilities,
      ...(this.supportsSteer ? { sendInput: async (input: AgentInput): Promise<AgentInputReceipt> => {
        self.inputs.push(input);
        self.supplements.push(input.text);
        return await (self.onSteer ? self.onSteer() : 'accepted') === 'accepted'
          ? { status: 'accepted', messageId: input.messageId, scope: 'active-session' }
          : { status: 'inactive', messageId: input.messageId };
      } } : {}),
      events: { async *[Symbol.asyncIterator](): AsyncGenerator<AgentEvent> {
        yield { type: 'system', threadId: 'native-thread' };
        yield { type: 'text', delta: 'Working' };
        await done;
        yield { type: 'final_text', content: 'Finished' };
        yield { type: 'done', terminationReason: 'normal' };
      } },
      async stop() { self.stops.push(opts.runId); finish(); }, async waitForExit() { return true; },
    };
  }
}

async function harness(agentKind: 'claude' | 'codex' = 'codex', workflows = false) {
  const tmp = await createTmpProfile('followup-channel-');
  const codexHome = join(tmp.root, 'codex-home');
  await mkdir(codexHome);
  await writeFile(join(codexHome, 'config.toml'), '');
  // Keep the operator's real Claude settings out of the model environment.
  vi.stubEnv('CLAUDE_CONFIG_DIR', join(tmp.root, 'claude-home'));
  vi.stubEnv('ANTHROPIC_MODEL', undefined);
  vi.stubEnv('CLAUDE_CODE_EFFORT_LEVEL', undefined);
  const profile = createDefaultProfileConfig({ agentKind,
    accounts: { app: { id: 'test', secret: 'test-secret', tenant: 'feishu' } },
    access: { allowedChats: ['oc_chat'], allowedUsers: ['owner', 'reader'], admins: ['owner'] },
    codex: { binaryPath: 'codex', codexHome },
    preferences: { model: 'custom/day', reasoningEffort: 'high', messageReply: 'text', cotMessages: 'off' },
  });
  profile.workspaces.default = tmp.workspace;
  const root: RootConfig = { schemaVersion: 2, activeProfile: 'test', preferences: {}, profiles: { test: profile } };
  const controls: Controls = { profile: 'test', profileConfig: profile, cfg: runtimeProfileConfig(root, 'test'),
    configPath: join(tmp.root, 'config.json'), processId: 'test', botOwnerId: 'owner', ownerRefreshState: 'ok',
    ...(workflows ? { commands: new CommandRegistry(createWorkflowsPlugin().commands) } : {}),
    async refreshOwner() {}, async restart() {}, async exit() {},
  };
  const handlers: { message?: (msg: NormalizedMessage) => Promise<void>; cardAction?: (evt: CardActionEvent) => Promise<void> } = {};
  const channel = Object.assign(createFakeChannel(), {
    botIdentity: { openId: 'bot', name: 'Test' },
    on(next: typeof handlers) { Object.assign(handlers, next); }, async connect() {}, async disconnect() {},
    async getChatMode() { return 'group'; }, getConnectionStatus() { return { state: 'connected' }; },
    async downloadResourceToFile(_messageId: string, _fileKey: string, _type: string, destPath: string) {
      await writeFile(destPath, Buffer.from('fake-image-bytes'));
      return { contentType: 'image/png', bytesWritten: 16 };
    },
  });
  Object.assign(channel.rawClient, { application: { v6: { application: { get: async () => ({ data: { app: { owner: { owner_id: 'owner' } } } }) } } } });
  channel.rawThreadIds.set('card', 'topic');
  sdk.channel = channel;
  const sessions = new SessionStore(join(tmp.profile, 'sessions.json'));
  const workspaces = new WorkspaceStore(join(tmp.profile, 'workspaces.json'));
  const sessionCatalog = workflows ? new SessionCatalog(join(tmp.profile, 'catalog.json')) : undefined;
  const agent = new GateAgent(agentKind);
  cleanup.push(async () => { await sessions.flush(); await workspaces.flush(); await sessionCatalog?.flush(); await tmp.cleanup(); });
  const bridge = await startChannel({ cfg: controls.cfg, execution: new FixedExecutionController(agent, controls.profileConfig), sessions, workspaces, controls, sessionCatalog,
    appPaths: { mediaDir: join(tmp.profile, 'media'), secretsFile: join(tmp.profile, 'secrets.json'),
      keystoreSaltFile: join(tmp.profile, 'keystore-salt') } });
  cleanup.push(async () => { await bridge.disconnect(); });
  const scope = 'oc_chat:topic';
  return { controls, agent, channel, handlers, scope, bridge,
    message: (content: string, extra: Partial<NormalizedMessage> = {}) => handlers.message!({
      chatId: 'oc_chat', messageId: 'message', threadId: 'topic', chatType: 'group', senderId: 'owner',
      content, rawContentType: 'text', resources: [], mentions: [], mentionedBot: true, mentionAll: false, createTime: Date.now(), ...extra,
    } as NormalizedMessage),
    click: (cmd: string, id: string, owner = 'owner', scoped = true) => handlers.cardAction!({
      chatId: 'oc_chat', messageId: 'card', operator: { openId: owner },
      action: { value: { cmd, arg: id, ...(scoped ? { settings_scope: scope } : {}) } },
    } as CardActionEvent),
  };
}
