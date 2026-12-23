import { describe, expect, it } from 'vitest';
import { selectThoughtLevel } from '../../../src/agent/agy/acp';
import { AgyAcpProtocol, AgyAcpRunState } from '../../../src/agent/agy/acp-protocol';
import { AgyAcpRpc } from '../../../src/agent/agy/acp-rpc';
import type { AgentEvent } from '../../../src/agent/types';

function harness(opts: { sandbox?: 'read-only' | 'workspace-write' | 'danger-full-access'; answerIncludesInterimText?: boolean } = {}) {
  const sent: Record<string, unknown>[] = [];
  let finished = false;
  const state = new AgyAcpRunState(() => { finished = true; });
  const rpc = new AgyAcpRpc(
    line => { sent.push(JSON.parse(line)); return true; },
    () => finished,
  );
  const protocol = new AgyAcpProtocol(state, rpc, {
    cwd: '/repo',
    sandbox: opts.sandbox ?? 'danger-full-access',
    answerIncludesInterimText: opts.answerIncludesInterimText ?? false,
  });
  async function drain(): Promise<AgentEvent[]> {
    const out: AgentEvent[] = [];
    for await (const ev of state.drain()) out.push(ev);
    return out;
  }
  return { sent, state, rpc, protocol, drain };
}

describe('AgyAcpProtocol', () => {
  it.each(['max_tokens', 'max_turn_requests', 'refusal'])('preserves text and reports %s separately from success', async reason => {
    const h = harness();
    h.protocol.emitSessionStarted('sess-limit');
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0', method: 'session/update',
      params: { sessionId: 'sess-limit', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'partial' } } },
    }));
    h.protocol.recordPromptUsage({ inputTokens: 5, outputTokens: 2 });
    h.state.finish(h.protocol.buildCompletionEvents(reason));
    const events = await h.drain();
    expect(events.slice(-3)).toEqual([
      expect.objectContaining({ type: 'usage', inputTokens: 5, outputTokens: 2 }),
      { type: 'final_text', content: 'partial' },
      expect.objectContaining({
        type: 'error', message: expect.stringContaining(reason), terminationReason: 'failed', failureKind: 'runtime',
      }),
    ]);
    const terminal = events.at(-1);
    expect(terminal?.type === 'error' && terminal.message.includes('incomplete')).toBe(reason !== 'refusal');
    expect(events.filter(event => event.type === 'done' || event.type === 'error')).toHaveLength(1);
  });

  it('keeps cancellation distinct from an empty response at the output limit', () => {
    expect(harness().protocol.buildCompletionEvents('cancelled')).toEqual([
      expect.objectContaining({ type: 'done', terminationReason: 'interrupted' }),
    ]);
    expect(harness().protocol.buildCompletionEvents('max_tokens')).toEqual([
      expect.objectContaining({ type: 'error', message: expect.stringContaining('max_tokens') }),
    ]);
  });

  it('translates thoughts, tools, interim text, usage, and final text cleanly', async () => {
    const h = harness();
    h.protocol.emitSessionStarted('sess-1', 'gemini-4-carbon');
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-1', update: { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'pondering' } } },
    }));
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-1', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Checking now.' } } },
    }));
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: {
        sessionId: 'sess-1',
        update: {
          sessionUpdate: 'tool_call',
          toolCallId: 'call_1',
          name: 'run_command',
          rawInput: { CommandLine: 'echo hi && exit 1' },
          status: 'in_progress',
        },
      },
    }));
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: {
        sessionId: 'sess-1',
        update: {
          sessionUpdate: 'tool_call_update',
          toolCallId: 'call_1',
          name: 'run_command',
          status: 'completed',
          rawOutput: { output: 'hi\n', exit_code: 1 },
        },
      },
    }));
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-1', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: '\n\nFinal answer.' } } },
    }));
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-1', update: { sessionUpdate: 'usage_update', used: 9600, size: 1_048_576 } },
    }));
    // Accumulate usage from two steered prompt settlements.
    h.protocol.recordPromptUsage({ inputTokens: 9000, outputTokens: 50, cachedReadTokens: 0, cachedWriteTokens: 0, thoughtTokens: 10 });
    h.protocol.recordPromptUsage({ inputTokens: 2000, outputTokens: 30, cachedReadTokens: 7000, cachedWriteTokens: 0, thoughtTokens: 5 });
    h.state.finish(h.protocol.buildCompletionEvents('end_turn'));

    const events = await h.drain();
    expect(events).toEqual([
      { type: 'system', sessionId: 'sess-1', cwd: '/repo', model: 'gemini-4-carbon' },
      { type: 'thinking', delta: 'pondering' },
      { type: 'text', delta: 'Checking now.' },
      { type: 'tool_use', id: 'call_1', name: 'run_command', input: { CommandLine: 'echo hi && exit 1' } },
      { type: 'tool_result', id: 'call_1', output: 'hi\n', isError: true },
      { type: 'text', delta: '\n\nFinal answer.' },
      {
        type: 'usage',
        inputTokens: 11000,
        outputTokens: 80,
        cachedInputTokens: 7000,
        reasoningOutputTokens: 15,
        contextTokens: 9600,
        contextWindowTokens: 1_048_576,
      },
      { type: 'interim_answer', content: 'Checking now.' },
      { type: 'final_text', content: 'Final answer.' },
      { type: 'done', sessionId: 'sess-1', terminationReason: 'normal' },
    ]);
  });

  it('keeps interim text inside final_text when answerIncludesInterimText is enabled', async () => {
    const h = harness({ answerIncludesInterimText: true });
    h.protocol.emitSessionStarted('sess-2');
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-2', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Part 1.' } } },
    }));
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-2', update: { sessionUpdate: 'tool_call', toolCallId: 'c1', name: 'read_file', status: 'completed', rawOutput: { output: 'ok' } } },
    }));
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-2', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: ' Part 2.' } } },
    }));
    h.state.finish(h.protocol.buildCompletionEvents('end_turn'));
    const events = await h.drain();
    expect(events.filter(e => e.type === 'interim_answer')).toEqual([]);
    expect(events).toContainEqual({ type: 'final_text', content: 'Part 1. Part 2.' });
  });

  it('answers session/request_permission according to sandbox and rejects unknown server requests', async () => {
    const ro = harness({ sandbox: 'read-only' });
    ro.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      id: 7,
      method: 'session/request_permission',
      params: {
        sessionId: 's',
        toolCall: { name: 'run_command' },
        options: [
          { optionId: 'allow', kind: 'allow_once' },
          { optionId: 'deny', kind: 'reject_once' },
        ],
      },
    }));
    ro.protocol.markServerRequestAnswered(8);
    ro.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      id: 8,
      method: 'session/request_permission',
      params: { options: [{ optionId: 'deny', kind: 'reject_once' }] },
    }));
    ro.protocol.handleLine(JSON.stringify({ jsonrpc: '2.0', id: 9, method: 'custom/unknown', params: {} }));
    ro.state.finish(ro.protocol.buildInterruptedEvents('interrupted'));
    const roEvents = await ro.drain();

    expect(ro.sent).toEqual([
      { jsonrpc: '2.0', id: 7, result: { outcome: { outcome: 'selected', optionId: 'deny' } } },
      { jsonrpc: '2.0', id: 9, error: { code: -32601, message: 'ACP server request "custom/unknown" is not supported by this bridge' } },
    ]);
    expect(roEvents).toContainEqual(expect.objectContaining({ type: 'status', code: 'tool-permission-denied' }));

    const full = harness({ sandbox: 'danger-full-access' });
    full.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      id: 10,
      method: 'session/request_permission',
      params: {
        options: [
          { optionId: 'allow', kind: 'allow_once' },
          { optionId: 'deny', kind: 'reject_once' },
        ],
      },
    }));
    expect(full.sent).toEqual([
      { jsonrpc: '2.0', id: 10, result: { outcome: { outcome: 'selected', optionId: 'allow' } } },
    ]);
  });

  it('classifies ACP -32000 errors as authentication failures and flushes open tools', async () => {
    const h = harness();
    h.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { update: { sessionUpdate: 'tool_call', toolCallId: 'open_1', name: 'run_command', status: 'in_progress' } },
    }));
    h.state.finish(h.protocol.buildErrorEvents('Authentication required', -32000));
    const events = await h.drain();
    expect(events).toContainEqual({ type: 'tool_result', id: 'open_1', output: '', isError: false });
    expect(events.at(-1)).toMatchObject({ type: 'error', failureKind: 'authentication', terminationReason: 'failed' });
  });

  it('surfaces ACP executor error banners as classified errors instead of normal final_text', async () => {
    const h500 = harness();
    h500.protocol.emitSessionStarted('sess-err');
    h500.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: {
        sessionId: 'sess-err',
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: '\n⚠ agent executor error: generating and executing: Error 500, Message: upstream returned an error response, Status: INTERNAL\n' },
        },
      },
    }));
    h500.state.finish(h500.protocol.buildCompletionEvents('end_turn'));
    const events500 = await h500.drain();
    expect(events500.some(e => e.type === 'final_text')).toBe(false);
    expect(events500.at(-1)).toMatchObject({
      type: 'error',
      failureKind: 'transient',
      terminationReason: 'failed',
      message: expect.stringContaining('Error 500'),
    });

    const h429 = harness();
    h429.protocol.emitSessionStarted('sess-429');
    h429.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: {
        sessionId: 'sess-429',
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: '\n⚠ agent executor error: Error 429, Status: RESOURCE_EXHAUSTED\n' },
        },
      },
    }));
    h429.state.finish(h429.protocol.buildCompletionEvents('end_turn'));
    expect((await h429.drain()).at(-1)).toMatchObject({ type: 'error', failureKind: 'rate_limit' });

    const recovered = harness();
    recovered.protocol.emitSessionStarted('sess-ok');
    recovered.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-ok', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: '\n⚠ agent executor error: transient hiccup\n' } } },
    }));
    recovered.protocol.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: { sessionId: 'sess-ok', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Recovered reply.' } } },
    }));
    recovered.state.finish(recovered.protocol.buildCompletionEvents('end_turn'));
    const recEvents = await recovered.drain();
    expect(recEvents).toContainEqual({ type: 'final_text', content: 'Recovered reply.' });
    expect(recEvents.at(-1)).toEqual({ type: 'done', sessionId: 'sess-ok', terminationReason: 'normal' });
  });

  it('clamps requested effort into advertised ACP thought_level options', () => {
    expect(selectThoughtLevel('high', ['low', 'medium', 'high'])).toBe('high');
    expect(selectThoughtLevel('max', ['low', 'medium', 'high'])).toBe('high');
    expect(selectThoughtLevel('max', ['low', 'medium', 'high', 'xhigh'])).toBe('xhigh');
    expect(selectThoughtLevel('medium', ['low', 'high'])).toBe('low');
    expect(selectThoughtLevel('low', ['medium', 'high'])).toBe('medium');
    expect(selectThoughtLevel('high', [])).toBe('high');
  });
});
