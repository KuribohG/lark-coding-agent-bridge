import { progressCard, progressFallbackText, type ProgressCardInput } from '../card/progress-card';
import { log } from '../core/logger';
import type { RunHandle } from '../runtime/active-runs';
import type { RunProgressSnapshot } from '../runtime/run-progress';
import { commandReplyOptions, reply } from './presentation';
import type { CommandContext } from './types';

let refreshTokenCounter = 0;

function nextRefreshToken(now: number): string {
  refreshTokenCounter += 1;
  return `${now}-${refreshTokenCounter}`;
}

export async function handleProgress(args: string, ctx: CommandContext): Promise<void> {
  const now = Date.now();
  const activeHandle = ctx.activeRuns.get(ctx.scope);
  const active = activeHandle ? snapshotActiveHandle(activeHandle, ctx, now) : undefined;
  const recent = active ? undefined : ctx.activeRuns.lastProgress?.(ctx.scope);
  const input: ProgressCardInput = {
    active,
    recent,
    scope: ctx.scope,
    chatMode: ctx.chatMode,
    now,
    refreshToken: nextRefreshToken(now),
  };
  const card = progressCard(input);

  if (ctx.fromCardAction && args.trim() === 'refresh' && typeof ctx.channel.updateCard === 'function') {
    try {
      await ctx.channel.updateCard(ctx.msg.messageId, card);
      return;
    } catch (err) {
      log.warn('progress', 'refresh-update-fallback', {
        scope: ctx.scope,
        messageId: ctx.msg.messageId,
        err: err instanceof Error ? err.message : String(err),
      });
    }
  }

  await sendProgressCard(ctx, card, input);
}

async function sendProgressCard(
  ctx: CommandContext,
  card: object,
  input: ProgressCardInput,
): Promise<void> {
  const opts = commandReplyOptions(ctx);
  if (typeof ctx.channel.sendCard === 'function') {
    try {
      await ctx.channel.sendCard(ctx.msg.chatId, card, opts);
      return;
    } catch (err) {
      log.warn('progress', 'send-card-fallback', {
        scope: ctx.scope,
        err: err instanceof Error ? err.message : String(err),
      });
    }
  }
  try {
    await ctx.channel.send(ctx.msg.chatId, { card }, opts);
  } catch (err) {
    log.warn('progress', 'send-raw-card-fallback', {
      scope: ctx.scope,
      err: err instanceof Error ? err.message : String(err),
    });
    await reply(ctx, progressFallbackText(input));
  }
}

function snapshotActiveHandle(
  handle: RunHandle,
  ctx: CommandContext,
  now: number,
): RunProgressSnapshot {
  if (handle.progress) {
    return handle.progress.snapshot(now, { stopping: handle.interrupted });
  }
  return {
    runId: handle.run.runId,
    scopeId: ctx.scope,
    agentId: ctx.agent.id,
    agentName: ctx.agent.displayName,
    ...(handle.modelSettings?.model ? { model: handle.modelSettings.model } : {}),
    ...(handle.modelSettings?.reasoningEffort ? { reasoningEffort: handle.modelSettings.reasoningEffort } : {}),
    startedAt: now,
    lastEventAt: now,
    snapshotAt: now,
    phase: handle.interrupted ? 'finishing' : 'starting',
    toolTotal: 0,
    toolCompleted: 0,
    toolFailed: 0,
    textSegments: 0,
    retryCount: 0,
    inFlightTools: [],
    recentTools: [],
    tasks: [],
    recentTexts: [],
    recentNotices: [],
  };
}
