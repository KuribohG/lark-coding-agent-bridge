import { LarkChannelError, type LarkChannel, type NormalizedMessage } from '@larksuite/channel';
import { existsSync, readFileSync } from 'node:fs';
import { chmod, realpath, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AgyAdapter } from '../../../../src/agent/agy/adapter';
import { BtwManager } from '../../../../src/channels/lark/btw';
import { ActiveRuns } from '../../../../src/runtime/active-runs';
import { ProcessPool } from '../../../../src/runtime/process-pool';
import { commandSessionCatalogIdentity } from '../../../../src/channels/lark/session-catalog-identity';
import { tryHandleCommand, type CommandContext, type Controls } from '../../../../src/commands';
import { createDefaultProfileConfig, type AgentKind } from '../../../../src/config/profile-schema';
import { RunExecutor } from '../../../../src/runtime/run-executor';
import { BtwStore } from '../../../../src/session/btw-store';
import { SessionCatalog } from '../../../../src/session/catalog';
import { SessionStore } from '../../../../src/session/store';
import { WorkspaceStore } from '../../../../src/workspace/store';
import type { AgentEvent, AgentRun } from '../../../../src/agent/types';
import { FakeAgentAdapter, STREAMED_EXECUTION } from '../../../helpers/fake-agent';
import { createTmpProfile } from '../../../helpers/tmp-profile';
import { fakeChannelControls } from '../../../helpers/channel-controls';

const cleanups: Array<() => Promise<void>> = [];
afterEach(async () => { for (const cleanup of cleanups.splice(0).reverse()) await cleanup(); });
const answer = (value: string): AgentEvent[] => [
  { type: 'system', sessionId: 'side-child', threadId: 'side-child' },
  { type: 'text', delta: 'intermediate' },
  { type: 'final_text', content: value },
  { type: 'done', terminationReason: 'normal', sessionId: 'side-child', threadId: 'side-child' },
];

