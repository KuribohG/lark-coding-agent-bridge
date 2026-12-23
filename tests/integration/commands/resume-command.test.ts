import { readFileSync } from 'node:fs';
import { mkdir, realpath, rename, rmdir } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { CardActionEvent, NormalizedMessage } from '@larksuite/channel';
import { claudeCapability, codexCapability } from '../../../src/agent/capability.js';
import { startRunFlow } from '../../../src/runtime/run-flow.js';
import { RunExecutor } from '../../../src/runtime/run-executor.js';
import { ProcessPool } from '../../../src/runtime/process-pool.js';
import { ActiveRuns } from '../../../src/runtime/active-runs.js';
import { ChatModeCache } from '../../../src/channels/lark/chat-mode-cache.js';
import { PendingQueue } from '../../../src/channels/lark/pending-queue.js';
import { handleCardAction } from '../../../src/channels/lark/card-actions.js';
import { tryHandleCommand, type Controls } from '../../../src/commands/index.js';
import { createDefaultProfileConfig, type AgentKind, type ProfileConfig } from '../../../src/config/profile-schema.js';
import { canUseDm } from '../../../src/policy/access.js';
import { evaluateRunPolicy } from '../../../src/policy/run-policy.js';
import { resolveWorkingDirectory } from '../../../src/policy/workspace.js';
import { SessionCatalog, type SessionCatalogIdentity } from '../../../src/session/catalog.js';
import { SessionStore } from '../../../src/session/store.js';
import { WorkspaceStore } from '../../../src/workspace/store.js';
import { CodexHistoryError, type CodexThreadHistoryEntry } from '../../../src/session/codex-history.js';
import type { SessionSummary } from '../../../src/session/history.js';
import { createFakeAgent, FakeAgentAdapter } from '../../helpers/fake-agent.js';
import { createFakeChannel, type FakeChannel } from '../../helpers/fake-channel.js';
import { createTmpProfile, type TmpProfile } from '../../helpers/tmp-profile.js';
import { fakeCommandChannel } from '../../helpers/fake-command-channel';

interface Harness {
  tmp: TmpProfile;
  channel: FakeChannel;
  sessions: SessionStore;
  workspaces: WorkspaceStore;
  catalog: SessionCatalog;
  controls: Controls;
  identity: SessionCatalogIdentity;
  claudeHistory: SessionSummary[];
  codexHistory: CodexThreadHistoryEntry[];
  activeRuns: ActiveRuns;
  pending: PendingQueue;
  run(content: string, options?: { withCatalogIdentity?: boolean; chatMode?: 'p2p' | 'group' | 'topic' }): Promise<boolean>;
  dispatchResumeArg(arg: string): Promise<void>;
}

const cleanups: Array<() => Promise<void>> = [];

