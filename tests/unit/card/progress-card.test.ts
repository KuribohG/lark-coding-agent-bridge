import { describe, expect, it } from 'vitest';
import { formatDuration, progressCard, progressFallbackText } from '../../../src/card/progress-card';
import type { RunProgressSnapshot } from '../../../src/runtime/run-progress';

function makeSnapshot(overrides: Partial<RunProgressSnapshot> = {}): RunProgressSnapshot {
  return {
    runId: 'run-1',
    scopeId: 'oc_chat:omt_1',
    agentId: 'codex',
    agentName: 'Codex',
    model: 'gpt-6-astra',
    reasoningEffort: 'max',
    startedAt: 1_700_000_000_000,
    lastEventAt: 1_700_007_200_000,
    snapshotAt: 1_700_007_215_000,
    phase: 'tool_running',
    toolTotal: 120,
    toolCompleted: 117,
    toolFailed: 2,
    textSegments: 45,
    retryCount: 1,
    inFlightTools: [
      {
        id: 't120',
        name: 'command_execution',
        input: { command: 'pytest tests/long_suite.py' },
        startedAt: 1_700_007_100_000,
      },
    ],
    recentTools: [
      {
        id: 't119',
        name: 'command_execution',
        input: { command: 'git log -1' },
        status: 'error',
        startedAt: 1_700_007_050_000,
        finishedAt: 1_700_007_055_000,
        durationMs: 5_000,
        outputPreview: 'Author: alice@example.com failed',
      },
    ],
    tasks: [
      {
        id: 'sub-1',
        kind: 'agent',
        state: 'running',
        name: 'Contract Auditor',
        lastTool: 'read_file',
        updatedAt: 1_700_007_120_000,
      },
    ],
    recentTexts: [
      { text: '已完成阶段一，通知 dev@example.com 验证结果。', at: 1_700_007_000_000 },
    ],
    recentNotices: [
      { code: 'context_compaction', content: '上下文已自动压缩，任务继续执行。', at: 1_700_006_000_000 },
    ],
    usage: {
      inputTokens: 150_000,
      contextWindowTokens: 200_000,
      updatedAt: 1_700_007_100_000,
    },
    ...overrides,
  };
}

describe('progressCard', () => {
  it('renders active run progress in CardKit 2.0 and masks emails', () => {
    const active = makeSnapshot();
    const card = progressCard({
      active,
      scope: 'oc_chat:omt_1',
      chatMode: 'topic',
      now: 1_700_007_215_000,
    }) as { schema: string; header: { template: string; subtitle: { content: string } }; body: { elements: unknown[] } };
    const serialized = JSON.stringify(card);

    expect(card.schema).toBe('2.0');
    expect(card.header.template).toBe('blue');
    expect(card.header.subtitle.content).toContain('2 小时');
    expect(serialized).toContain('pytest tests/long_suite.py');
    expect(serialized).toContain('Contract Auditor');
    expect(serialized).toContain('75% (150k / 200k tokens)');
    expect(serialized).toContain('已完成阶段一');
    expect(serialized).toContain('上下文已自动压缩');
    expect(serialized).toContain('"cmd":"progress.refresh"');
    expect(serialized).not.toContain('alice@example.com');
    expect(serialized).not.toContain('dev@example.com');
  });

  it('switches header to orange and shows silent warning when idle for 5+ minutes', () => {
    const active = makeSnapshot({
      phase: 'thinking',
      inFlightTools: [],
      lastEventAt: 1_700_000_000_000,
    });
    const card = progressCard({
      active,
      scope: 'oc_chat:omt_1',
      chatMode: 'topic',
      now: 1_700_000_360_000,
    }) as { header: { template: string } };

    expect(card.header.template).toBe('orange');
    expect(JSON.stringify(card)).toContain('⚠️');
  });

  it('renders idle card with recent completed run summary when no active run exists', () => {
    const recent = makeSnapshot({
      phase: 'completed',
      inFlightTools: [],
      endedAt: 1_700_007_200_000,
    });
    const card = progressCard({
      recent,
      scope: 'oc_chat:omt_1',
      chatMode: 'topic',
      now: 1_700_007_500_000,
    }) as { header: { template: string; subtitle: string } };
    const serialized = JSON.stringify(card);

    expect(card.header.template).toBe('green');
    expect(serialized).toContain('当前会话没有正在运行的任务');
    expect(serialized).toContain('最近一次任务');
    expect(serialized).toContain('总耗时');
  });

  it('masks emails in plain fallback text and formats durations cleanly', () => {
    const fallback = progressFallbackText({
      active: makeSnapshot(),
      scope: 'oc_chat:omt_1',
      chatMode: 'topic',
      now: 1_700_007_215_000,
    });
    expect(fallback).toContain('任务实时进度');
    expect(fallback).not.toContain('dev@example.com');

    expect(formatDuration(15_000)).toBe('15 秒');
    expect(formatDuration(125_000)).toBe('2 分 5 秒');
    expect(formatDuration(7_500_000)).toBe('2 小时 5 分');
  });

  it('embeds distinct per-render callback tokens on active and idle action buttons', () => {
    const extractButtonValues = (card: object): Record<string, Record<string, unknown>> => {
      const elements = (card as { body: { elements: Array<{ tag?: string; columns?: Array<{ elements: Array<{ tag?: string; name?: string; behaviors?: Array<{ value?: Record<string, unknown> }> }> }> }> } }).body.elements;
      const columnSet = elements.find((el) => el.tag === 'column_set');
      const values: Record<string, Record<string, unknown>> = {};
      for (const column of columnSet?.columns ?? []) {
        for (const el of column.elements) {
          if (el.tag === 'button' && el.name && el.behaviors?.[0]?.value) {
            values[el.name] = el.behaviors[0].value;
          }
        }
      }
      return values;
    };

    const first = extractButtonValues(progressCard({
      active: makeSnapshot(),
      scope: 'oc_chat:omt_1',
      chatMode: 'topic',
      now: 1_700_007_215_000,
      refreshToken: '1700007215000-1',
    }));
    const second = extractButtonValues(progressCard({
      active: makeSnapshot(),
      scope: 'oc_chat:omt_1',
      chatMode: 'topic',
      now: 1_700_007_220_000,
      refreshToken: '1700007220000-2',
    }));
    const idle = extractButtonValues(progressCard({
      scope: 'oc_chat:omt_1',
      chatMode: 'topic',
      now: 1_700_007_225_000,
    }));

    expect(first.refresh_progress).toEqual({ cmd: 'progress.refresh', v: '1700007215000-1' });
    expect(first.open_status).toEqual({ cmd: 'status', v: '1700007215000-1' });
    expect(second.refresh_progress).toEqual({ cmd: 'progress.refresh', v: '1700007220000-2' });
    expect(second.open_status).toEqual({ cmd: 'status', v: '1700007220000-2' });
    expect(idle.refresh_progress).toEqual({ cmd: 'progress.refresh', v: '1700007225000' });
    expect(idle.open_status).toEqual({ cmd: 'status', v: '1700007225000' });
    // Stay well under @larksuite/channel's 128-char cardActionId truncation window.
    expect(JSON.stringify(second.refresh_progress).length).toBeLessThan(128);
    expect(JSON.stringify(second.open_status).length).toBeLessThan(128);
  });
});
