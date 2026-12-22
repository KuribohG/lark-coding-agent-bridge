import { afterEach, describe, expect, it, vi } from 'vitest';
import { QuestionBroker, type QuestionEvent } from '../../../src/runtime/questions';
import type { SessionCatalogIdentity } from '../../../src/session/catalog';

const scope = 'oc_chat:omt_topic';
const identity: SessionCatalogIdentity = { scopeId: scope, agentId: 'claude', cwdRealpath: '/repo', policyFingerprint: 'run-fp' };
const event: QuestionEvent = { type: 'user_input', id: 'req-1', mode: 'blocking', sessionId: 'sess-1',
  questions: [{ question: 'Where?', options: [{ label: 'A' }, { label: 'B' }] }] };
const context = {
  runId: 'run-1',
  identity,
  conversationId: 'oc_chat',
  actorId: 'ou_user',
  messageId: 'om_1',
  origin: undefined,
  allowQueue: true,
  isCancelled: () => false,
};

afterEach(() => vi.useRealTimers());

function setup(options: { present?: () => Promise<string | undefined>; blockingTimeoutMs?: number } = {}) {
  const answerUserInput = vi.fn(async (): Promise<'accepted' | 'inactive'> => 'accepted');
  const handle = { run: { runId: 'run-1', answerUserInput }, interrupted: false };
  const present = vi.fn(options.present ?? (async () => 'om_card'));
  const broker = new QuestionBroker({
    presenter: { present, settle: async () => undefined, forget: () => undefined },
    activeRuns: { get: () => handle, generation: () => 0 } as never,
    delivery: { prompt: async () => '', queue: async () => true },
    followups: {} as never,
    catalog: { activeFor: () => ({ sessionId: 'sess-1' }) } as never,
    blockingTimeoutMs: options.blockingTimeoutMs,
  });
  return { broker, handle, answerUserInput, present };
}

async function publishAndAnswer(broker: QuestionBroker, answerIdentity: SessionCatalogIdentity) {
  await broker.publish(event, context);
  const [request] = [...(broker as unknown as { requests: Map<string, { id: string }> }).requests.values()];
  return broker.answer({ requestId: request!.id, ref: 'om_card', scope, conversationId: 'oc_chat', actorId: 'ou_user',
    identity: answerIdentity, answers: [['A']], verify: () => true });
}

function privateState(broker: QuestionBroker) {
  return broker as unknown as {
    requests: Map<string, { id: string; status?: string }>;
    timers: Map<string, NodeJS.Timeout>;
  };
}