describe('agent-aware resume commands', () => {
  afterEach(async () => {
    await Promise.all(cleanups.splice(0).map((cleanup) => cleanup()));
  });

  it('has durable bindings at the instant /resume and /new send their confirmations', async () => {
    const h = await createHarness('claude');
    h.sessions.set('chat-1', 'previous', h.identity.cwdRealpath);
    h.catalog.upsertActive({ ...h.identity, sessionId: 'previous' });
    await Promise.all([h.sessions.flush(), h.catalog.flush()]);
    h.claudeHistory.push(claudeSession('selected', 'target prompt', 1_700_000_000_000));
    await h.run('/resume');
    const [nonce] = resumeArgsFromCard(lastContent(h.channel));

    const snapshots: unknown[] = [];
    const send = h.channel.send.bind(h.channel);
    h.channel.send = async (...args) => {
      const read = (name: string) => JSON.parse(readFileSync(join(h.tmp.profile, name), 'utf8'));
      snapshots.push([read('sessions.json')['chat-1']?.sessionId, read('session-catalog.json')[0]]);
      return send(...args);
    };
    await h.run(`/resume use ${nonce}`);
    expect(lastMarkdown(h.channel)).toContain('已完成');
    await h.run('/new');
    expect(lastMarkdown(h.channel)).toContain('已开始新会话');
    expect(snapshots).toEqual([
      ['selected', expect.objectContaining({ status: 'active', sessionId: 'selected' })],
      [undefined, expect.objectContaining({ status: 'archived', sessionId: 'selected' })],
    ]);
  });

  it.each(['sessions.json', 'session-catalog.json'])('does not confirm a switch or reset while %s cannot be replaced', async name => {
    const h = await createHarness('claude');
    h.claudeHistory.push(claudeSession('selected', 'target prompt', 1_700_000_000_000));
    await h.run('/resume');
    const [nonce] = resumeArgsFromCard(lastContent(h.channel));
    const blocked = join(h.tmp.profile, name);
    await mkdir(blocked);
    try {
      await h.run(`/resume use ${nonce}`);
      expect.soft(lastMarkdown(h.channel)).toContain('保存失败');
      await h.run('/new');
      expect.soft(lastMarkdown(h.channel)).toContain('保存失败');
    } finally {
      await rmdir(blocked);
    }
    await h.run('/new');
    expect(lastMarkdown(h.channel)).toContain('已开始新会话');
    const sessions = new SessionStore(join(h.tmp.profile, 'sessions.json'));
    const catalog = new SessionCatalog(join(h.tmp.profile, 'session-catalog.json'));
    await Promise.all([sessions.load(), catalog.load()]);
    expect(sessions.getRaw('chat-1')).toBeUndefined();
    expect(catalog.entries()).toContainEqual(expect.objectContaining({ status: 'archived', sessionId: 'selected' }));
  });

  it('persists the new cwd and resets both old and pre-existing destination bindings before confirming /cd', async () => {
    const h = await createHarness('claude');
    const cwd = await realpath(h.tmp.profile);
    h.sessions.set('chat-1', 'previous', h.identity.cwdRealpath);
    h.catalog.upsertActive({ ...h.identity, sessionId: 'previous' });
    const destination = { ...h.identity, cwdRealpath: cwd };
    h.catalog.upsertActive({ ...destination, sessionId: 'stale' });
    await Promise.all([h.sessions.flush(), h.catalog.flush(), h.workspaces.flush()]);
    const restarted = new WorkspaceStore(join(h.tmp.profile, 'workspaces.json'));
    const catalog = new SessionCatalog(join(h.tmp.profile, 'session-catalog.json'));
    const sessions = new SessionStore(join(h.tmp.profile, 'sessions.json'));
    const send = h.channel.send.bind(h.channel);
    h.channel.send = async (...args) => {
      await Promise.all([restarted.load(), catalog.load(), sessions.load()]);
      return send(...args);
    };
    await h.run(`/cd ${cwd}`);
    expect(lastMarkdown(h.channel)).toContain('已切换');
    expect(restarted.cwdFor('chat-1')).toBe(cwd);
    expect(catalog.activeFor(h.identity)).toBeUndefined();
    expect(catalog.activeFor(destination)).toBeUndefined();
    expect(sessions.getRaw('chat-1')).toBeUndefined();
  });

  it('does not confirm /cd or launch a run with a partially saved selection', async () => {
    const h = await createHarness('claude');
    h.sessions.set('chat-1', 'previous', h.identity.cwdRealpath);
    h.catalog.upsertActive({ ...h.identity, sessionId: 'previous' });
    await Promise.all([h.sessions.flush(), h.catalog.flush(), h.workspaces.flush()]);
    const file = join(h.tmp.profile, 'workspaces.json');
    await rename(file, `${file}.previous`);
    await mkdir(file);
    try {
      await h.run(`/cd ${h.tmp.profile}`);
      expect.soft(lastMarkdown(h.channel)).toContain('保存失败');
      const agent = new FakeAgentAdapter({ id: 'claude' });
      const executor = new RunExecutor({
        activeRuns: h.activeRuns, pool: new ProcessPool(() => 1), resolveAgent: () => agent,
      });
      const next = await startRunFlow({
        scopeId: 'chat-1', scope: { source: 'im', chatId: 'chat-1', actorId: 'ou-user' },
        prompt: 'next', attachments: [], access: { ok: true, reason: 'allowed-user' },
        capability: claudeCapability(h.controls.profileConfig), profileConfig: h.controls.profileConfig,
        sessions: h.sessions, sessionCatalog: h.catalog, workspaces: h.workspaces, executor, now: Date.now(),
      });
      expect(next).toMatchObject({ ok: false, rejectReason: { code: 'session-persist-failed' } });
      expect(agent.runOptions).toHaveLength(0);
    } finally {
      await rmdir(file);
    }
    await h.run(`/cd ${h.tmp.profile}`);
    expect(lastMarkdown(h.channel)).toContain('已切换');
    const restarted = new WorkspaceStore(file);
    await restarted.load();
    expect(restarted.cwdFor('chat-1')).toBe(await realpath(h.tmp.profile));
  });

  it('archives only the current catalog entry when starting a new conversation', async () => {
    const h = await createHarness('claude');
    h.catalog.upsertActive({ ...h.identity, sessionId: 'sess-current', now: 1000 });
    h.catalog.upsertActive({
      ...h.identity,
      agentId: 'codex',
      threadId: 'thread-other-agent',
      now: 1000,
    });

    await expect(h.run('/new')).resolves.toBe(true);

    expect(h.catalog.activeFor(h.identity)).toBeUndefined();
    expect(h.catalog.activeFor({ ...h.identity, agentId: 'codex' })).toMatchObject({
      threadId: 'thread-other-agent',
    });
  });

  it('allows resume use only for the current agent/cwd/policy catalog entry', async () => {
    const h = await createHarness('claude');
    h.catalog.upsertActive({ ...h.identity, sessionId: 'sess-current', now: 1000 });
    h.catalog.upsertActive({
      ...h.identity,
      policyFingerprint: 'stale-fp',
      sessionId: 'sess-stale',
      now: 1000,
    });

    await expect(h.run('/resume use sess-stale')).resolves.toBe(true);
    expect(h.sessions.getRaw('chat-1')).toBeUndefined();
    expect(lastMarkdown(h.channel)).toContain('不可恢复');

    await expect(h.run('/resume use sess-current')).resolves.toBe(true);
    expect(h.sessions.resumeFor('chat-1', h.identity.cwdRealpath)).toBe('sess-current');
    expect(lastMarkdown(h.channel)).toContain('已完成');
  });

  it('resumes the selected Claude history entry from the card button callback', async () => {
    const h = await createHarness('claude');
    h.sessions.set('chat-1', 'sess-current', h.identity.cwdRealpath);
    h.catalog.upsertActive({ ...h.identity, sessionId: 'sess-current', now: 1000 });
    h.claudeHistory.push(
      claudeSession('sess-current', 'current prompt', 1_700_000_100_000),
      claudeSession('sess-target', 'target prompt', 1_700_000_000_000),
    );

    await expect(h.run('/resume')).resolves.toBe(true);

    const card = lastContent(h.channel);
    const rendered = JSON.stringify(card);
    expect(rendered).toContain('current prompt');
    expect(rendered).toContain('target prompt');
    expect(rendered).toContain('sess-tar');

    const nonces = resumeArgsFromCard(card);
    expect(nonces).toHaveLength(2);
    expect(nonces[1]).not.toBe('sess-target');
    await h.dispatchResumeArg(nonces[1]!);

    expect(h.sessions.resumeFor('chat-1', h.identity.cwdRealpath)).toBe('sess-target');
    expect(h.catalog.activeFor(h.identity)).toMatchObject({
      sessionId: 'sess-target',
    });
    expect(lastMarkdown(h.channel)).toContain('已完成');
  });

  it('accepts the current Codex thread without writing it into legacy SessionStore', async () => {
    const h = await createHarness('codex');
    h.catalog.upsertActive({ ...h.identity, threadId: 'thread-current', now: 1000 });

    await expect(h.run('/resume')).resolves.toBe(true);
    const nonce = resumeNonce(lastMarkdown(h.channel));

    await expect(h.run(`/resume use ${nonce}`)).resolves.toBe(true);

    expect(h.sessions.getRaw('chat-1')).toBeUndefined();
    expect(lastMarkdown(h.channel)).toContain('已完成');
  });

  it('falls back to an audit-safe reply when resume confirmation is rejected', async () => {
    const h = await createHarness('codex');
    h.catalog.upsertActive({ ...h.identity, threadId: 'thread-current', now: 1000 });
    await expect(h.run('/resume')).resolves.toBe(true);
    const nonce = resumeNonce(lastMarkdown(h.channel));
    const originalSend = h.channel.send.bind(h.channel);
    let attempts = 0;
    h.channel.send = async (...args) => {
      attempts += 1;
      if (attempts === 1) {
        const err = new Error('The messages do NOT pass the audit.') as Error & { code: number };
        err.code = 230028;
        throw err;
      }
      return originalSend(...args);
    };

    await expect(h.run(`/resume use ${nonce}`)).resolves.toBe(true);

    expect(attempts).toBe(2);
    expect(lastMarkdown(h.channel)).toBe('命令已处理。');
  });

  it('shows only the current catalog-backed Codex thread in /resume', async () => {
    const h = await createHarness('codex');
    h.catalog.upsertActive({ ...h.identity, threadId: 'thread-current', now: 1000 });

    await expect(h.run('/resume')).resolves.toBe(true);

    expect(lastMarkdown(h.channel)).toContain('当前 Codex thread 可恢复');
    expect(lastMarkdown(h.channel)).toMatch(/\/resume use [a-f0-9-]+/);
    expect(lastMarkdown(h.channel)).not.toContain('thread-current');
  });

  it.each(['timeout', 'app-server-error'] as const)('distinguishes %s from empty Codex history', async code => {
    const h = await createHarness('codex', { historyError: new CodexHistoryError(code, 'private detail') });
    await h.run('/resume');
    expect(lastContentString(h.channel)).toContain('Codex 历史会话查询失败');
    expect(lastContentString(h.channel)).not.toContain('没有历史会话');
    expect(lastContentString(h.channel)).not.toContain('private detail');

    h.catalog.upsertActive({ ...h.identity, threadId: 'thread-current' });
    await h.run('/resume');
    const reply = lastMarkdown(h.channel);
    expect(reply).toContain('Codex 历史会话查询失败');
    expect(reply).toContain('当前 Codex thread 可恢复');
    expect(reply).not.toContain('thread-current');
    await h.run(`/resume use ${resumeNonce(reply)}`);
    expect(lastMarkdown(h.channel)).toContain('已完成');
  });

  it('does not accept raw Codex thread ids as resume candidates', async () => {
    const h = await createHarness('codex');
    h.catalog.upsertActive({ ...h.identity, threadId: 'thread-current', now: 1000 });

    await expect(h.run('/resume use thread-current')).resolves.toBe(true);

    expect(h.sessions.getRaw('chat-1')).toBeUndefined();
    expect(lastMarkdown(h.channel)).toContain('请先用 `/resume`');
  });

  it('does not fall back to legacy SessionStore when Codex catalog identity is missing', async () => {
    const h = await createHarness('codex');

    await expect(h.run('/resume use thread-current', { withCatalogIdentity: false })).resolves.toBe(true);

    expect(h.sessions.getRaw('chat-1')).toBeUndefined();
    expect(lastMarkdown(h.channel)).toContain('当前上下文没有可恢复的 Codex thread');
  });

  it('does not list Claude local history for Codex when no current thread is recorded', async () => {
    const h = await createHarness('codex');

    await expect(h.run('/resume')).resolves.toBe(true);

    expect(lastContentString(h.channel)).toContain('此 cwd 下没有历史会话');
  });

  it('lists Codex history for the current cwd and resumes the selected thread through a nonce', async () => {
    const h = await createHarness('codex');
    h.codexHistory.push(
      codexThread('thread-alpha-secret', 'alpha prompt', 1_700_000_100_000),
      codexThread('thread-beta-secret', 'beta prompt', 1_700_000_000_000),
    );

    await expect(h.run('/resume')).resolves.toBe(true);

    const card = lastContent(h.channel);
    const rendered = JSON.stringify(card);
    expect(rendered).toContain('alpha prompt');
    expect(rendered).toContain('beta prompt');
    expect(rendered).not.toContain('thread-alpha-secret');
    expect(rendered).not.toContain('thread-beta-secret');

    const nonces = resumeArgsFromCard(card);
    expect(nonces).toHaveLength(2);
    await expect(h.run(`/resume use ${nonces[1]}`)).resolves.toBe(true);

    expect(h.catalog.activeFor(h.identity)).toMatchObject({
      threadId: 'thread-beta-secret',
    });
    expect(h.sessions.getRaw('chat-1')).toBeUndefined();
    expect(lastMarkdown(h.channel)).toContain('已完成');
  });

  it('resumes a Codex history selection from the card button callback', async () => {
    const h = await createHarness('codex');
    h.codexHistory.push(codexThread('thread-alpha-secret', 'alpha prompt', 1_700_000_100_000));

    await expect(h.run('/resume')).resolves.toBe(true);

    const [nonce] = resumeArgsFromCard(lastContent(h.channel));
    expect(nonce).toBeTypeOf('string');
    await h.dispatchResumeArg(nonce!);

    expect(h.catalog.activeFor(h.identity)).toMatchObject({
      threadId: 'thread-alpha-secret',
    });
    expect(lastMarkdown(h.channel)).toContain('已完成');
  });

  it('keeps Codex resume history details out of group chats like Claude', async () => {
    const h = await createHarness('codex');
    h.codexHistory.push(codexThread('thread-alpha-secret', 'alpha prompt', 1_700_000_100_000));

    await expect(h.run('/resume', { chatMode: 'group' })).resolves.toBe(true);

    const rendered = lastContentString(h.channel);
    expect(rendered).toContain('私聊');
    expect(rendered).not.toContain('alpha prompt');
    expect(rendered).not.toContain('thread-alpha-secret');
  });

  it('labels Codex status as session while reading the recorded thread id', async () => {
    const h = await createHarness('codex');

    await expect(h.run('/status')).resolves.toBe(true);
    let status = JSON.stringify(lastContent(h.channel));
    expect(status).toContain('**session**');
    expect(status).toContain('未建立');
    expect(status).not.toContain('**thread**');
    expect(status).not.toContain('**conversation**');

    h.catalog.upsertActive({ ...h.identity, threadId: 'thread-current', now: 1000 });
    await expect(h.run('/status')).resolves.toBe(true);

    status = JSON.stringify(lastContent(h.channel));
    expect(status).toContain('**session**');
    expect(status).toContain('thread-c');
    expect(status).not.toContain('未建立');
  });

  it('does not list local history from home when no workspace is bound', async () => {
    const h = await createHarness('claude', { bindWorkspace: false, defaultWorkspace: false });

    await expect(h.run('/resume')).resolves.toBe(true);

    expect(lastMarkdown(h.channel)).toContain('请先使用 /cd');
  });
});