describe('/btw', () => {
  it.each(['claude', 'codex', 'agy'] as const)('maps %s side replies without rewriting saved history', async kind => {
    const raw = '[report](/exports/report.html)';
    const h = await harness(kind, [answer(raw), answer('followup')]);
    h.ctx.controls.cfg.preferences!.fileLinks = [{ localRoot: '/exports', fileBaseUrl: 'https://example.com/files/', browseBaseUrl: 'https://example.com/tree/' }];
    await h.manager.enqueue('file', h.ctx);
    expect(JSON.stringify(h.sent[0])).toContain('https://example.com/files/report.html');
    await h.manager.enqueue('followup', h.next('q2'));
    expect(h.agent.runOptions[1]?.prompt).toContain(raw);
    expect(h.agent.runOptions[1]?.prompt).not.toContain('https://example.com/files/report.html');
  });

  it.each(['claude', 'codex', 'agy'] as const)('serializes side Q&A without changing the %s parent', async kind => {
    const h = await harness(kind, [answer('first answer'), answer('second answer')]);
    const first = h.manager.enqueue('first question', h.ctx);
    const second = h.manager.enqueue('follow up', h.next('q2'));
    await Promise.all([first, second]);
    expect(h.agent.runOptions).toHaveLength(2);
    expect(h.agent.runOptions[0]?.forkSession).toBe(true);
    expect(h.agent.runOptions[0]?.ephemeralSession).toBe(true);
    expect(h.agent.runOptions[1]?.prompt).toContain('first question');
    expect(h.agent.runOptions[1]?.prompt).toContain('first answer');
    expect(h.agent.runOptions[1]?.prompt).not.toContain('intermediate');
    const idField = kind === 'codex' ? 'threadId' : 'sessionId';
    for (const opts of h.agent.runOptions) expect(opts[idField]).toBe('parent');
    expect(h.catalog.activeFor(h.ctx.sessionCatalogIdentity!)?.[idField]).toBe('parent');
    expect(h.sent).toHaveLength(2);
    expect(h.sent[1]).toMatchObject({ options: { replyTo: 'q2', replyInThread: true } });
  });

  it.each([
    ['claude', 'codex', 'threadId'],
    ['codex', 'agy', 'sessionId'],
  ] as const)('runs the side question on the engine pinned to the thread (%s -> %s), not the profile default', async (defaultKind, pinnedKind, idField) => {
    const h = await harness(defaultKind, [answer('pinned answer')], { pinnedKind });
    await h.manager.enqueue('question', h.ctx);
    expect(h.pinned?.runOptions).toHaveLength(1);
    expect(h.pinned?.runOptions[0]).toMatchObject({ forkSession: true, ephemeralSession: true, [idField]: 'parent' });
    expect(h.agent.runOptions).toHaveLength(0);
    expect(h.sent).toHaveLength(1);
  });

  it('keeps history across a bridge restart and drops it after a parent switch', async () => {
    const h = await harness('claude', [answer('remember me'), answer('next'), answer('new parent answer')]);
    await h.manager.enqueue('original', h.ctx);
    await h.manager.close();
    const store = new BtwStore(h.path);
    await store.load();
    const manager = new BtwManager(store, h.channel);
    cleanups.push(() => manager.close());
    await manager.enqueue('later', h.next('q2'));
    expect(h.agent.runOptions[1]?.prompt).toContain('remember me');
    h.seed('other-parent');
    await manager.enqueue('new context', h.next('q3'));
    expect(h.agent.runOptions[2]?.sessionId).toBe('other-parent');
    expect(h.agent.runOptions[2]?.prompt).not.toContain('remember me');
  });

  it('does not replay failed answers, and refuses a missing parent or denied user', async () => {
    const h = await harness('claude', [
      [{ type: 'text', delta: 'failed secret' }, { type: 'error', message: 'bad', terminationReason: 'failed' }],
      answer('ok'),
    ]);
    await h.manager.enqueue('failure', h.ctx);
    await h.manager.enqueue('retry', h.next('q2'));
    expect(h.agent.runOptions[1]?.prompt).not.toContain('failed secret');
    const other = h.next('q3');
    other.scope = 'chat:other-topic'; other.msg = { ...other.msg, threadId: 'other-topic' };
    await h.manager.enqueue('missing parent', other);
    const denied = h.next('q4'); denied.msg = { ...denied.msg, senderId: 'outsider' };
    h.ctx.controls.profileConfig.access.allowedChats = [];
    await h.manager.enqueue('denied', denied);
    expect(h.agent.runOptions).toHaveLength(2);
    expect(h.sent).toHaveLength(4);
  });

  it('can run while the main scope is active and never interrupts it', async () => {
    const h = await harness('claude', [answer('side answer')]);
    const main: AgentRun = { runId: 'main', capabilities: STREAMED_EXECUTION, events: (async function* () {})(), stop: vi.fn(async () => {}), waitForExit: async () => true };
    h.ctx.activeRuns.register(h.ctx.scope, main);
    await h.manager.enqueue('while busy', h.ctx);
    expect(h.agent.runOptions).toHaveLength(1);
    expect(h.ctx.activeRuns.get(h.ctx.scope)?.run).toBe(main);
    expect(main.stop).not.toHaveBeenCalled();
  });

  it('replies in the original topic when the question was withdrawn and remembers the answer', async () => {
    const h = await harness('codex', [answer('recovered answer'), answer('followup answer')]);
    const send = h.ctx.channel.send.bind(h.ctx.channel);
    const spy = vi.spyOn(h.ctx.channel, 'send').mockImplementation((chat, content, options) => {
      if (options?.replyTo === 'q1') return Promise.reject(withdrawnMessage());
      return send(chat, content, options);
    });
    await h.manager.enqueue('withdrawn question', h.ctx);
    expect(h.sent).toEqual([{
      content: { markdown: '**旁问 /btw**\n\nrecovered answer' },
      options: { replyTo: 'root', replyInThread: true },
    }]);
    expect(spy).toHaveBeenCalledTimes(1);
    expect(h.channel.rawClient.im.v1.message.reply).toHaveBeenCalledWith({
      path: { message_id: 'root' },
      data: {
        msg_type: 'post', reply_in_thread: true,
        content: JSON.stringify({ zh_cn: { title: '', content: [[{ tag: 'md', text: '**旁问 /btw**\n\nrecovered answer' }]] } }),
      },
    });
    await h.manager.enqueue('followup', h.next('q2'));
    expect(h.agent.runOptions[1]?.prompt).toContain('recovered answer');
    expect(h.catalog.activeFor(h.ctx.sessionCatalogIdentity!)?.threadId).toBe('parent');
  });

  it.each(['p2p', 'group'] as const)('delivers to the same %s chat after a withdrawn non-thread question', async chatType => {
    const h = await harness('claude', [answer('recovered answer')], { chatMode: chatType });
    const send = h.ctx.channel.send.bind(h.ctx.channel);
    vi.spyOn(h.ctx.channel, 'send').mockImplementation((chat, content, options) => {
      if (options?.replyTo) return Promise.reject(withdrawnMessage());
      return send(chat, content, options);
    });
    await h.manager.enqueue('withdrawn question', h.ctx);
    expect(h.sent).toEqual([{
      content: { markdown: '**旁问 /btw**\n\nrecovered answer' }, options: {},
    }]);
  });

  it.each([undefined, 'q1'])('never sends a withdrawn topic question outside the topic without a usable root (%s)', async rootId => {
    const h = await harness('claude', [answer('topic answer')]);
    const spy = vi.spyOn(h.ctx.channel, 'send').mockRejectedValue(withdrawnMessage());
    await h.manager.enqueue('question', { ...h.ctx, msg: { ...h.ctx.msg, rootId } });
    expect(spy).toHaveBeenCalled();
    for (const [chat, , options] of spy.mock.calls) {
      expect(chat).toBe('chat');
      expect(options).toEqual({ replyTo: 'q1', replyInThread: true });
    }
  });

  it('does not change reply target for unrelated send failures', async () => {
    const h = await harness('claude', [answer('answer')]);
    const spy = vi.spyOn(h.ctx.channel, 'send').mockRejectedValue(new LarkChannelError('send_timeout', 'timeout'));
    await h.manager.enqueue('question', h.ctx);
    for (const [, , options] of spy.mock.calls) expect(options?.replyTo).toBe('q1');
  });

  it('keeps a failed root fallback inside the topic even when the API resolves with an error code', async () => {
    const h = await harness('claude', [answer('topic answer')]);
    const spy = vi.spyOn(h.ctx.channel, 'send').mockRejectedValue(withdrawnMessage());
    vi.mocked(h.channel.rawClient.im.v1.message.reply).mockResolvedValue({ code: 230011, msg: 'The message was withdrawn.' });
    await h.manager.enqueue('question', h.ctx);
    expect(h.sent).toHaveLength(0);
    expect(h.channel.rawClient.im.v1.message.reply).toHaveBeenCalled();
    for (const [, , options] of spy.mock.calls) expect(options).toEqual({ replyTo: 'q1', replyInThread: true });
    expect(h.channel.rawClient.im.v1.message.create).not.toHaveBeenCalled();
  });

  it('acknowledges queued questions immediately and cleans up after cancellation', async () => {
    const h = await harness('claude', []);
    const release = h.pool.tryAcquire()!;
    const first = h.manager.enqueue('waiting', h.ctx);
    const second = h.manager.enqueue('queued', h.next('q2'));
    await vi.waitFor(() => expect(h.channel.addReaction).toHaveBeenCalledTimes(2));
    expect(h.channel.addReaction).toHaveBeenCalledWith('q1', 'Typing');
    expect(h.channel.addReaction).toHaveBeenCalledWith('q2', 'Typing');
    h.manager.cancel(h.ctx.scope);
    await Promise.all([first, second]);
    release();
    await vi.waitFor(() => expect(h.channel.removeReaction).toHaveBeenCalledTimes(2));
    expect(h.agent.runOptions).toHaveLength(0);
    expect(h.sent).toHaveLength(0);
  });

  it('does not wait for a slow reaction before answering and removes it when it arrives', async () => {
    const h = await harness('claude', [answer('answer')]);
    let resolve!: (id: string) => void;
    vi.mocked(h.channel.addReaction).mockReturnValue(new Promise(r => { resolve = r; }));
    await h.manager.enqueue('question', h.ctx);
    expect(h.sent).toHaveLength(1);
    resolve('late-reaction');
    await vi.waitFor(() => expect(h.channel.removeReaction).toHaveBeenCalledWith('q1', 'late-reaction'));
  });

  it('still answers when reaction APIs fail', async () => {
    const h = await harness('claude', [answer('first'), answer('second')]);
    vi.mocked(h.channel.addReaction).mockRejectedValueOnce(new Error('reaction unavailable'));
    vi.mocked(h.channel.removeReaction).mockRejectedValue(new Error('reaction cleanup unavailable'));
    await h.manager.enqueue('question', h.ctx);
    await h.manager.enqueue('followup', h.next('q2'));
    expect(h.sent).toHaveLength(2);
  });

  it('cancels side questions waiting for capacity, including queued followups', async () => {
    const h = await harness('claude', [answer('must not run')]);
    const release = h.pool.tryAcquire()!;
    const first = h.manager.enqueue('waiting', h.ctx);
    const second = h.manager.enqueue('queued', h.next('q2'));
    await new Promise(resolve => setTimeout(resolve, 30));
    h.manager.cancel(h.ctx.scope);
    await Promise.all([first, second]);
    release();
    expect(h.agent.runOptions).toHaveLength(0);
    expect(h.sent).toHaveLength(0);
  });

  it('stops an active side process on disconnect without binding its child session', async () => {
    const h = await harness('claude', []);
    let finish!: () => void;
    const gate = new Promise<void>(resolve => { finish = resolve; });
    const stop = vi.fn(async () => finish());
    vi.spyOn(h.agent, 'run').mockImplementation(opts => ({
      runId: opts.runId, capabilities: STREAMED_EXECUTION, stop, waitForExit: async () => true,
      events: (async function* (): AsyncGenerator<AgentEvent> {
        yield { type: 'system', sessionId: 'side-child' };
        await gate;
        yield { type: 'done', terminationReason: 'interrupted' };
      })(),
    }));
    const pending = h.manager.enqueue('long side question', h.ctx);
    await vi.waitFor(() => expect(h.ctx.activeRuns.scopes()).toContain(`btw:${h.ctx.scope}`));
    await h.manager.close();
    await pending;
    expect(stop).toHaveBeenCalled();
    expect(h.sent).toHaveLength(0);
    expect(h.ctx.sessions.getRaw(h.ctx.scope)?.sessionId).toBe('parent');
    expect(h.ctx.activeRuns.scopes()).toEqual([]);
  });

  it('only registers /btw, preserves multiline questions and clears history on /new', async () => {
    const h = await harness('claude', [answer('remember'), answer('fresh')]);
    expect(await tryHandleCommand({ ...h.ctx, msg: { ...h.ctx.msg, content: '/side hi' } })).toBe(false);
    expect(await tryHandleCommand({ ...h.ctx, msg: { ...h.ctx.msg, content: '/btw line1\nline2' } })).toBe(true);
    expect(h.agent.runOptions[0]?.prompt).toContain('line1');
    const before = h.sent.length;
    await h.manager.enqueue('duplicate', h.ctx);
    expect(h.sent).toHaveLength(before);
    await tryHandleCommand({ ...h.next('new'), msg: { ...h.ctx.msg, content: '/new', messageId: 'new' } });
    h.seed('parent');
    await h.manager.enqueue('fresh question', h.next('q3'));
    expect(h.agent.runOptions[1]?.prompt).not.toContain('remember');
    expect(h.manager.excludes(h.ctx.scope, { messageId: 'q1', senderId: 'user', content: 'old text' })).toBe(true);
  });
  it('runs /btw over real AgyAdapter ACP session/fork, replays prior side Q&A, preserves parent, and cleans up forks', async () => {
    const h = await agyAdapterHarness({ transport: 'acp', supportsFork: true });
    const main: AgentRun = { runId: 'main', capabilities: STREAMED_EXECUTION, events: (async function* () {})(), stop: vi.fn(async () => {}), waitForExit: async () => true };
    h.ctx.activeRuns.register(h.ctx.scope, main);

    await h.manager.enqueue('first agy side q', h.ctx);
    await h.manager.enqueue('second agy side q', h.next('q2'));

    expect(h.sent).toHaveLength(2);
    expect(h.sent[0]?.content).toEqual({ markdown: '**旁问 /btw**\n\nfork-reply-1' });
    expect(h.sent[1]?.content).toEqual({ markdown: '**旁问 /btw**\n\nfork-reply-2' });
    expect(h.catalog.activeFor(h.ctx.sessionCatalogIdentity!)?.sessionId).toBe('parent-agy');
    expect(main.stop).not.toHaveBeenCalled();

    const runs = h.readRuns();
    expect(runs).toHaveLength(2);
    expect(runs[0]).toMatchObject({ method: 'session/fork', parentSessionId: 'parent-agy', forkSessionId: 'fork-agy-1' });
    expect(runs[1]).toMatchObject({ method: 'session/fork', parentSessionId: 'parent-agy', forkSessionId: 'fork-agy-2' });
    expect(runs[1]?.promptText).toContain('first agy side q');
    expect(runs[1]?.promptText).toContain('fork-reply-1');

    await vi.waitFor(() => {
      expect(h.readCleanups()).toEqual([
        ['conversations', 'clean', '-y', '--', 'fork-agy-1'],
        ['conversations', 'clean', '-y', '--', 'fork-agy-2'],
      ]);
    }, { timeout: 10_000 });
  });

  it('reports actionable hints when Agy uses stream-json or an ACP binary without session/fork', async () => {
    const streamH = await agyAdapterHarness({ transport: 'stream-json', supportsFork: true });
    await streamH.manager.enqueue('side question', streamH.ctx);
    expect(streamH.sent).toHaveLength(1);
    expect(JSON.stringify(streamH.sent[0]?.content)).toContain('stream-json');
    expect(JSON.stringify(streamH.sent[0]?.content)).toContain('acp');

    const oldAcpH = await agyAdapterHarness({ transport: 'acp', supportsFork: false });
    await oldAcpH.manager.enqueue('side question', oldAcpH.ctx);
    expect(oldAcpH.sent).toHaveLength(1);
    expect(JSON.stringify(oldAcpH.sent[0]?.content)).toContain('1.5.23');
    expect(oldAcpH.readCleanups()).toEqual([]);
  });
});

