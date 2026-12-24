import type { LarkChannel, NormalizedMessage, ResourceDescriptor } from '@larksuite/channel';
import { supportsRunInput } from '../../agent/execution';
import type { MediaCache, MediaLease } from '../../media/cache';
import { downloadFailureNotice, runMedia } from './attachments';
import type { AgentAdapter } from '../../agent/types';
import type { ChatModeCache } from './chat-mode-cache';
import { CotPublisher, type CotClient } from './cot';
import { FollowupPersistenceError, type FollowupRecorder, type FollowupRouter } from '../../runtime/followup';
import { MAX_PENDING_CHARS_PER_SCOPE, nextArrivalSequence, type PendingMessage, type PendingQueue } from './pending-queue';
import { fetchQuotedContext } from './quote';
import { createLarkCommandChannel } from './command-channel';
import type { LarkUserReads } from './user-read';
import { commandSessionCatalogIdentity } from './session-catalog-identity';
import { tryHandleCommand, type CommandContext, type Controls } from '../../commands';
import { findCommand } from '../../commands/catalog';
import type { AgentKind } from '../../config/profile-schema';
import {
  getCotMessages,
  getMessageDebounceMs,
} from '../../config/schema';
import { log } from '../../core/logger';
import { canUseDm, canUseGroup, requireMentionForChat } from '../../policy/access';
import type { ActiveRuns } from '../../runtime/active-runs';
import type { ProcessPool } from '../../runtime/process-pool';
import type { RunExecutor } from '../../runtime/run-executor';
import type { SessionCatalog } from '../../session/catalog';
import type { SessionStore } from '../../session/store';
import type { WorkspaceStore } from '../../workspace/store';

import { buildPrompt, replyQuoteTargetForMessage } from './prompt';
import type { UserQuestions } from './question-cards';

/** Rich-text normalization can leave a displayed @name before a command. */
function commandContent(msg: NormalizedMessage, botOpenId: string | undefined): string {
  if (!botOpenId) return msg.content;
  const prefixes = (msg.mentions ?? []).filter(mention => mention.openId === botOpenId)
    .flatMap(mention => [mention.key, ...(mention.name ? [`@${mention.name}`] : [])])
    .filter(Boolean).sort((a, b) => b.length - a.length);
  let content = msg.content.trimStart();
  let removed = false;
  for (;;) {
    const prefix = prefixes.find(value => content.startsWith(value) && /^(?:\s|\/|$)/.test(content.slice(value.length)));
    if (!prefix) break;
    content = content.slice(prefix.length).trimStart();
    removed = true;
  }
  // Only a real mention of this bot can expose a leading slash command.
  // Ordinary prompts and mentions of other people/bots keep their content.
  return removed && content.startsWith('/') ? content : msg.content;
}

async function sendNonAllowedGroupHint(
  channel: LarkChannel,
  chatId: string,
  replyToMessageId: string,
): Promise<void> {
  const text =
    '当前群尚未加入响应列表，所以 bot 不会处理消息。\n' +
    'Bot owner/管理员可在本群发 /invite group 加入白名单。';
  try {
    await channel.send(chatId, { text }, { replyTo: replyToMessageId });
  } catch {
    await channel.send(chatId, { text });
  }
}

/**
 * The SDK (@larksuite/channel >= 0.4.1) normalizes a merge_forward whose
 * sub-messages it could not fetch — after its own retries — to this exact
 * sentinel, rather than the empty `<forwarded_messages/>` it emits for a
 * genuinely empty forward. Distinguishing the two is the whole point of that
 * fix: pre-0.4.1 a transient Feishu 5xx/timeout on `im.v1.message.get` was
 * silently indistinguishable from empty, so the agent saw an empty forward and
 * replied "转发内容是空的，请重新转发一次".
 */
const FORWARD_FETCH_FAILED_CONTENT = '<forwarded_messages status="fetch_failed"/>';

/** True when a message is a merge_forward the SDK failed to fetch (see above). */
function isForwardFetchFailed(msg: NormalizedMessage): boolean {
  return (
    msg.rawContentType === 'merge_forward' &&
    msg.content.trim() === FORWARD_FETCH_FAILED_CONTENT
  );
}