async function createHarness(
  agentKind: AgentKind,
  options: { bindWorkspace?: boolean; defaultWorkspace?: boolean; historyError?: Error } = {},
): Promise<Harness> {
  const tmp = await createTmpProfile(`resume-command-${agentKind}-`);
  const channel = createFakeChannel();
  const sessions = new SessionStore(join(tmp.profile, 'sessions.json'));
  const workspaces = new WorkspaceStore(join(tmp.profile, 'workspaces.json'));
  const catalog = new SessionCatalog(join(tmp.profile, 'session-catalog.json'));
  const claudeHistory: SessionSummary[] = [];
  const codexHistory: CodexThreadHistoryEntry[] = [];
  const activeRuns = new ActiveRuns();
  const pending = new PendingQueue(60_000, () => {});
  const agent = createFakeAgent();
  const profileConfig = appConfig(agentKind);
  if (options.defaultWorkspace !== false) {
    profileConfig.workspaces.default = tmp.workspace;
  }
  const controls = {
    profile: agentKind,
    profileConfig,
    botOwnerId: 'ou-user',
    ownerRefreshState: 'ok',
    async refreshOwner() {},
    restart: vi.fn(async () => {}),
    exit: vi.fn(async () => {}),
    configPath: join(tmp.profile, 'config.json'),
    cfg: profileConfig,
    processId: 'proc-1',
  } satisfies Controls;
  if (options.bindWorkspace !== false) {
    workspaces.setCwd('chat-1', tmp.workspace);
  }
  const identity = await commandIdentity(agentKind, profileConfig, controls, tmp.workspace);
  const chatModeCache = new ChatModeCache();
  chatModeCache.resolveOutcome = async () => ({ mode: 'p2p', failed: false });

  const run = (
    content: string,
    runOptions: { withCatalogIdentity?: boolean; chatMode?: 'p2p' | 'group' | 'topic' } = {},
  ): Promise<boolean> =>
    tryHandleCommand({
      channel: fakeCommandChannel(channel),
      msg: message(content),
      scope: 'chat-1',
      chatMode: runOptions.chatMode ?? 'p2p',
      sessions,
      sessionCatalog: catalog,
      sessionCatalogIdentity: runOptions.withCatalogIdentity === false ? undefined : identity,
      workspaces,
      agent,
      activeRuns,
      controls,
      agentKind: controls.profileConfig.agentKind,
      claudeHistoryProvider: async () => claudeHistory,
      codexHistoryProvider: async () => {
        if (options.historyError) throw options.historyError;
        return codexHistory;
      },
    });

  const dispatchResumeArg = async (arg: string): Promise<void> => {
    await handleCardAction({
      channel: channel as unknown as Parameters<typeof handleCardAction>[0]['channel'],
      evt: cardEvent({ cmd: 'resume.use', arg }),
      sessions,
      sessionCatalog: catalog,
      workspaces,
      activeRuns,
      agent,
      controls,
      pending,
      chatModeCache,
    });
  };

  cleanups.push(async () => {
    pending.cancelAll();
    await Promise.all([sessions.flush(), workspaces.flush(), catalog.flush()]);
    await tmp.cleanup();
  });

  return {
    tmp,
    channel,
    sessions,
    workspaces,
    catalog,
    controls,
    identity,
    claudeHistory,
    codexHistory,
    activeRuns,
    pending,
    run,
    dispatchResumeArg,
  };
}

