import { describe, expect, it, vi } from 'vitest';
import { tryHandleCommand, runCommandHandler, type CommandContext } from '../../../src/commands';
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

  it('rotates refresh button callback payload on every in-place refresh so repeated clicks do not collide in SDK dedup', async () => {
    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(1_700_007_300_000);
    try {
      const activeRuns = new ActiveRuns();
      const run = makeRun('run-repeat-refresh');
      const handle = activeRuns.register('oc_chat:omt_topic', run);
      handle.progress = new RunProgressTracker({
        runId: 'run-repeat-refresh',
        scopeId: 'oc_chat:omt_topic',
        agentId: 'agy',
        agentName: 'Antigravity CLI',
        startedAt: 1_700_007_200_000,
      });

      const extractRefreshValue = (card: object): Record<string, unknown> => {
        const elements = (card as { body: { elements: Array<{ tag?: string; columns?: Array<{ elements: Array<{ name?: string; behaviors?: Array<{ value?: Record<string, unknown> }> }> }> }> } }).body.elements;
        const columnSet = elements.find((el) => el.tag === 'column_set');
        const button = columnSet?.columns?.flatMap((c) => c.elements).find((el) => el.name === 'refresh_progress');
        return button?.behaviors?.[0]?.value ?? {};
      };

      const dedupKey = (messageId: string, value: Record<string, unknown>): string => {
        const serialized = JSON.stringify(value).slice(0, 128);
        return `card:${messageId}:ou_user:button|refresh_progress||${serialized}`;
      };

      const ctx = makeCtx({ activeRuns });
      await expect(tryHandleCommand(ctx)).resolves.toBe(true);
      const initialCard = vi.mocked(ctx.channel.sendCard).mock.calls[0]![1] as object;
      const initialVal = extractRefreshValue(initialCard);

      const refreshCtx = makeCtx({
        activeRuns,
        fromCardAction: true,
        msg: { ...ctx.msg, messageId: 'om_card' },
      });
      await expect(runCommandHandler('progress', 'refresh', refreshCtx)).resolves.toBe(true);
      await expect(runCommandHandler('progress', 'refresh', refreshCtx)).resolves.toBe(true);
      await expect(runCommandHandler('progress', 'refresh', refreshCtx)).resolves.toBe(true);

      const updatedValues = vi.mocked(refreshCtx.channel.updateCard).mock.calls.map(
        ([, card]) => extractRefreshValue(card as object),
      );
      const allValues = [initialVal, ...updatedValues];
      const keys = allValues.map((v) => dedupKey('om_card', v));

      expect(allValues.every((v) => v.cmd === 'progress.refresh' && typeof v.v === 'string')).toBe(true);
      expect(new Set(keys).size).toBe(4);
    } finally {
      nowSpy.mockRestore();
    }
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