/**
 * A supplement may ride the active turn when it carries no resources, or only
 * images: Codex and Pi attach them to the turn natively, and every other agent can
 * read the cached path listed in the prompt. Files, audio, video and stickers
 * keep their place in the queue.
 */
function isSteerableSupplement(resources: readonly ResourceDescriptor[]): boolean {
  return resources.every((resource) => resource.type === 'image');
}

async function resolveSteerAttachments(
  media: MediaCache,
  controls: Controls,
  msg: NormalizedMessage,
  lease: MediaLease | undefined,
) {
  if (msg.resources.length === 0) return [];
  const attachments = await media.resolve(
    msg.resources.map((resource) => ({ messageId: msg.messageId, resource })),
    controls.profileConfig.attachments,
    lease,
  );
  if (attachments.length > 0) log.info('media', 'resolved-followup', { count: attachments.length });
  return attachments;
}

async function sendForwardFetchFailedHint(
  channel: LarkChannel,
  chatId: string,
  replyToMessageId: string,
): Promise<void> {
  const text =
    '这条合并转发的内容没能从飞书拉取到（上游超时/网络抖动，已自动重试仍失败），' +
    '所以我没收到里面的消息。麻烦稍后重新转发一次。';
  try {
    await channel.send(chatId, { text }, { replyTo: replyToMessageId });
  } catch {
    await channel.send(chatId, { text });
  }
}

interface IntakeDeps {
  followups: FollowupRouter;
  /** A follow-up accepted into the active run becomes part of its input. */
  recordFollowup?(scope: string, message: NormalizedMessage): FollowupRecorder | undefined;
  userQuestions?: UserQuestions;
  channel: LarkChannel;
  media: MediaCache;
  resolveAgent(scope: string): AgentAdapter;
  resolveAgentKind(scope: string): AgentKind;
  sessions: SessionStore;
  sessionCatalog?: SessionCatalog;
  workspaces: WorkspaceStore;
  activeRuns: ActiveRuns;
  pending: PendingQueue;
  msg: NormalizedMessage;
  controls: Controls;
  chatModeCache: ChatModeCache;
  executor: RunExecutor;
  pool: ProcessPool;
  cotClient: CotClient;
  preparedCots: Map<string, CotPublisher>;
  /** User-identity fallback for read-only IM calls (see `user-read.ts`). */
  userReads?: LarkUserReads;
}

