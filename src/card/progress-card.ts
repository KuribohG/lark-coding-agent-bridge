import { deepMaskEmails, maskEmails } from './mask-email';
import { toolHeaderText } from './tool-render';
import type {
  ActiveToolProgress,
  CompletedToolProgress,
  ProgressPhase,
  ProgressTaskEntry,
  RunProgressSnapshot,
} from '../runtime/run-progress';
import { retryStatus } from '../runtime/run-state';

const SILENT_WARNING_MS = 5 * 60_000;
const RECENT_TOOLS_LIMIT = 5;
const RECENT_TEXT_DISPLAY_CHARS = 320;
const THINKING_DISPLAY_CHARS = 280;

export interface ProgressCardInput {
  active?: RunProgressSnapshot;
  recent?: RunProgressSnapshot;
  scope: string;
  chatMode: 'p2p' | 'group' | 'topic';
  now?: number;
  /**
   * Per-render token embedded in callback button payloads so repeated clicks
   * after in-place card updates are not dropped by the Lark channel SDK's
   * card-action dedup cache (which keys on messageId + operator + value).
   */
  refreshToken?: string;
}

export function progressCard(input: ProgressCardInput): object {
  const now = input.now ?? Date.now();
  const refreshToken = input.refreshToken ?? String(now);
  const active = input.active;

  if (!active) {
    return deepMaskEmails(buildIdleCard(input.recent, now, refreshToken));
  }

  const elapsedMs = Math.max(0, now - active.startedAt);
  const silentMs = Math.max(0, now - active.lastEventAt);
  const template = headerTemplate(active, silentMs);
  const subtitle = `${phaseShortLabel(active.phase)} · 已耗时 ${formatDuration(elapsedMs)} · 工具 ${active.toolTotal} 次`;

  const elements: object[] = [];

  // 1. Overview metadata
  const overviewLines = [
    `**状态**：${phaseLabel(active)}`,
    `**引擎**：${escapeMd(formatAgentModel(active))}`,
    `**耗时**：已运行 ${formatDuration(elapsedMs)} · 距上次活动 ${formatSilentAge(silentMs)}${silentMs >= SILENT_WARNING_MS ? ' ⚠️' : ''}`,
    `**工具**：${formatToolCounts(active)}`,
    ...(active.usage ? formatUsageLines(active) : []),
  ];
  elements.push({ tag: 'markdown', content: overviewLines.join('\n') });

  // 2. Active in-flight tools / retry / waiting input
  const currentLines: string[] = [];
  if (active.activeRetry) {
    currentLines.push(retryStatus({
      type: 'retry',
      attempt: active.activeRetry.attempt,
      maxAttempts: active.activeRetry.maxAttempts,
      delayMs: active.activeRetry.delayMs,
      failureKind: active.activeRetry.failureKind,
    }));
  }
  if (active.waitingQuestion) {
    currentLines.push(`❓ 等待用户回复：${escapeMd(active.waitingQuestion)}`);
  }
  for (const tool of active.inFlightTools) {
    currentLines.push(formatActiveToolLine(tool, now));
  }
  if (currentLines.length > 0) {
    elements.push({ tag: 'hr' });
    elements.push({
      tag: 'markdown',
      content: ['**正在执行**', ...currentLines].join('\n'),
    });
  }

  // 2.5 Native background tasks / subagents (Claude / Antigravity)
  if (active.tasks.length > 0) {
    elements.push({ tag: 'hr' });
    const recentTasks = active.tasks.slice(-RECENT_TOOLS_LIMIT);
    const lines = recentTasks.map(formatTaskLine);
    elements.push({
      tag: 'markdown',
      content: [`**后台 / 子任务（${active.tasks.length}）**`, ...lines].join('\n'),
    });
  }

  // 3. Recent commentary segments (or latest thinking excerpt when no commentary yet)
  if (active.recentTexts.length > 0) {
    elements.push({ tag: 'hr' });
    const textLines = active.recentTexts.map(entry =>
      `- [${formatClockHm(entry.at)}] ${truncateBlock(entry.text, RECENT_TEXT_DISPLAY_CHARS)}`,
    );
    elements.push({
      tag: 'markdown',
      content: ['**最近阶段说明**', ...textLines].join('\n'),
    });
  } else if (active.thinkingPreview) {
    elements.push({ tag: 'hr' });
    elements.push({
      tag: 'markdown',
      content: `**最近思考**\n${truncateBlock(active.thinkingPreview, THINKING_DISPLAY_CHARS)}`,
    });
  }

  // 4. Recent completed / failed tools
  if (active.recentTools.length > 0) {
    elements.push({ tag: 'hr' });
    const recentSlice = active.recentTools.slice(-RECENT_TOOLS_LIMIT);
    const lines = recentSlice.map(formatCompletedToolLine);
    elements.push({
      tag: 'markdown',
      content: [`**最近完成工具（最近 ${recentSlice.length} 条）**`, ...lines].join('\n'),
    });
  }

  // 5. Recent status notices (e.g. context compaction, MCP / retry warnings)
  if (active.recentNotices.length > 0) {
    elements.push({ tag: 'hr' });
    const lines = active.recentNotices.map(notice =>
      `- [${formatClockHm(notice.at)}] ${escapeMd(notice.content)}`,
    );
    elements.push({
      tag: 'markdown',
      content: ['**状态提示**', ...lines].join('\n'),
    });
  }

  // 6. Footer & action buttons
  elements.push({ tag: 'hr' });
  elements.push({
    tag: 'markdown',
    text_size: 'notation',
    content: `<font color='grey'>快照于 ${formatClockHms(now)} · 只读查看，不影响当前任务运行</font>`,
  });
  elements.push(actionButtons(refreshToken));

  return deepMaskEmails({
    schema: '2.0',
    config: {
      update_multi: true,
      summary: { content: `任务进度：${subtitle}` },
    },
    header: {
      title: { tag: 'plain_text', content: '📈 任务实时进度' },
      subtitle: { tag: 'plain_text', content: subtitle },
      template,
    },
    body: { elements },
  });
}