describe('QuestionBroker', () => {
  it('delivers a matching answer to the waiting run', async () => {
    const { broker, answerUserInput } = setup();
    const result = await publishAndAnswer(broker, identity);
    expect(result.kind).toBe('settled');
    expect(answerUserInput).toHaveBeenCalledWith('req-1', { answers: [['A']] });
  });

  it('declines a stale blocking request so the waiting run does not hang', async () => {
    const { broker, answerUserInput } = setup();
    const result = await publishAndAnswer(broker, { ...identity, policyFingerprint: 'other-fp' });
    expect(result).toMatchObject({ kind: 'settled', request: { status: expect.stringContaining('任务已按默认假设继续') } });
    expect(answerUserInput).toHaveBeenCalledWith('req-1', { declined: expect.any(String) });
  });

  it('leaves an interrupted run alone when the answer is stale', async () => {
    const { broker, handle, answerUserInput } = setup();
    handle.interrupted = true;
    const result = await publishAndAnswer(broker, { ...identity, policyFingerprint: 'other-fp' });
    expect(result).toMatchObject({ kind: 'settled', request: { status: expect.stringContaining('原任务已停止') } });
    expect(answerUserInput).not.toHaveBeenCalled();
  });

  it('reports the plain stale status when the native decline fails', async () => {
    const { broker, answerUserInput } = setup();
    answerUserInput.mockRejectedValueOnce(new Error('closed'));
    const result = await publishAndAnswer(broker, { ...identity, policyFingerprint: 'other-fp' });
    expect(result).toMatchObject({ kind: 'settled', request: { status: expect.stringContaining('原任务已停止') } });
  });

  it('does not decline an async question when its presentation fails', async () => {
    const { broker, answerUserInput } = setup({ present: async () => { throw new Error('card and text unavailable'); } });
    const asyncEvent: QuestionEvent = { ...event, mode: 'async' };

    await expect(broker.publish(asyncEvent, context)).rejects.toThrow('card and text unavailable');

    expect(answerUserInput).not.toHaveBeenCalled();
    expect(privateState(broker).requests.size).toBe(0);
    expect(privateState(broker).timers.size).toBe(0);
  });

  it('declines a blocking question natively when its presentation fails', async () => {
    const presentationError = new Error('card and text unavailable');
    const { broker, answerUserInput } = setup({ present: async () => { throw presentationError; } });

    await expect(broker.publish(event, context)).resolves.toBeUndefined();

    expect(answerUserInput).toHaveBeenCalledOnce();
    expect(answerUserInput).toHaveBeenCalledWith('req-1', { declined: expect.stringContaining('问题未能显示') });
    expect(privateState(broker).requests.size).toBe(0);
    expect(privateState(broker).timers.size).toBe(0);
  });

  it('removes an unpresented blocking question when the native run is already inactive', async () => {
    const { broker, answerUserInput } = setup({ present: async () => { throw new Error('card and text unavailable'); } });
    answerUserInput.mockResolvedValueOnce('inactive');

    await expect(broker.publish(event, context)).resolves.toBeUndefined();

    expect(answerUserInput).toHaveBeenCalledOnce();
    expect(privateState(broker).requests.size).toBe(0);
    expect(privateState(broker).timers.size).toBe(0);
  });

  it('keeps the timeout and retries a native decline if presentation cleanup is not confirmed', async () => {
    vi.useFakeTimers();
    const { broker, answerUserInput } = setup({
      present: async () => { throw new Error('card and text unavailable'); },
      blockingTimeoutMs: 60_000,
    });
    answerUserInput
      .mockRejectedValueOnce(new Error('control channel closed'))
      .mockRejectedValueOnce(new Error('control channel still closed'));

    await expect(broker.publish(event, context)).rejects.toThrow('card and text unavailable');
    expect(privateState(broker).requests.size).toBe(1);
    expect(privateState(broker).timers.size).toBe(1);
    expect(privateState(broker).requests.values().next().value?.status).toBeUndefined();

    await vi.advanceTimersByTimeAsync(60_000);

    expect(answerUserInput).toHaveBeenCalledTimes(2);
    expect(privateState(broker).timers.size).toBe(1);

    await vi.advanceTimersByTimeAsync(30_000);

    expect(answerUserInput).toHaveBeenCalledTimes(3);
    expect(privateState(broker).timers.size).toBe(0);
    expect(privateState(broker).requests.values().next().value?.status).toContain('任务已按默认假设继续');
  });

  it('lets an answer already in progress own the request when presentation later fails', async () => {
    let rejectPresentation!: (error: Error) => void;
    const presentation = new Promise<string | undefined>((_, reject) => { rejectPresentation = reject; });
    const { broker, answerUserInput } = setup({ present: () => presentation });
    const publishing = broker.publish(event, context);
    await vi.waitFor(() => expect(privateState(broker).requests.size).toBe(1));
    const request = privateState(broker).requests.values().next().value!;

    const answered = await broker.answer({
      requestId: request.id,
      scope,
      conversationId: 'oc_chat',
      actorId: 'ou_user',
      identity,
      answers: [['A']],
      verify: () => true,
    });
    rejectPresentation(new Error('card and text unavailable'));
    await expect(publishing).resolves.toBeUndefined();

    expect(answered.kind).toBe('settled');
    expect(answerUserInput).toHaveBeenCalledOnce();
    expect(answerUserInput).toHaveBeenCalledWith('req-1', { answers: [['A']] });
  });
});
