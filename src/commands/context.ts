import { defaultWorkspaceFor } from '../agent/state-layout';
import { dirname } from 'node:path';
import { resolveAppPaths } from '../config/app-paths';
import { reply } from './presentation';
import type { CommandContext, PendingCancellation } from './types';

export function effectiveWorkspaceCwd(ctx: CommandContext): string | undefined {
  return ctx.workspaces.cwdFor(ctx.scope) ??
    defaultWorkspaceFor(ctx.controls.profileConfig, ctx.agentKind);
}

export async function cancelPendingInput(
  ctx: CommandContext,
  scope = ctx.scope,
): Promise<PendingCancellation> {
  try {
    // Without live channel controls, intake still owns local queue cleanup.
    // Once delegated, even a failed cancellation must not trigger a second,
    // unguarded cut after the handler has awaited persistence or a reply.
    if (ctx.controls.channel && scope === ctx.scope) ctx.pendingInputHandled = true;
    const dropped = await ctx.controls.channel?.cancelPendingInput(scope) ?? 0;
    await ctx.controls.channel?.flushPendingInput();
    return dropped;
  } catch (error) {
    await reply(ctx, '暂时无法确认原任务已停止、排队消息已取消。请稍后重试。');
    throw error;
  }
}

/**
 * Drops everything in flight for the scope before its session or workspace
 * changes: side questions, workflow bindings, queued input and the active
 * run. Returns whether a run was interrupted.
 */
export async function abandonScopeWork(ctx: CommandContext): Promise<boolean> {
  ctx.controls.channel?.btw.reset(ctx.scope);
  ctx.controls.channel?.workflow()?.invalidate(ctx.scope);
  await cancelPendingInput(ctx);
  return ctx.activeRuns.interrupt(ctx.scope);
}

export function commandProfilePaths(ctx: CommandContext) {
  return resolveAppPaths({
    rootDir: dirname(ctx.controls.configPath),
    profile: ctx.controls.profile,
  });
}