export function progressFallbackText(input: ProgressCardInput): string {
  const now = input.now ?? Date.now();
  const active = input.active;
  if (!active) {
    if (!input.recent) return '当前会话没有正在运行的任务。';
    const endedAge = formatDuration(Math.max(0, now - (input.recent.endedAt ?? input.recent.lastEventAt)));
    const runDur = formatDuration(Math.max(0, (input.recent.endedAt ?? input.recent.lastEventAt) - input.recent.startedAt));
    return `当前会话没有正在运行的任务。最近一次任务于 ${endedAge} 前${phaseShortLabel(input.recent.phase)}（耗时 ${runDur}，工具 ${input.recent.toolTotal} 次）。`;
  }
  const elapsed = formatDuration(Math.max(0, now - active.startedAt));
  const silent = formatSilentAge(Math.max(0, now - active.lastEventAt));
  const latestText = active.recentTexts[active.recentTexts.length - 1]?.text;
  return maskEmails([
    `📈 任务实时进度（${phaseShortLabel(active.phase)}）`,
    `已运行 ${elapsed} · 距上次活动 ${silent} · ${formatToolCounts(active)}`,
    ...(latestText ? [`最近说明：${truncateBlock(latestText, 240)}`] : []),
  ].join('\n'));
}

function buildIdleCard(
  recent: RunProgressSnapshot | undefined,
  now: number,
  refreshToken: string,
): object {
  const elements: object[] = [
    { tag: 'markdown', content: '当前会话没有正在运行的任务。' },
  ];

  let template: string = 'grey';
  let subtitle = '空闲';

  if (recent) {
    const endedAt = recent.endedAt ?? recent.lastEventAt;
    const endedAge = formatDuration(Math.max(0, now - endedAt));
    const runDuration = formatDuration(Math.max(0, endedAt - recent.startedAt));
    subtitle = `最近任务${phaseShortLabel(recent.phase)}（${endedAge}前）`;
    if (recent.phase === 'completed') template = 'green';
    else if (recent.phase === 'error' || recent.phase === 'timeout') template = 'red';

    const lines = [
      `**最近一次任务**（${endedAge}前结束）`,
      `- **结果**：${phaseLabel(recent)}`,
      `- **引擎**：${escapeMd(formatAgentModel(recent))}`,
      `- **总耗时**：${runDuration}`,
      `- **工具**：${formatToolCounts(recent)}`,
      ...(recent.errorMessage ? [`- **错误**：${escapeMd(recent.errorMessage)}`] : []),
    ];
    elements.push({ tag: 'hr' });
    elements.push({ tag: 'markdown', content: lines.join('\n') });

    const lastText = recent.recentTexts[recent.recentTexts.length - 1];
    if (lastText) {
      elements.push({
        tag: 'markdown',
        text_size: 'notation',
        content: `最近阶段说明 [${formatClockHm(lastText.at)}]：${truncateBlock(lastText.text, 220)}`,
      });
    }
  }

  elements.push({ tag: 'hr' });
  elements.push({
    tag: 'markdown',
    text_size: 'notation',
    content: `<font color='grey'>检查于 ${formatClockHms(now)}</font>`,
  });
  elements.push(actionButtons(refreshToken));

  return {
    schema: '2.0',
    config: {
      update_multi: true,
      summary: { content: `任务进度：${subtitle}` },
    },
    header: {
      title: { tag: 'plain_text', content: '📈 任务进度' },
      subtitle: { tag: 'plain_text', content: subtitle },
      template,
    },
    body: { elements },
  };
}