function claudeSession(
  sessionId: string,
  preview: string,
  mtime: number,
): SessionSummary {
  return {
    sessionId,
    preview,
    mtime,
    lineCount: 1,
  };
}

async function commandIdentity(
  agentKind: AgentKind,
  profileConfig: ProfileConfig,
  controls: Controls,
  cwd: string,
): Promise<SessionCatalogIdentity> {
  const workspace = await resolveWorkingDirectory(cwd);
  if (!workspace.ok) throw new Error(workspace.userVisible);
  const capability = agentKind === 'codex' ? codexCapability(profileConfig) : claudeCapability(profileConfig);
  const access = canUseDm(profileConfig, controls, 'ou-user');
  const policy = evaluateRunPolicy({
    scope: {
      source: 'im',
      chatId: 'chat-1',
      actorId: 'ou-user',
    },
    attachments: [],
    prompt: '',
    requestedCwd: cwd,
    cwdRealpath: workspace.cwdRealpath,
    access,
    capability,
    profileConfig,
    now: Date.now(),
  });
  if (!policy.ok) throw new Error(policy.rejectReason.userVisible);
  return {
    scopeId: 'chat-1',
    agentId: capability.agentId,
    cwdRealpath: workspace.cwdRealpath,
    policyFingerprint: policy.policyFingerprint,
  };
}

