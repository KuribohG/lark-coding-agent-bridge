import { describe, expect, it } from 'vitest';
import { ActiveRuns } from '../../../src/runtime/active-runs';
import { ProcessPool } from '../../../src/runtime/process-pool';
import { RunExecutor } from '../../../src/runtime/run-executor';
import { RunProgressTracker } from '../../../src/runtime/run-progress';
import type { AgentAdapter, AgentEvent } from '../../../src/agent/types';
import type { RunPolicyAllow } from '../../../src/policy/run-policy';
import { preparedRun } from '../../../src/agent/prepared-run';

describe('RunProgressTracker', () => {
  it('tracks phases, in-flight and completed tools, commentary, retries, and usage', () => {
    let clock = 1_000_000;
    const tracker = new RunProgressTracker({
      runId: 'run-1',
      scopeId: 'oc_chat:omt_1',
      agentId: 'codex',
      agentName: 'Codex',
      model: 'gpt-6-astra',
      reasoningEffort: 'max',
      startedAt: clock,
      now: () => clock,
    });

    expect(tracker.snapshot(clock).phase).toBe('starting');

    clock += 2_000;
    tracker.observe({ type: 'system', model: 'gpt-6-astra-v2' });
    tracker.observe({ type: 'thinking', delta: 'Checking build logs' });
    expect(tracker.snapshot(clock)).toMatchObject({
      phase: 'thinking',
      model: 'gpt-6-astra-v2',
      thinkingPreview: 'Checking build logs',
    });

    clock += 3_000;
    tracker.observe({ type: 'text', delta: '第一步：' });
    tracker.observe({ type: 'text', delta: '先跑单元测试定位失败原因。' });
    expect(tracker.snapshot(clock)).toMatchObject({
      phase: 'streaming',
      recentTexts: [{ text: '第一步：先跑单元测试定位失败原因。', at: clock }],
    });

    clock += 1_000;
    tracker.observe({
      type: 'tool_use',
      id: 't1',
      name: 'command_execution',
      input: { command: 'pytest tests/test_core.py' },
    });
    const duringTool = tracker.snapshot(clock + 10_000);
    expect(duringTool.phase).toBe('tool_running');
    expect(duringTool.toolTotal).toBe(1);
    expect(duringTool.inFlightTools).toEqual([
      {
        id: 't1',
        name: 'command_execution',
        input: { command: 'pytest tests/test_core.py' },
        startedAt: clock,
      },
    ]);

    clock += 12_000;
    tracker.observe({
      type: 'tool_result',
      id: 't1',
      output: 'FAILED tests/test_core.py::test_x\nAssertionError: 1 != 2',
      isError: true,
    });
    const afterTool = tracker.snapshot(clock);
    expect(afterTool.phase).toBe('thinking');
    expect(afterTool.toolCompleted).toBe(0);
    expect(afterTool.toolFailed).toBe(1);
    expect(afterTool.inFlightTools).toEqual([]);
    expect(afterTool.recentTools).toEqual([
      expect.objectContaining({
        id: 't1',
        name: 'command_execution',
        status: 'error',
        durationMs: 12_000,
        outputPreview: 'FAILED tests/test_core.py::test_x | AssertionError: 1 != 2',
      }),
    ]);

    clock += 5_000;
    tracker.observe({
      type: 'usage',
      inputTokens: 120_000,
      outputTokens: 3_000,
      contextTokens: 123_000,
      contextWindowTokens: 200_000,
    });
    tracker.observe({
      type: 'task',
      id: 'sub-1',
      kind: 'agent',
      state: 'running',
      name: 'Contract Auditor',
      lastTool: 'read_file',
    });
    tracker.observe({
      type: 'task',
      id: 'sub-1',
      state: 'completed',
      summary: 'Verified 3 contracts',
    });
    tracker.observe({
      type: 'status',
      code: 'context_compaction',
      content: '上下文已自动压缩，任务继续执行。',
    });
    tracker.observe({
      type: 'retry',
      attempt: 2,
      maxAttempts: 5,
      delayMs: 30_000,
      failureKind: 'rate_limit',
    });
    const duringRetry = tracker.snapshot(clock);
    expect(duringRetry.phase).toBe('retrying');
    expect(duringRetry.retryCount).toBe(1);
    expect(duringRetry.activeRetry).toMatchObject({ attempt: 2, maxAttempts: 5, delayMs: 30_000 });
    expect(duringRetry.recentNotices).toHaveLength(1);
    expect(duringRetry.usage).toMatchObject({ inputTokens: 120_000, contextTokens: 123_000, contextWindowTokens: 200_000 });
    expect(duringRetry.tasks).toEqual([
      expect.objectContaining({
        id: 'sub-1',
        kind: 'agent',
        state: 'completed',
        name: 'Contract Auditor',
        summary: 'Verified 3 contracts',
        lastTool: 'read_file',
      }),
    ]);

    clock += 30_000;
    tracker.observe({
      type: 'user_input',
      id: 'q1',
      mode: 'blocking',
      questions: [{ question: '要继续覆盖旧文件吗？', options: [] }],
    });
    const waiting = tracker.snapshot(clock);
    expect(waiting).toMatchObject({
      phase: 'waiting_input',
      waitingQuestion: '要继续覆盖旧文件吗？',
    });
    expect(waiting.activeRetry).toBeUndefined();

    clock += 5_000;
    tracker.observe({ type: 'done', terminationReason: 'normal' });
    const done = tracker.snapshot(clock);
    expect(tracker.ended).toBe(true);
    expect(done.phase).toBe('completed');
    expect(done.endedAt).toBe(clock);
    expect(done.waitingQuestion).toBeUndefined();
  });

  it('bounds memory across long multi-hour runs with hundreds of tools and oversized inputs', () => {
    let clock = 0;
    const tracker = new RunProgressTracker({
      runId: 'run-long',
      scopeId: 'oc_chat:omt_long',
      agentId: 'codex',
      agentName: 'Codex',
      startedAt: clock,
      now: () => clock,
    });

    const hugeContent = 'x'.repeat(200_000);
    for (let i = 1; i <= 500; i += 1) {
      clock += 1_000;
      if (i % 10 === 0) {
        tracker.observe({ type: 'text', delta: `第 ${i} 轮阶段说明：${'a'.repeat(1_000)}` });
      }
      tracker.observe({
        type: 'tool_use',
        id: `tool-${i}`,
        name: 'Write',
        input: { file_path: `/repo/file-${i}.ts`, content: hugeContent },
      });
      clock += 500;
      tracker.observe({ type: 'tool_result', id: `tool-${i}`, output: 'ok', isError: false });
    }

    const snap = tracker.snapshot(clock);
    expect(snap.toolTotal).toBe(500);
    expect(snap.toolCompleted).toBe(500);
    expect(snap.recentTools).toHaveLength(8);
    expect(snap.recentTools[7]?.id).toBe('tool-500');
    expect(snap.recentTools[7]?.input).toEqual({ file_path: '/repo/file-500.ts' });
    expect(snap.recentTexts).toHaveLength(3);
    expect(snap.recentTexts[2]?.text.length).toBeLessThanOrEqual(450);
    expect(snap.textSegments).toBe(50);
  });

  it('attaches live progress to ActiveRuns via RunExecutor and preserves recent snapshot after completion', async () => {
    let clock = 5_000;
    let releaseSecond!: () => void;
    const gate = new Promise<void>(resolve => { releaseSecond = resolve; });

    const events: AsyncIterable<AgentEvent> = {
      async *[Symbol.asyncIterator]() {
        yield { type: 'text', delta: '正在分析编译日志。' };
        yield { type: 'tool_use', id: 'cmd-1', name: 'Bash', input: { command: 'npm test' } };
        await gate;
        yield { type: 'tool_result', id: 'cmd-1', output: 'passed', isError: false };
        yield { type: 'done', terminationReason: 'normal' };
      },
    };
    const agent: AgentAdapter = {
      id: 'codex',
      displayName: 'Codex',
      capabilities: { finalAnswer: 'separate-event', input: 'unsupported' },
      isAvailable: async () => true,
      prepareRun: async (opts) => preparedRun({ model: opts.model, reasoningEffort: opts.reasoningEffort }, () => ({
        runId: opts.runId,
        events,
        capabilities: { finalAnswer: 'separate-event', input: 'unsupported' },
        stop: async () => {},
        waitForExit: async () => true,
      })),
    };
    const activeRuns = new ActiveRuns();
    const executor = new RunExecutor({
      resolveAgent: () => agent,
      pool: new ProcessPool(() => 1),
      activeRuns,
      createRunId: () => 'run-live',
      now: () => clock,
      postDoneExitGraceMs: 10,
    });

    const execution = await executor.submit({ scopeId: 'oc_chat:omt_live', policy: allowPolicy() });
    const stream = execution.subscribe();
    const iter = stream[Symbol.asyncIterator]();

    await iter.next(); // text
    await iter.next(); // tool_use

    clock += 60_000;
    const live = activeRuns.get('oc_chat:omt_live')?.progress?.snapshot(clock);
    expect(live).toMatchObject({
      runId: 'run-live',
      phase: 'tool_running',
      toolTotal: 1,
      recentTexts: [{ text: '正在分析编译日志。', at: 5_000 }],
    });
    expect(live?.inFlightTools).toHaveLength(1);

    releaseSecond();
    while (!(await iter.next()).done) {
      // drain
    }
    await execution.result;

    expect(activeRuns.get('oc_chat:omt_live')).toBeUndefined();
    const recent = activeRuns.lastProgress('oc_chat:omt_live');
    expect(recent).toMatchObject({
      runId: 'run-live',
      phase: 'completed',
      toolTotal: 1,
      toolCompleted: 1,
    });
  });
});

function allowPolicy(): RunPolicyAllow {
  return {
    ok: true,
    prompt: 'hello',
    requestedCwd: '/tmp/repo',
    cwdRealpath: '/tmp/repo',
    accessMode: 'workspace',
    sandbox: 'workspace-write',
    permissionMode: 'acceptEdits',
    access: { ok: true, reason: 'allowed-user' },
    attachments: [],
    policyFingerprint: 'fp',
    expiresAt: Date.now() + 60_000,
  };
}