function actionButtons(refreshToken: string): object {
  return {
    tag: 'column_set',
    flex_mode: 'flow',
    horizontal_spacing: 'small',
    columns: [
      {
        tag: 'column',
        width: 'auto',
        elements: [
          {
            tag: 'button',
            name: 'refresh_progress',
            text: { tag: 'plain_text', content: '🔄 刷新' },
            type: 'primary',
            behaviors: [{ type: 'callback', value: { cmd: 'progress.refresh', v: refreshToken } }],
          },
        ],
      },
      {
        tag: 'column',
        width: 'auto',
        elements: [
          {
            tag: 'button',
            name: 'open_status',
            text: { tag: 'plain_text', content: '📊 状态' },
            type: 'default',
            behaviors: [{ type: 'callback', value: { cmd: 'status', v: refreshToken } }],
          },
        ],
      },
    ],
  };
}

function headerTemplate(snapshot: RunProgressSnapshot, silentMs: number): string {
  if (snapshot.phase === 'retrying' || snapshot.phase === 'waiting_input' || silentMs >= SILENT_WARNING_MS) {
    return 'orange';
  }
  if (snapshot.phase === 'error' || snapshot.phase === 'timeout') return 'red';
  if (snapshot.phase === 'interrupted' || snapshot.phase === 'finishing') return 'grey';
  if (snapshot.phase === 'completed') return 'green';
  return 'blue';
}

function phaseShortLabel(phase: ProgressPhase): string {
  switch (phase) {
    case 'starting': return '启动中';
    case 'thinking': return '思考中';
    case 'tool_running': return '执行工具中';
    case 'streaming': return '输出中';
    case 'retrying': return '自动重试中';
    case 'waiting_input': return '等待回复';
    case 'finishing': return '正在终止';
    case 'completed': return '已完成';
    case 'interrupted': return '已中断';
    case 'timeout': return '已超时';
    case 'error': return '执行失败';
  }
}

function phaseLabel(snapshot: RunProgressSnapshot): string {
  switch (snapshot.phase) {
    case 'starting': return '🚀 正在启动';
    case 'thinking': return '🧠 正在思考';
    case 'tool_running': return '🧰 正在调用工具';
    case 'streaming': return '✍️ 正在输出';
    case 'retrying':
      return snapshot.activeRetry
        ? `⏳ 自动重试中（${snapshot.activeRetry.attempt}/${snapshot.activeRetry.maxAttempts}）`
        : '⏳ 自动重试中';
    case 'waiting_input': return '❓ 等待用户输入';
    case 'finishing': return '⏹ 正在终止';
    case 'completed': return '✅ 已完成';
    case 'interrupted': return '⏹ 已中断';
    case 'timeout': return '⏱ 已超时';
    case 'error': return '⚠️ 执行失败';
  }
}

function formatAgentModel(snapshot: RunProgressSnapshot): string {
  const parts = [snapshot.agentName];
  if (snapshot.model) parts.push(snapshot.model);
  if (snapshot.reasoningEffort) parts.push(`effort=${snapshot.reasoningEffort}`);
  return parts.join(' · ');
}

