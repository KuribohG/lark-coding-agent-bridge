import { describe, expect, it, vi } from 'vitest';
import { consumeCotEvents, CotClient, CotPublisher, cotBriefToolTitle, finalAnswerOnlyState } from '../../../../src/channels/lark/cot.js';
import type { AgentEvent } from '../../../../src/agent/types.js';
import type { RunState } from '../../../../src/runtime/run-state.js';

describe('COT event mapping', () => {
  it('uses distinct process message ids when progress resets the retry count', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({ client, chatId: 'oc_chat', originMessageId: 'om_origin',
      runId: 'retry-reset', scope: 'oc_chat', inputPreview: 'task' });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'retry', attempt: 1, maxAttempts: 3, delayMs: 30_000 },
      { type: 'retry', attempt: 1, maxAttempts: 3, delayMs: 0 },
      { type: 'text', delta: 'recovered' },
      { type: 'retry', attempt: 1, maxAttempts: 3, delayMs: 30_000 },
      { type: 'retry', attempt: 1, maxAttempts: 3, delayMs: 0 },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });
    const starts = client.events.filter(e => e.event_type === 'TEXT_MESSAGE_START')
      .map(e => JSON.parse(e.content).messageId);
    expect(new Set(starts).size).toBe(starts.length);
    expect(client.events.filter(e => e.event_type === 'TEXT_MESSAGE_CONTENT')
      .map(e => JSON.parse(e.content).delta).filter(delta => delta.includes('重试'))).toEqual([
      '⏳ API 限流，30 秒后自动重试（1/3）', '🔄 正在自动重试（1/3）',
      '⏳ API 限流，30 秒后自动重试（1/3）', '🔄 正在自动重试（1/3）',
    ]);
  });

  it('shows retry progress without completing the process message as an error', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({ client, chatId: 'oc_chat', originMessageId: 'om_origin',
      runId: 'retry-run', scope: 'oc_chat', inputPreview: 'task' });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'retry', attempt: 1, maxAttempts: 3, delayMs: 30_000 },
      { type: 'retry', attempt: 1, maxAttempts: 3, delayMs: 0 },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });
    const deltas = client.events.filter(e => e.event_type === 'TEXT_MESSAGE_CONTENT')
      .map(e => JSON.parse(e.content).delta);
    expect(deltas).toEqual(['⏳ API 限流，30 秒后自动重试（1/3）', '🔄 正在自动重试（1/3）']);
    expect(client.events.some(e => e.event_type === 'RUN_ERROR')).toBe(false);
    expect(client.completed).toEqual(['done']);
  });

  it.each([
    { name: 'command_execution', input: { command: 'echo bear' }, summary: 'echo bear' },
    { name: 'run_command', input: { CommandLine: 'echo bear' }, summary: 'echo bear' },
    { name: 'run_command', input: { command: 'echo bear' }, summary: 'echo bear' },
    { name: 'read_file', input: { Path: '/repo/a.ts', StartLine: 1, EndLine: 10 }, summary: '/repo/a.ts' },
    { name: 'read_file', input: { file_path: '/repo/a.ts' }, summary: '/repo/a.ts' },
    { name: 'read_file', input: { path: '/repo/a.ts' }, summary: '/repo/a.ts' },
  ])('publishes assistant progress text and brief $name summaries for $input', async ({ name, input, summary }) => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-1',
      scope: 'oc_chat:omt_topic',
      inputPreview: 'draw a bear',
    });
    await publisher.start();

    await consumeCotEvents(iterate([
      { type: 'text', delta: '我会先生成图片。' },
      { type: 'tool_use', id: 'tool-1', name, input },
      { type: 'tool_result', id: 'tool-1', output: 'ok', isError: false },
      { type: 'text', delta: '图片已经生成。' },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    const eventTypes = client.events.map((event) => event.event_type);
    expect(eventTypes).toContain('TEXT_MESSAGE_START');
    expect(eventTypes).toContain('TEXT_MESSAGE_CONTENT');
    expect(eventTypes).toContain('TEXT_MESSAGE_END');
    expect(eventTypes).toContain('TOOL_CALL_START');
    expect(eventTypes).toContain('TOOL_CALL_RESULT');
    expect(eventTypes).not.toContain('TOOL_CALL_ARGS');

    const textDeltas = client.events
      .filter((event) => event.event_type === 'TEXT_MESSAGE_CONTENT')
      .map((event) => JSON.parse(event.content).delta);
    expect(textDeltas).toEqual(['我会先生成图片。', '图片已经生成。']);

    const toolStart = client.events.find((event) => event.event_type === 'TOOL_CALL_START');
    expect(JSON.parse(toolStart?.content ?? '{}').title).toBe(`⏳ ${name} — ${summary}`);
    const toolResult = client.events.find((event) => event.event_type === 'TOOL_CALL_RESULT');
    expect(JSON.parse(toolResult?.content ?? '{}').content).toBe(`✅ ${name} — ${summary}`);
    expect(client.completed).toEqual(['done']);
  });

  it('includes tool args and output only in detailed mode', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-2',
      scope: 'oc_chat',
      inputPreview: 'run',
    });
    await publisher.start();

    await consumeCotEvents(iterate([
      { type: 'tool_use', id: 'tool-1', name: 'command_execution', input: { command: 'pwd' } },
      { type: 'tool_result', id: 'tool-1', output: 'workspace', isError: false },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'detailed' });

    expect(client.events.map((event) => event.event_type)).toContain('TOOL_CALL_ARGS');
    const result = client.events.find((event) => event.event_type === 'TOOL_CALL_RESULT');
    expect(JSON.parse(result?.content ?? '{}').content).toBe('workspace');
  });

  it('derives final answer state from text blocks only', () => {
    const state: RunState = {
      blocks: [
        { kind: 'tool', tool: { id: 'tool', name: 'command_execution', input: {}, status: 'done' } },
        { kind: 'text', content: 'final', streaming: false },
      ],
      reasoning: { content: 'hidden', active: true },
      footer: 'streaming',
      terminal: 'done',
    };

    expect(finalAnswerOnlyState(state)).toMatchObject({
      blocks: [{ kind: 'text', content: 'final' }],
      reasoning: { content: '', active: false },
      footer: null,
    });
  });

  it('uses the legacy tool header format for brief COT titles', () => {
    expect(cotBriefToolTitle('command_execution', { command: 'echo hello' }, 'done'))
      .toContain('✅ command_execution');
    expect(cotBriefToolTitle('command_execution', { command: 'echo hello' }, 'done'))
      .toContain('echo hello');
  });

  it('creates the CoT bubble once, addressed to the origin message in a topic', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      // In a topic the trigger message is itself in-topic, so the bubble
      // inherits its thread. No thread_id is passed — message_cot rejects it.
      originMessageId: 'om_in_topic',
      runId: 'run-topic',
      scope: 'oc_chat:omt_topic',
      inputPreview: 'in a topic',
    });
    await publisher.start();

    // Exactly one create — never a second (that would render a duplicate).
    expect(client.createCalls).toEqual([
      { chatId: 'oc_chat', originMessageId: 'om_in_topic' },
    ]);
    expect(publisher.disabled).toBe(false);
  });

  it('prepares once, then binds the submitted run before publishing events', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_prepared',
    });

    await publisher.prepare();
    expect(client.createCalls).toEqual([
      { chatId: 'oc_chat', originMessageId: 'om_prepared' },
    ]);

    publisher.bind({
      runId: 'actual-run',
      scope: 'oc_chat:omt_topic',
      inputPreview: 'prepared input',
    });
    await publisher.start();
    await publisher.finish('done');

    expect(client.createCalls).toHaveLength(1);
    const started = client.events.find(event => event.event_type === 'RUN_STARTED');
    expect(JSON.parse(started?.content ?? '{}')).toMatchObject({
      runId: 'actual-run',
      threadId: 'oc_chat:omt_topic',
      input: { query: 'prepared input' },
    });
    expect(client.completed).toEqual(['done']);
  });

  it('disables the publisher when the create is rejected and never retries', async () => {
    const client = new FakeCotClient();
    client.failCreate = new Error('COT API failed: code=10002 msg=Bot/User can NOT be out of the chat.');
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-rejected',
      scope: 'oc_chat:omt_topic',
      inputPreview: 'in a topic',
    });
    await publisher.start();

    expect(client.createCalls).toHaveLength(1);
    expect(publisher.disabled).toBe(true);
  });

  it('disables the publisher when the create returns unusable ids and never retries', async () => {
    const client = new FakeCotClient();
    // code=0 response missing cot_id/message_id: the bubble may exist
    // server-side, so a second create would render a duplicate.
    client.createResult = { unexpected: 'shape' };
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-missing-ids',
      scope: 'oc_chat',
      inputPreview: 'run',
    });
    await publisher.start();

    expect(client.createCalls).toHaveLength(1);
    expect(publisher.disabled).toBe(true);
  });

  it('addresses CoT create to the chat with the origin message id', async () => {
    const client = new CotClient({ tenant: 'feishu', appId: 'app', appSecret: 'secret' });
    const calls: Array<{ path: string; body: Record<string, unknown> }> = [];
    // Intercept the HTTP layer so we assert only how create() shapes the request.
    (client as unknown as { request: CotClient['request'] }).request = async (path, init) => {
      calls.push({ path, body: JSON.parse(String(init?.body ?? '{}')) });
      return { cot_id: 'cot_x', message_id: 'om_x' };
    };

    await client.create('oc_chat', 'om_origin');
    expect(calls[0]?.path).toContain('receive_id_type=chat_id');
    // thread_id is never a valid receive type for message_cot.
    expect(calls[0]?.path).not.toContain('thread_id');
    expect(calls[0]?.body).toMatchObject({ receive_id: 'oc_chat', origin_message_id: 'om_origin' });
  });

  it('drops failed update batches without disabling the COT bubble', async () => {
    const client = new FakeCotClient();
    client.failUpdate = new Error('field validation failed');
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-degraded',
      scope: 'oc_chat',
      inputPreview: 'run',
    });
    await publisher.start();

    await consumeCotEvents(iterate([
      { type: 'text', delta: 'working' },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    expect(publisher.disabled).toBe(false);
    expect(client.updateCalls).toBeGreaterThan(0);
    expect(client.completed).toEqual(['done']);
  });

  it('continues publishing new progress after a transient update failure', async () => {
    vi.useFakeTimers();
    try {
      const client = new FakeCotClient();
      client.failUpdateOnce = new Error('fetch failed');
      const publisher = new CotPublisher({
        client,
        chatId: 'oc_chat',
        originMessageId: 'om_origin',
        runId: 'run-recovered',
        scope: 'oc_chat',
        inputPreview: 'run',
      });
      await publisher.start();
      await vi.advanceTimersByTimeAsync(600);
      expect(client.updateCalls).toBe(1);

      publisher.enqueue('TEXT_MESSAGE_START', { messageId: 'later', role: 'assistant' });
      await vi.advanceTimersByTimeAsync(600);
      expect(client.updateCalls).toBe(2);
      expect(client.events.some(event => event.event_type === 'TEXT_MESSAGE_START')).toBe(true);
      expect(publisher.disabled).toBe(false);
      await publisher.finish('done');
    } finally {
      vi.useRealTimers();
    }
  });

  it('splits a burst into batches the update endpoint accepts', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-burst',
      scope: 'oc_chat',
      inputPreview: 'run',
    });
    await publisher.start();
    // Token-sized deltas arrive far faster than the 600ms flush throttle, so a
    // single answer used to build batches the endpoint answered with HTTP 400.
    for (let i = 0; i < 130; i++) {
      publisher.enqueue('TEXT_MESSAGE_CONTENT', { messageId: 'burst', delta: String(i) });
    }
    await publisher.finish('done');

    expect(client.batchSizes.length).toBeGreaterThan(1);
    expect(Math.max(...client.batchSizes)).toBeLessThanOrEqual(40);
    expect(client.batchSizes.reduce((sum, size) => sum + size, 0)).toBe(132);
    expect(client.events
      .filter(event => event.event_type === 'TEXT_MESSAGE_CONTENT')
      .map(event => JSON.parse(event.content).delta))
      .toEqual(Array.from({ length: 130 }, (_, i) => String(i)));
    expect(client.completed).toEqual(['done']);
  });

  it('keeps the batches after the one the endpoint rejects', async () => {
    const client = new FakeCotClient();
    client.failUpdateOnce = new Error('COT HTTP 400');
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-partial-burst',
      scope: 'oc_chat',
      inputPreview: 'run',
    });
    await publisher.start();
    for (let i = 0; i < 100; i++) {
      publisher.enqueue('TEXT_MESSAGE_CONTENT', { messageId: 'burst', delta: String(i) });
    }
    await publisher.finish('done');

    const dropped = client.batchSizes[0] ?? 0;
    expect(dropped).toBeLessThanOrEqual(40);
    expect(client.events).toHaveLength(102 - dropped);
    expect(client.completed).toEqual(['done']);
  });

  it('bounds COT query by UTF-8 bytes and splits long text deltas without truncation', async () => {
    const client = new FakeCotClient();
    const query = '中'.repeat(1000);
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-utf8',
      scope: 'oc_chat',
      inputPreview: query,
    });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'text', delta: query },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    const started = client.events.find(event => event.event_type === 'RUN_STARTED');
    const textEvents = client.events.filter(event => event.event_type === 'TEXT_MESSAGE_CONTENT');
    const boundedQuery = JSON.parse(started?.content ?? '{}').input.query as string;
    expect(Buffer.byteLength(boundedQuery, 'utf8')).toBeLessThanOrEqual(1000);
    expect(boundedQuery.endsWith('...')).toBe(true);
    expect(textEvents.length).toBeGreaterThan(1);
    for (const event of textEvents) {
      expect(Buffer.byteLength(event.content, 'utf8')).toBeLessThanOrEqual(1000);
      expect(Buffer.byteLength(JSON.parse(event.content).delta as string, 'utf8')).toBeLessThanOrEqual(1000);
    }
    expect(textEvents.map(event => JSON.parse(event.content).delta as string).join('')).toBe(query);
  });

  it('splits long thinking, status, and detailed tool args without breaking surrogate pairs or newlines', async () => {
    const client = new FakeCotClient();
    const longThinking = `${'🧠思考内容\n'.repeat(160)}结尾`;
    const longStatus = `${'状态提醒"\\"\n'.repeat(120)}完成`;
    const longInput = { payload: '参数内容'.repeat(250) };
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-chunks',
      scope: 'oc_chat',
      inputPreview: 'chunk test',
    });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'thinking', delta: longThinking },
      { type: 'status', code: 'warn', content: longStatus },
      { type: 'tool_use', id: 'tool-1', name: 'custom_tool', input: longInput },
      { type: 'tool_result', id: 'tool-1', output: 'ok', isError: false },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'detailed' });

    const reasoningEvents = client.events.filter(e => e.event_type === 'REASONING_MESSAGE_CONTENT');
    const statusEvents = client.events.filter(e => e.event_type === 'TEXT_MESSAGE_CONTENT');
    const argEvents = client.events.filter(e => e.event_type === 'TOOL_CALL_ARGS');

    expect(reasoningEvents.length).toBeGreaterThan(1);
    expect(statusEvents.length).toBeGreaterThan(1);
    expect(argEvents.length).toBeGreaterThan(1);
    for (const event of [...reasoningEvents, ...statusEvents, ...argEvents]) {
      expect(Buffer.byteLength(event.content, 'utf8')).toBeLessThanOrEqual(1000);
    }
    expect(reasoningEvents.map(e => JSON.parse(e.content).delta as string).join('')).toBe(longThinking);
    expect(statusEvents.map(e => JSON.parse(e.content).delta as string).join('')).toBe(longStatus);
    expect(argEvents.map(e => JSON.parse(e.content).delta as string).join('')).toBe(JSON.stringify(longInput));
  });

  it('coalesces bursty tiny deltas within a flush window while preserving exact content', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-coalesce',
      scope: 'oc_chat',
      inputPreview: 'coalesce',
    });
    await publisher.start();
    const pieces = Array.from({ length: 80 }, (_, i) => `字${i}`);
    await consumeCotEvents(iterate([
      ...pieces.map(delta => ({ type: 'thinking' as const, delta })),
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    const reasoningEvents = client.events.filter(e => e.event_type === 'REASONING_MESSAGE_CONTENT');
    expect(reasoningEvents.length).toBeLessThan(10);
    expect(reasoningEvents.map(e => JSON.parse(e.content).delta as string).join('')).toBe(pieces.join(''));
  });

  it('assigns distinct incrementing reasoningMessageIds across thinking rounds', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-multi-think',
      scope: 'oc_chat',
      inputPreview: 'multi',
    });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'thinking', delta: '第一轮思考' },
      { type: 'tool_use', id: 'tool-1', name: 'read_file', input: { Path: '/a.ts' } },
      { type: 'tool_result', id: 'tool-1', output: 'ok', isError: false },
      { type: 'thinking', delta: '第二轮思考' },
      { type: 'text', delta: '中间文本' },
      { type: 'thinking', delta: '第三轮思考' },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    const startIds = client.events
      .filter(e => e.event_type === 'REASONING_START')
      .map(e => JSON.parse(e.content).messageId as string);
    const endIds = client.events
      .filter(e => e.event_type === 'REASONING_END')
      .map(e => JSON.parse(e.content).messageId as string);
    const msgIds = client.events
      .filter(e => e.event_type === 'REASONING_MESSAGE_CONTENT')
      .map(e => JSON.parse(e.content).messageId as string);

    expect(startIds).toEqual([
      'reasoning-run-multi-think-1',
      'reasoning-run-multi-think-2',
      'reasoning-run-multi-think-3',
    ]);
    expect(endIds).toEqual(startIds);
    expect(msgIds).toEqual(startIds);
  });

  it('rolls over to a new CoT bubble when cumulative bytes exceed the bubble budget', async () => {
    const client = new FakeCotClient();
    const longThinking = '思'.repeat(700); // 2100 UTF-8 bytes -> 3 chunks
    const longText = '文'.repeat(700); // 2100 UTF-8 bytes -> 3 chunks
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_in_topic',
      runId: 'run-rollover-bytes',
      scope: 'oc_chat:omt_topic',
      inputPreview: 'big task',
      maxBytesPerBubble: 1600,
    });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'thinking', delta: longThinking },
      { type: 'text', delta: longText },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    expect(client.createCalls.length).toBeGreaterThanOrEqual(3);
    expect(client.createCalls.every(call => call.chatId === 'oc_chat' && call.originMessageId === 'om_in_topic')).toBe(true);
    expect(client.completed).toHaveLength(client.createCalls.length);
    expect(client.completed.every(reason => reason === 'done')).toBe(true);

    // Every rolled-over bubble has clean RUN_STARTED + STEP_STARTED + RUN_FINISHED
    for (const [cotId, bubbleEvents] of client.eventsByCot.entries()) {
      expect(bubbleEvents[0]?.event_type, `${cotId} should start with RUN_STARTED`).toBe('RUN_STARTED');
      expect(bubbleEvents[1]?.event_type, `${cotId} should open a step`).toBe('STEP_STARTED');
      expect(bubbleEvents[bubbleEvents.length - 1]?.event_type, `${cotId} should end with RUN_FINISHED`).toBe('RUN_FINISHED');
    }
    const secondBubbleEvents = client.eventsByCot.get('cot_fake_2') ?? [];
    expect(JSON.parse(secondBubbleEvents[1]?.content ?? '{}').stepName).toContain('第 2 段');

    // Zero text or thinking lost across bubbles
    const allThinking = client.events
      .filter(e => e.event_type === 'REASONING_MESSAGE_CONTENT')
      .map(e => JSON.parse(e.content).delta as string)
      .join('');
    const allText = client.events
      .filter(e => e.event_type === 'TEXT_MESSAGE_CONTENT')
      .map(e => JSON.parse(e.content).delta as string)
      .join('');
    expect(allThinking).toBe(longThinking);
    expect(allText).toBe(longText);
  });

  it('keeps a tool-heavy run in one bubble under the default safety ceilings', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-many-tools',
      scope: 'oc_chat',
      inputPreview: 'many tools',
    });
    await publisher.start();
    const events: AgentEvent[] = [];
    for (let i = 0; i < 60; i++) {
      events.push({ type: 'tool_use', id: `tool-${i}`, name: 'Bash', input: { command: `echo ${'x'.repeat(70)} ${i}` } });
      events.push({ type: 'tool_result', id: `tool-${i}`, output: 'ok', isError: false });
    }
    events.push({ type: 'done', terminationReason: 'normal' });
    await consumeCotEvents(iterate(events), publisher, { detail: 'brief' });

    // 60 tools is ~19 KB of event content: above the old 16 KB ceiling, and
    // far below what a single Feishu bubble has accepted in production.
    expect(client.createCalls).toHaveLength(1);
  });

  it('rolls over on event count and re-anchors in-flight tool_result in the new bubble', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-rollover-tools',
      scope: 'oc_chat',
      inputPreview: 'tools',
      maxEventsPerBubble: 8,
    });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'tool_use', id: 'tool-slow', name: 'run_command', input: { CommandLine: 'long-cmd' } },
      { type: 'tool_use', id: 'tool-2', name: 'read_file', input: { Path: '/b.ts' } },
      { type: 'tool_result', id: 'tool-2', output: 'ok', isError: false },
      { type: 'tool_use', id: 'tool-3', name: 'read_file', input: { Path: '/c.ts' } },
      { type: 'tool_result', id: 'tool-3', output: 'ok', isError: false },
      { type: 'tool_result', id: 'tool-slow', output: 'slow-done', isError: false },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    expect(client.createCalls.length).toBeGreaterThanOrEqual(2);
    // Find the bubble that received tool-slow's TOOL_CALL_RESULT and verify it also has TOOL_CALL_START
    let resultBubbleEvents: Array<{ event_type: string; content: string; timestamp: number }> | undefined;
    for (const bubbleEvents of client.eventsByCot.values()) {
      if (bubbleEvents.some(e => e.event_type === 'TOOL_CALL_RESULT' && JSON.parse(e.content).toolCallId === 'tool-slow')) {
        resultBubbleEvents = bubbleEvents;
        break;
      }
    }
    expect(resultBubbleEvents).toBeDefined();
    expect(resultBubbleEvents!.some(e => e.event_type === 'TOOL_CALL_START' && JSON.parse(e.content).toolCallId === 'tool-slow')).toBe(true);
    expect(resultBubbleEvents!.some(e => e.event_type === 'TOOL_CALL_END' && JSON.parse(e.content).toolCallId === 'tool-slow')).toBe(true);
  });

  it('rolls over when update fails with a server-side bubble exhausted error', async () => {
    vi.useFakeTimers();
    try {
      const client = new FakeCotClient();
      const publisher = new CotPublisher({
        client,
        chatId: 'oc_chat',
        originMessageId: 'om_origin',
        runId: 'run-exhausted',
        scope: 'oc_chat',
        inputPreview: 'exhausted',
      });
      await publisher.start();
      client.failUpdateOnce = new Error('COT API failed: code=10001 msg=invalid, ext=AppendCOTEvents: already in terminal status');

      async function* stream(): AsyncIterable<AgentEvent> {
        yield { type: 'text', delta: 'before' };
        await vi.advanceTimersByTimeAsync(600);
        yield { type: 'text', delta: 'after' };
        yield { type: 'done', terminationReason: 'normal' };
      }

      await consumeCotEvents(stream(), publisher, { detail: 'brief' });
      expect(client.createCalls).toHaveLength(2);
      const secondBubble = client.eventsByCot.get('cot_fake_2') ?? [];
      expect(secondBubble.some(e => e.event_type === 'TEXT_MESSAGE_CONTENT' && JSON.parse(e.content).delta === 'after')).toBe(true);
      expect(client.completed).toEqual(['done', 'done']);
    } finally {
      vi.useRealTimers();
    }
  });

  it('disables CoT cleanly if rollover bubble creation fails without throwing', async () => {
    const client = new FakeCotClient();
    client.failCreateAfter = 1;
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-rollover-fail',
      scope: 'oc_chat',
      inputPreview: 'fail rollover',
      maxBytesPerBubble: 800,
    });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'text', delta: '文'.repeat(700) },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    expect(client.createCalls).toHaveLength(2);
    expect(client.completed).toEqual(['done']);
    expect(publisher.disabled).toBe(true);
  });

  it('stops creating new bubbles at maxBubbles cap with a single notice and closes cleanly', async () => {
    const client = new FakeCotClient();
    const publisher = new CotPublisher({
      client,
      chatId: 'oc_chat',
      originMessageId: 'om_origin',
      runId: 'run-cap',
      scope: 'oc_chat',
      inputPreview: 'cap',
      maxBytesPerBubble: 900,
      maxBubbles: 2,
    });
    await publisher.start();
    await consumeCotEvents(iterate([
      { type: 'text', delta: '文'.repeat(2000) },
      { type: 'done', terminationReason: 'normal' },
    ]), publisher, { detail: 'brief' });

    expect(client.createCalls).toHaveLength(2);
    expect(client.completed).toEqual(['done', 'done']);
    const notices = client.events
      .filter(e => e.event_type === 'TEXT_MESSAGE_CONTENT')
      .map(e => JSON.parse(e.content).delta as string)
      .filter(d => d.includes('分段上限'));
    expect(notices).toHaveLength(1);
    expect(notices[0]).toContain('2 段');
  });
});

