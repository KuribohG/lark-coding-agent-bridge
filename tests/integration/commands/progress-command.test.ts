import { describe, expect, it, vi } from 'vitest';
import { tryHandleCommand, runCommandHandler, type CommandContext } from '../../../src/commands';
import { createLarkCommandChannel } from '../../../src/channels/lark/command-channel';
import { findCommand } from '../../../src/commands/catalog';
import { isProgressCommandTopicMessage } from '../../../src/channels/lark/run';
import { createDefaultProfileConfig } from '../../../src/config/profile-schema';
import { ActiveRuns } from '../../../src/runtime/active-runs';
import { RunProgressTracker } from '../../../src/runtime/run-progress';
import type { AgentRun } from '../../../src/agent/types';

function makeRun(runId: string): AgentRun {
  return {
    runId,
    events: { async *[Symbol.asyncIterator]() {} },
    capabilities: { finalAnswer: 'separate-event', input: 'unsupported' },
    stop: vi.fn(async () => {}),
    waitForExit: async () => true,
  };
}

function makeCtx(overrides: Partial<CommandContext> = {}): CommandContext {
  const activeRuns = overrides.activeRuns ?? new ActiveRuns();
  return {
    msg: {
      content: '/progress',
      senderId: 'ou_user',
      chatId: 'oc_chat',
      messageId: 'om_msg_1',
      threadId: 'omt_topic',
      chatType: 'group',
    },
    channel: {
      send: vi.fn(async () => ({ messageId: 'om_sent' })),
      sendCard: vi.fn(async () => ({ messageId: 'om_card', cardId: 'card_1' })),
      updateCard: vi.fn(async () => {}),
    },
    chatMode: 'topic',
    scope: 'oc_chat:omt_topic',
    activeRuns,
    agent: { id: 'codex', displayName: 'Codex' },
    agentKind: 'codex',
    controls: {
      profile: 'codex',
      profileConfig: createDefaultProfileConfig({
        agentKind: 'claude',
        accounts: { app: { id: 'cli_test', secret: '${TEST_SECRET}', tenant: 'feishu' } },
      }),
      botOwnerId: 'ou_owner',
      ownerRefreshState: 'ok',
    },
    ...overrides,
  } as unknown as CommandContext;
}

describe('/progress command', () => {
  it('declares pending=preserve and user access in catalog', () => {
    expect(findCommand('progress')).toMatchObject({
      name: 'progress',
      access: 'user',
      pending: 'preserve',
    });
  });

  it('sends a live CardKit 2.0 progress card without disturbing the active run', async () => {
    const activeRuns = new ActiveRuns();
    const run = makeRun('run-active-1');
    const handle = activeRuns.register('oc_chat:omt_topic', run);
    const tracker = new RunProgressTracker({
      runId: 'run-active-1',
      scopeId: 'oc_chat:omt_topic',
      agentId: 'codex',
      agentName: 'Codex',
      model: 'gpt-6-astra',
      startedAt: Date.now() - 3_600_000,
    });
    tracker.observe({ type: 'text', delta: '已完成 RTL 综合，正在跑时序分析。' });
    tracker.observe({ type: 'tool_use', id: 'c1', name: 'command_execution', input: { command: 'make sta' } });
    handle.progress = tracker;

    const ctx = makeCtx({ activeRuns });
    await expect(tryHandleCommand(ctx)).resolves.toBe(true);

    expect(ctx.channel.sendCard).toHaveBeenCalledOnce();
    const [chatId, card, opts] = vi.mocked(ctx.channel.sendCard).mock.calls[0]!;
    expect(chatId).toBe('oc_chat');
    expect(opts).toEqual({ replyTo: 'om_msg_1', replyInThread: true });
    expect(JSON.stringify(card)).toContain('已完成 RTL 综合，正在跑时序分析。');
    expect(JSON.stringify(card)).toContain('make sta');
    expect(run.stop).not.toHaveBeenCalled();
    expect(activeRuns.get('oc_chat:omt_topic')).toBe(handle);
  });

  it('updates card in place on refresh button click and falls back to sendCard if updateCard fails', async () => {
    const activeRuns = new ActiveRuns();
    const run = makeRun('run-refresh');
    const handle = activeRuns.register('oc_chat:omt_topic', run);
    handle.progress = new RunProgressTracker({
      runId: 'run-refresh',
      scopeId: 'oc_chat:omt_topic',
      agentId: 'agy',
      agentName: 'Antigravity CLI',
      startedAt: Date.now() - 120_000,
    });

    const ctx = makeCtx({ activeRuns, fromCardAction: true });
    await expect(runCommandHandler('progress', 'refresh', ctx)).resolves.toBe(true);
    expect(ctx.channel.updateCard).toHaveBeenCalledWith('om_msg_1', expect.objectContaining({ schema: '2.0' }));
    expect(ctx.channel.sendCard).not.toHaveBeenCalled();

    vi.mocked(ctx.channel.updateCard).mockRejectedValueOnce(new Error('card expired'));
    await expect(runCommandHandler('progress', 'refresh', ctx)).resolves.toBe(true);
    expect(ctx.channel.sendCard).toHaveBeenCalledOnce();
  });

  it.each([true, false])('does not switch form after an ambiguous send (CardKit available=%s)', async available => {
    const channel = {
      async createCard() {
        if (!available) throw new Error('CardKit unavailable');
        return { cardId: 'card_1' };
      },
      send: vi.fn().mockRejectedValue(new Error('timeout')),
    };
    const ctx = makeCtx({ channel: createLarkCommandChannel(channel as never) });
    await expect(tryHandleCommand(ctx)).resolves.toBe(true);
    expect(channel.send).toHaveBeenCalledOnce();
  });

  it('falls back to raw card and plain markdown when sendCard and raw card sends fail', async () => {
    const ctx = makeCtx();
    vi.mocked(ctx.channel.sendCard).mockRejectedValueOnce(new Error('cardkit failed'));
    vi.mocked(ctx.channel.send).mockRejectedValueOnce(new Error('raw card failed'));

    await expect(tryHandleCommand(ctx)).resolves.toBe(true);
    expect(ctx.channel.send).toHaveBeenCalledTimes(2);
    expect(ctx.channel.send).toHaveBeenLastCalledWith(
      'oc_chat',
      { markdown: expect.stringContaining('没有正在运行的任务') },
      { replyTo: 'om_msg_1', replyInThread: true },
    );
  });

  it('filters user /progress commands from topic context without dropping other bots or normal messages', () => {
    expect(isProgressCommandTopicMessage({ senderType: 'user', content: '/progress' }, 'Agent小助手')).toBe(true);
    expect(isProgressCommandTopicMessage({ senderType: 'user', content: '@Agent小助手 /progress' }, 'Agent小助手')).toBe(true);
    expect(isProgressCommandTopicMessage({ senderType: 'user', content: '@_user_1 /progress' }, 'Agent小助手')).toBe(true);
    expect(isProgressCommandTopicMessage({ senderType: 'user', content: '@其他机器人 /progress' }, 'Agent小助手')).toBe(false);
    expect(isProgressCommandTopicMessage({ senderType: 'user', content: '请帮我看下 /progress 的日志' }, 'Agent小助手')).toBe(false);
    expect(isProgressCommandTopicMessage({ senderType: 'bot', content: '/progress' }, 'Agent小助手')).toBe(false);
  });
});