/** `pinnedKind` reproduces a thread switched to another engine than the profile default. */
async function harness(
  kind: 'claude' | 'codex' | 'agy',
  events: AgentEvent[][],
  { pinnedKind, chatMode = 'topic' }: { pinnedKind?: 'claude' | 'codex' | 'agy'; chatMode?: CommandContext['chatMode'] } = {},
) {
  const tmp = await createTmpProfile('btw-');
  cleanups.push(() => tmp.cleanup());
  const profile = createDefaultProfileConfig({ agentKind: kind,
    ...(kind === 'codex' ? { codex: { binaryPath: 'codex', inheritCodexHome: true } } : {}),
    ...(kind === 'agy' ? { agy: { binaryPath: 'agy' } } : {}),
    accounts: { app: { id: 'cli_test', secret: 'test', tenant: 'feishu' } },
    access: { allowedChats: ['chat'], allowedUsers: ['user'] },
  });
  profile.workspaces.default = await realpath(tmp.workspace);
  const controls: Controls = { profile: 'test', profileConfig: profile, cfg: profile,
    configPath: join(tmp.root, 'config.json'), processId: 'test', ownerRefreshState: 'unknown',
    refreshOwner: async () => {}, restart: async () => {}, exit: async () => {},
  };
  const sent: Array<{ content: unknown; options: unknown }> = [];
  const channel = { botIdentity: { openId: 'bot' }, send: async (_chat: string, content: unknown, options: unknown) => {
    sent.push({ content, options }); return { messageId: `reply-${sent.length}` };
  }, addReaction: vi.fn(async (id: string) => `reaction-${id}`), removeReaction: vi.fn(async () => {}),
  rawClient: { im: { v1: { message: {
    reply: vi.fn(async (request: { path: { message_id: string }; data: { content: string; reply_in_thread?: boolean } }) => {
      sent.push({
        content: { markdown: JSON.parse(request.data.content).zh_cn.content[0][0].text },
        options: { replyTo: request.path.message_id, replyInThread: request.data.reply_in_thread },
      });
      return { code: 0, data: { message_id: `reply-${sent.length}` } };
    }),
    create: vi.fn(),
  } } } },
  } as unknown as LarkChannel;
  const agent = new FakeAgentAdapter({ id: kind, events });
  const activeKind = pinnedKind ?? kind;
  const pinned = activeKind === kind ? undefined : new FakeAgentAdapter({ id: activeKind, events });
  const adapters: Partial<Record<typeof activeKind, FakeAgentAdapter>> = { [kind]: agent,
    ...(pinned ? { [activeKind]: pinned } : {}) };
  const sessions = new SessionStore(join(tmp.profile, 'sessions.json'));
  const catalog = new SessionCatalog(join(tmp.profile, 'catalog.json'));
  const workspaces = new WorkspaceStore(join(tmp.profile, 'workspaces.json'));
  const scope = chatMode === 'topic' ? 'chat:topic' : 'chat';
  // A switched engine has no profile workspace; pin the conversation to a real directory instead.
  if (pinned) workspaces.setCwd(scope, await realpath(tmp.workspace));
  const activeRuns = new ActiveRuns();
  const pool = new ProcessPool(() => 1);
  // Mirrors ProfileExecutionController: no explicit kind means "whatever this scope is pinned to",
  // and scopes carrying no pin of their own (e.g. the fork's `btw:` scope) fall back to the profile.
  const resolveAgent = (_scope: string, scopeKind?: AgentKind) =>
    adapters[(scopeKind ?? controls.profileConfig.agentKind) as typeof activeKind] ?? agent;
  const executor = new RunExecutor({ resolveAgent, pool, activeRuns });
  const path = join(tmp.profile, 'btw.json');
  const manager = new BtwManager(new BtwStore(path), channel);
  controls.channel = fakeChannelControls({ btw: manager });
  const rawMsg = {
    chatId: 'chat', chatType: chatMode === 'p2p' ? 'p2p' : 'group', senderId: 'user',
    ...(chatMode === 'topic' ? { threadId: 'topic', rootId: 'root' } : {}),
    messageId: 'q1', content: '', resources: [], mentions: [],
  } as unknown as NormalizedMessage;
  const ctx: CommandContext = { channel: channel as unknown as CommandContext['channel'], scope, chatMode, agent: adapters[activeKind]!,
    agentKind: activeKind, sessions, sessionCatalog: catalog, workspaces, activeRuns, runExecutor: executor, controls,
    msg: rawMsg,
  };
  ctx.sessionCatalogIdentity = await commandSessionCatalogIdentity({ ...ctx, msg: rawMsg, mode: chatMode, access: { ok: true, reason: 'allowed-user' } });
  const seed = (id: string) => {
    const identity = ctx.sessionCatalogIdentity!;
    if (activeKind === 'claude') { catalog.upsertActive({ ...identity, agentId: 'claude', sessionId: id }); sessions.set(ctx.scope, id, identity.cwdRealpath); }
    else if (activeKind === 'agy') { catalog.upsertActive({ ...identity, agentId: 'agy', sessionId: id }); }
    else catalog.upsertActive({ ...identity, agentId: 'codex', threadId: id });
  };
  seed('parent');
  cleanups.push(async () => { await manager.close(); await Promise.all([sessions.flush(), catalog.flush(), workspaces.flush()]); });
  return { ctx, channel, agent, pinned, sent, manager, path, catalog, pool, seed,
    next: (id: string) => ({ ...ctx, msg: { ...ctx.msg, messageId: id } }),
  };
}