function formatToolCounts(snapshot: RunProgressSnapshot): string {
  const parts = [`共 ${snapshot.toolTotal} 次`];
  const breakdown: string[] = [];
  if (snapshot.toolCompleted > 0) breakdown.push(`✅ ${snapshot.toolCompleted}`);
  if (snapshot.toolFailed > 0) breakdown.push(`❌ ${snapshot.toolFailed}`);
  if (snapshot.inFlightTools.length > 0) breakdown.push(`⏳ ${snapshot.inFlightTools.length} 进行中`);
  if (breakdown.length > 0) parts.push(`（${breakdown.join(' / ')}）`);
  if (snapshot.retryCount > 0) parts.push(`· 重试 ${snapshot.retryCount} 次`);
  return parts.join(' ');
}

function formatUsageLines(snapshot: RunProgressSnapshot): string[] {
  const usage = snapshot.usage;
  if (!usage) return [];
  const used = usage.contextTokens ?? usage.inputTokens;
  if (used && usage.contextWindowTokens && usage.contextWindowTokens > 0) {
    const pct = Math.round((used / usage.contextWindowTokens) * 100);
    return [`**上下文**：${pct}% (${formatTokenCount(used)} / ${formatTokenCount(usage.contextWindowTokens)} tokens)`];
  }
  return [];
}

function formatTaskLine(task: ProgressTaskEntry): string {
  const icon =
    task.state === 'completed'
      ? '✅'
      : task.state === 'failed'
        ? '❌'
        : task.state === 'stopped'
          ? '⏹'
          : task.state === 'paused'
            ? '⏸'
            : '⏳';
  const label = task.name || task.description || task.id;
  const detail = task.error || task.summary || (task.lastTool ? `最近工具：${task.lastTool}` : '');
  return detail
    ? `- ${icon} **${escapeMd(label)}** — ${escapeMd(detail)}`
    : `- ${icon} **${escapeMd(label)}**`;
}

function formatActiveToolLine(tool: ActiveToolProgress, now: number): string {
  const header = toolHeaderText({
    id: tool.id,
    name: tool.name,
    input: tool.input,
    status: 'running',
  });
  const age = formatDuration(Math.max(0, now - tool.startedAt));
  return `- ${header}（已执行 ${age}）`;
}

function formatCompletedToolLine(tool: CompletedToolProgress): string {
  const header = toolHeaderText({
    id: tool.id,
    name: tool.name,
    input: tool.input,
    status: tool.status,
  });
  const dur = formatDuration(tool.durationMs);
  const base = `- ${header}（${dur} · ${formatClockHm(tool.finishedAt)}）`;
  if (tool.status === 'error' && tool.outputPreview) {
    return `${base}\n  ↳ \`${escapeCode(tool.outputPreview)}\``;
  }
  return base;
}

export function formatDuration(ms: number): string {
  const totalSeconds = Math.max(0, Math.floor(ms / 1000));
  if (totalSeconds < 60) return `${totalSeconds} 秒`;
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;
  if (hours > 0) {
    return minutes > 0 ? `${hours} 小时 ${minutes} 分` : `${hours} 小时`;
  }
  return seconds > 0 ? `${minutes} 分 ${seconds} 秒` : `${minutes} 分`;
}

function formatSilentAge(ms: number): string {
  if (ms < 5_000) return '刚刚';
  return `${formatDuration(ms)}前`;
}

function formatClockHm(ms: number): string {
  const d = new Date(ms);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

function formatClockHms(ms: number): string {
  const d = new Date(ms);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

function formatTokenCount(tokens: number): string {
  if (tokens >= 1_000_000) return `${(tokens / 1_000_000).toFixed(1)}M`;
  if (tokens >= 1_000) return `${Math.round(tokens / 1_000)}k`;
  return String(tokens);
}

function truncateBlock(raw: string, maxChars: number): string {
  const single = raw.replace(/\s+/g, ' ').trim();
  if (single.length <= maxChars) return single;
  return `${single.slice(0, maxChars - 1)}…`;
}

function escapeMd(s: string): string {
  return s.replace(/([*_`\\])/g, '\\$1');
}

function escapeCode(s: string): string {
  return s.replace(/`/g, "'");
}