function appConfig(agentKind: AgentKind): ProfileConfig {
  return createDefaultProfileConfig({
    agentKind,
    accounts: { app: { id: 'app-id', secret: 'secret', tenant: 'feishu' } },
    access: { admins: ['ou-user'] },
    ...(agentKind === 'codex' ? { codex: { binaryPath: '/usr/local/bin/codex' } } : {}),
  });
}

function message(content: string): NormalizedMessage {
  return {
    messageId: `om-${content.replace(/\W+/g, '-').slice(0, 20)}`,
    chatId: 'chat-1',
    chatType: 'p2p',
    senderId: 'ou-user',
    senderName: 'User',
    content,
    resources: [],
    mentionedBot: false,
  } as unknown as NormalizedMessage;
}

function cardEvent(value: Record<string, unknown>): CardActionEvent {
  return {
    action: { value },
    chatId: 'chat-1',
    messageId: 'om-card',
    operator: {
      openId: 'ou-user',
      name: 'User',
    },
  } as unknown as CardActionEvent;
}

function lastMarkdown(channel: FakeChannel): string {
  const content = channel.sent.at(-1)?.content as { markdown?: unknown } | undefined;
  expect(content?.markdown).toBeTypeOf('string');
  return content?.markdown as string;
}

function lastContent(channel: FakeChannel): Record<string, unknown> {
  const content = channel.sent.at(-1)?.content;
  expect(content).toBeTypeOf('object');
  return content as Record<string, unknown>;
}

function lastContentString(channel: FakeChannel): string {
  return JSON.stringify(lastContent(channel));
}

function resumeNonce(markdown: string): string {
  const match = markdown.match(/\/resume use ([a-f0-9-]+)/);
  const nonce = match?.[1];
  expect(nonce).toBeTypeOf('string');
  if (!nonce) throw new Error('missing resume nonce');
  return nonce;
}

function resumeArgsFromCard(card: unknown): string[] {
  const out: string[] = [];
  const visit = (value: unknown): void => {
    if (!value || typeof value !== 'object') return;
    const record = value as Record<string, unknown>;
    const action = record.value as Record<string, unknown> | undefined;
    if (action?.cmd === 'resume.use' && typeof action.arg === 'string') out.push(action.arg);
    for (const child of Object.values(record)) {
      if (Array.isArray(child)) child.forEach(visit);
      else visit(child);
    }
  };
  visit(card);
  return out;
}

function codexThread(
  threadId: string,
  preview: string,
  updatedAtMs: number,
): CodexThreadHistoryEntry {
  return {
    threadId,
    sessionId: threadId,
    preview,
    cwd: '/tmp/workspace',
    createdAtMs: updatedAtMs - 1000,
    updatedAtMs,
    source: 'exec',
  };
}