async function agyAdapterHarness(opts: { transport: 'acp' | 'stream-json'; supportsFork: boolean }) {
  const tmp = await createTmpProfile('btw-agy-');
  cleanups.push(() => tmp.cleanup());
  const binary = join(tmp.root, 'fake-agy');
  const runsLog = join(tmp.root, 'agy-runs.jsonl');
  const cleanupsLog = join(tmp.root, 'agy-cleanups.jsonl');
  const counterFile = join(tmp.root, 'agy-counter.txt');
  await writeFile(binary, `#!${process.execPath}
import { appendFileSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
const argv = process.argv.slice(2);
if (argv.includes('--version')) { console.log(${JSON.stringify(opts.supportsFork ? '1.5.24' : '1.5.22')}); process.exit(0); }
if (argv[0] === 'conversations') {
  appendFileSync(${JSON.stringify(cleanupsLog)}, JSON.stringify(argv) + '\\n');
  process.exit(0);
}
const send = msg => process.stdout.write(JSON.stringify(msg) + '\\n');
const nextCount = () => {
  const n = (existsSync(${JSON.stringify(counterFile)}) ? Number(readFileSync(${JSON.stringify(counterFile)}, 'utf8')) : 0) + 1;
  writeFileSync(${JSON.stringify(counterFile)}, String(n));
  return n;
};
let seq = 0;
let openMethod = '';
let parentSessionId = '';
let forkSessionId = '';
const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    const sessionCapabilities = ${opts.supportsFork ? '{ resume: {}, close: {}, fork: {} }' : '{ resume: {}, close: {} }'};
    send({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: { sessionCapabilities }, agentInfo: { name: 'antigravity-acp', version: ${JSON.stringify(opts.supportsFork ? '1.5.24' : '1.5.22')} } } });
    return;
  }
  if (msg.method === 'authenticate') {
    send({ jsonrpc: '2.0', id: msg.id, result: {} });
    return;
  }
  if (msg.method === 'session/fork') {
    seq = nextCount();
    openMethod = msg.method;
    parentSessionId = msg.params?.sessionId || '';
    forkSessionId = 'fork-agy-' + seq;
    send({ jsonrpc: '2.0', id: msg.id, result: { sessionId: forkSessionId, models: { currentModelId: 'gemini-4-carbon', availableModels: [] }, configOptions: [] } });
    return;
  }
  if (msg.method === 'session/prompt') {
    const promptText = msg.params?.prompt?.[0]?.text || '';
    appendFileSync(${JSON.stringify(runsLog)}, JSON.stringify({ method: openMethod, parentSessionId, forkSessionId, promptText }) + '\\n');
    send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId: forkSessionId, update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'fork-reply-' + seq } } } });
    send({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'end_turn' } });
    return;
  }
});
rl.on('close', () => process.exit(0));
`);
  await chmod(binary, 0o755);

  const profile = createDefaultProfileConfig({
    agentKind: 'agy',
    agy: { binaryPath: binary, transport: opts.transport, authMode: 'oauth' },
    accounts: { app: { id: 'cli_test', secret: 'test', tenant: 'feishu' } },
    access: { allowedChats: ['chat'], allowedUsers: ['user'] },
  });
  profile.workspaces.default = await realpath(tmp.workspace);
  const controls: Controls = {
    profile: 'test', profileConfig: profile, cfg: profile,
    configPath: join(tmp.root, 'config.json'), processId: 'test', ownerRefreshState: 'unknown',
    refreshOwner: async () => {}, restart: async () => {}, exit: async () => {},
  };
  const sent: Array<{ content: unknown; options: unknown }> = [];
  const channel = {
    botIdentity: { openId: 'bot' },
    send: async (_chat: string, content: unknown, options: unknown) => {
      sent.push({ content, options });
      return { messageId: `reply-${sent.length}` };
    },
    addReaction: vi.fn(async (id: string) => `reaction-${id}`),
    removeReaction: vi.fn(async () => {}),
    rawClient: { im: { v1: { message: { reply: vi.fn(), create: vi.fn() } } } },
  } as unknown as LarkChannel;

  const adapter = new AgyAdapter({ binary, transport: opts.transport, authMode: 'oauth' });
  const sessions = new SessionStore(join(tmp.profile, 'sessions.json'));
  const catalog = new SessionCatalog(join(tmp.profile, 'catalog.json'));
  const workspaces = new WorkspaceStore(join(tmp.profile, 'workspaces.json'));
  const activeRuns = new ActiveRuns();
  const pool = new ProcessPool(() => 2);
  const executor = new RunExecutor({ resolveAgent: () => adapter, pool, activeRuns });
  const manager = new BtwManager(new BtwStore(join(tmp.profile, 'btw.json')), channel);
  controls.channel = fakeChannelControls({ btw: manager });
  const rawMsg = { chatId: 'chat', chatType: 'group', senderId: 'user', threadId: 'topic', rootId: 'root', messageId: 'q1', content: '', resources: [], mentions: [] } as unknown as NormalizedMessage;
  const ctx: CommandContext = {
    channel: channel as unknown as CommandContext['channel'],
    scope: 'chat:topic', chatMode: 'topic', agent: adapter, agentKind: 'agy',
    sessions, sessionCatalog: catalog, workspaces, activeRuns, runExecutor: executor, controls, msg: rawMsg,
  };
  ctx.sessionCatalogIdentity = await commandSessionCatalogIdentity({ ...ctx, msg: rawMsg, mode: 'topic', access: { ok: true, reason: 'allowed-user' } });
  catalog.upsertActive({ ...ctx.sessionCatalogIdentity!, agentId: 'agy', sessionId: 'parent-agy' });
  cleanups.push(async () => { await manager.close(); await Promise.all([sessions.flush(), catalog.flush(), workspaces.flush()]); });
  return {
    ctx, sent, manager, catalog,
    next: (id: string) => ({ ...ctx, msg: { ...ctx.msg, messageId: id } }),
    readRuns: () => existsSync(runsLog)
      ? readFileSync(runsLog, 'utf8').trim().split('\n').filter(Boolean).map(line => JSON.parse(line) as { method: string; parentSessionId: string; forkSessionId: string; promptText: string })
      : [],
    readCleanups: () => existsSync(cleanupsLog)
      ? readFileSync(cleanupsLog, 'utf8').trim().split('\n').filter(Boolean).map(line => JSON.parse(line) as string[])
      : [],
  };
}

function withdrawnMessage(): LarkChannelError {
  return new LarkChannelError('format_error', 'The message was withdrawn.', {
    cause: { response: { status: 400, data: { code: 230011, msg: 'The message was withdrawn.' } } },
  });
}