class FakeCotClient {
  events: Array<{ event_type: string; content: string; timestamp: number }> = [];
  eventsByCot = new Map<string, Array<{ event_type: string; content: string; timestamp: number }>>();
  completed: string[] = [];
  updateCalls = 0;
  batchSizes: number[] = [];
  createCalls: Array<{ chatId: string; originMessageId?: string }> = [];
  failUpdate: Error | undefined;
  failUpdateOnce: Error | undefined;
  failCreate: Error | undefined;
  failCreateAfter: number | undefined;
  createResult: Record<string, unknown> | undefined;

  async create(chatId: string, originMessageId?: string): Promise<Record<string, unknown>> {
    this.createCalls.push({ chatId, originMessageId });
    if (this.failCreate) throw this.failCreate;
    if (this.failCreateAfter !== undefined && this.createCalls.length > this.failCreateAfter) {
      throw new Error('COT HTTP 500');
    }
    const index = this.createCalls.length;
    return this.createResult ?? {
      cot_id: index === 1 ? 'cot_fake' : `cot_fake_${index}`,
      message_id: index === 1 ? 'om_cot_fake' : `om_cot_fake_${index}`,
    };
  }

  async update(ref: { cotId: string; messageId: string }, events: readonly { event_type: string; content: string; timestamp: number }[]): Promise<void> {
    this.updateCalls++;
    this.batchSizes.push(events.length);
    if (this.failUpdateOnce) {
      const error = this.failUpdateOnce;
      this.failUpdateOnce = undefined;
      throw error;
    }
    if (this.failUpdate) throw this.failUpdate;
    this.events.push(...events);
    const bucket = this.eventsByCot.get(ref.cotId) ?? [];
    bucket.push(...events);
    this.eventsByCot.set(ref.cotId, bucket);
  }

  async complete(_ref: unknown, reason: string): Promise<void> {
    this.completed.push(reason);
  }
}

async function* iterate(events: readonly AgentEvent[]): AsyncIterable<AgentEvent> {
  for (const event of events) yield event;
}