export async function intakeMessage(deps: IntakeDeps): Promise<void> {
  const presentationVersion = deps.userQuestions?.presentationVersion;
  const {
    channel,
    media,
    resolveAgent,
    resolveAgentKind,
    sessions,
    sessionCatalog,
    workspaces,
    activeRuns,
    pending,
    msg,
    controls,
    chatModeCache,
    executor,
    pool,
    cotClient,
    preparedCots,
    userReads,
  } = deps;
  const arrivalSequence = nextArrivalSequence();
  const preview = msg.content.length > 80 ? `${msg.content.slice(0, 80)}…` : msg.content;
  const { scope, threadId, mode: chatMode } = await chatModeCache.resolveScope(channel, msg);
  let emsg: PendingMessage = { ...msg, threadId, arrivalSequence };
  if (emsg.content.length > MAX_PENDING_CHARS_PER_SCOPE) {
    log.warn('intake', 'message-too-large', {
      scope,
      msgId: emsg.messageId,
      chars: emsg.content.length,
    });
    await channel.send(emsg.chatId, {
      markdown: `这条消息正文过长（${emsg.content.length} 字符），超过单条约 200k 字符的安全上限，未提交给 Agent。请拆分后重试。`,
    }, {
      replyTo: emsg.messageId,
      ...(chatMode === 'topic' ? { replyInThread: true } : {}),
    });
    return;
  }
  log.info('intake', 'enter', {
    scope,
    chatType: msg.chatType,
    chatMode,
    threadId,
    msgId: msg.messageId,
    sender: msg.senderId,
    preview,
    resources: msg.resources.length,
  });

  const accessDecision =
    msg.chatType === 'p2p'
      ? canUseDm(controls.profileConfig, controls, msg.senderId)
      : canUseGroup(controls.profileConfig, controls, msg.chatId, msg.senderId);
  if (!accessDecision.ok) {
    log.info('intake', 'skip-not-allowed-user', {
      scope,
      sender: msg.senderId.slice(-6),
      reason: accessDecision.reason,
    });
    if (msg.chatType !== 'p2p' && accessDecision.reason === 'denied-chat' && msg.mentionedBot) {
      void sendNonAllowedGroupHint(channel, msg.chatId, msg.messageId).catch((err) =>
        log.warn('intake', 'non-allowed-hint-failed', { err: String(err) }),
      );
    }
    return;
  }

  // Group-mention policy. p2p is always unrestricted; in groups (regular and
  // topic) we drop messages that don't @bot when the user has opted into the
  // quiet-by-default behavior. A per-chat override (set from /config's group
  // picker) takes priority over the global setting, so one group can respond
  // to everything while others stay @-only (or vice versa). Slash commands are
  // NOT exempt — the user chose strict mode so the group stays uniformly quiet
  // unless mentioned. @全员 is already filtered by SDK
  // (`respondToMentionAll: false`), so any event reaching here is either
  // targeted or undirected chatter.
  if (
    msg.chatType !== 'p2p' &&
    requireMentionForChat(controls.profileConfig, controls.cfg, msg.chatId) &&
    !msg.mentionedBot
  ) {
    log.info('intake', 'skip-no-mention', { scope, chatType: msg.chatType });
    return;
  }

  // A merge_forward whose sub-messages the SDK could not fetch (transient
  // upstream failure, already retried inside @larksuite/channel) arrives as the
  // fetch_failed sentinel. Feeding it to the agent would read as an empty
  // forward, so surface a recoverable hint and skip the run — the user can
  // resend once the upstream recovers.
  if (isForwardFetchFailed(emsg)) {
    log.warn('intake', 'forward-fetch-failed', {
      scope,
      msgId: emsg.messageId,
      chatType: emsg.chatType,
    });
    await sendForwardFetchFailedHint(channel, emsg.chatId, emsg.messageId).catch((err) =>
      log.warn('intake', 'forward-fetch-failed-hint-failed', { err: String(err) }),
    );
    return;
  }

  const scopeAgentKind = resolveAgentKind(scope);
  const scopeAgent = resolveAgent(scope);
  const commandText = commandContent(emsg, channel.botIdentity?.openId);
  const commandCtx: CommandContext = {
    channel: createLarkCommandChannel(channel, userReads),
    msg: { ...emsg, content: commandText },
    scope,
    chatMode,
    sessions,
    workspaces,
    agent: scopeAgent,
    agentKind: scopeAgentKind,
    activeRuns,
    sessionCatalog,
    sessionCatalogIdentity: await commandSessionCatalogIdentity({
      msg: emsg,
      scope,
      mode: chatMode,
      workspaces,
      controls,
      access: accessDecision,
      agentKind: scopeAgentKind,
    }),
    runExecutor: executor,
    processPool: pool,
    controls,
  };
  const handled = await tryHandleCommand(commandCtx);
  let commandFollowUp = false;
  if (handled) {
    const name = commandText.trim().split(/\s+/)[0];
    const definition = controls.commands?.find(name ?? '') ?? findCommand(name ?? '');
    const dropped = definition?.pending === 'preserve' || commandCtx.pendingInputHandled ? [] : pending.cancel(scope);
    if (dropped.length > 0) {
      const preparedCot = preparedCots.get(scope);
      preparedCots.delete(scope);
      void preparedCot?.finish('cancelled');
      await pending.flushPersistence();
    }
    if (commandCtx.followUpPrompt) {
      commandFollowUp = true;
      emsg = { ...emsg, content: commandCtx.followUpPrompt };
      log.info('intake', 'command-followup', {
        scope,
        msgId: emsg.messageId,
        chars: emsg.content.length,
      });
    } else {
      log.info('intake', 'command', { scope, droppedPending: dropped.length });
      return;
    }
  }

  // The other connection can finish a turn while this callback is resolving
  // permissions. Check before steering and again after asynchronous preparation.
  if (pending.wasSettled(scope, emsg)) return;
  const wasBusy = pending.isBlocked(scope) || Boolean(activeRuns.get(scope));
  if (!commandFollowUp && emsg.resources.length === 0 && deps.userQuestions) {
    const status = await deps.userQuestions.answerWithText({
      scope, senderId: emsg.senderId, text: emsg.content, presentationVersion, messageId: emsg.messageId,
      resolveIdentity: () => commandSessionCatalogIdentity({ msg: emsg, scope, mode: chatMode, workspaces, controls,
        access: accessDecision, agentKind: scopeAgentKind }),
    });
    if (status) {
      await channel.send(emsg.chatId, { markdown: status }, { replyTo: emsg.messageId,
        ...(chatMode === 'topic' ? { replyInThread: true } : {}) });
      return;
    }
  }
  const active = activeRuns.get(scope);
  const lease = active && runMedia.get(active);
  if (!commandFollowUp && isSteerableSupplement(emsg.resources) && supportsRunInput(active?.run)
    && (emsg.resources.length === 0 || lease)) {
    let failureNotice: string | undefined;
    const result = await deps.followups.deliver({
      scope, messageId: emsg.messageId, activeRuns, record: deps.recordFollowup?.(scope, emsg),
      prepare: async () => {
        const attachments = await resolveSteerAttachments(media, controls, emsg, lease);
        failureNotice = downloadFailureNotice(attachments);
        const images = attachments
          .filter((attachment) => attachment.kind === 'image' && attachment.decision === 'accepted')
          .map((attachment) => attachment.absPath);
        const target = replyQuoteTargetForMessage(emsg, chatMode);
        const quote = target ? await fetchQuotedContext(channel, target, { reads: userReads }) : undefined;
        return {
          text: buildPrompt([emsg], attachments, quote ? [quote] : [], [],
            [
              '这是用户在当前任务执行期间发来的补充消息。请结合原任务处理；消息未明确取消原目标时继续保留原目标。',
              ...(target && !quote
                ? ['用户引用的消息未能从飞书读取；不要猜测其内容，如上下文不足请明确说明。']
                : []),
            ]),
          ...(images.length > 0 ? { images } : {}),
        };
      },
    }).catch(error => {
      if (error instanceof FollowupPersistenceError) return error;
      throw error;
    });
    if (result !== 'queued') {
      const status = result instanceof FollowupPersistenceError ? result.message
        : result === 'accepted' ? '已送入当前任务，等待模型处理。'
        : result === 'cancelled' ? '当前任务已收到停止请求，这条补充不会另起任务执行。'
        : '未收到当前任务的接收确认，暂时无法确定这条补充是否送达。为避免重复执行，没有自动重发。';
      const markdown = failureNotice ? `${status}\n\n${failureNotice}` : status;
      await channel.send(emsg.chatId, { markdown }, { replyTo: emsg.messageId,
        ...(chatMode === 'topic' ? { replyInThread: true } : {}) });
      return;
    }
  }
  if (pending.wasSettled(scope, emsg)) return;
  let preparedCot = preparedCots.get(scope);
  if (!wasBusy && getCotMessages(controls.cfg) !== 'off') {
    if (!preparedCot) {
      preparedCot = new CotPublisher({
        client: cotClient,
        chatId: emsg.chatId,
        originMessageId: emsg.messageId,
      });
      preparedCots.set(scope, preparedCot);
      // The native COT bubble is the first visible acknowledgement. Start it
      // as soon as the message passes access/mention/command gates, in
      // parallel with the debounce and agent preparation rather than after
      // the run has already been submitted.
      void preparedCot.prepare();
    }
  }
  const size = pending.push(scope, emsg);
  if (size === undefined) {
    if (preparedCot) {
      preparedCots.delete(scope);
      void preparedCot.finish('cancelled');
    }
    await channel.send(emsg.chatId, {
      markdown: '当前话题的待处理队列已满，这条消息没有入队。请等待现有任务结束，或发送 /stop 清空后重试。',
    }, {
      replyTo: emsg.messageId,
      ...(chatMode === 'topic' ? { replyInThread: true } : {}),
    });
    return;
  }
  if (wasBusy) {
    await pending.flushPersistence();
    await channel.send(emsg.chatId, { markdown: '已排队，将在当前任务结束后处理；/stop 会同时取消排队消息。' }, {
      replyTo: emsg.messageId, ...(chatMode === 'topic' ? { replyInThread: true } : {}),
    });
  }
  log.info('intake', 'queued', {
    scope,
    queueSize: size,
    debounceMs: getMessageDebounceMs(controls.cfg),
    cotPrepared: Boolean(preparedCot),
  });
}
