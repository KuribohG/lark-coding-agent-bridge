import { randomUUID } from 'node:crypto';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { hostToolInstructions, WORKFLOW_GUIDE, WORKFLOW_MESSAGE_INSTRUCTIONS, WORKFLOW_TOOL_INSTRUCTIONS, WORKFLOW_WAKE_INSTRUCTIONS, workflowWorkerInstructions } from '../src/engine/tools/instructions';
import { durableEvent } from '../src/engine/events';
import { archiveFinished } from '../src/engine/archive';
import { emit } from '../src/engine/kernel-store';
import { heldWork, holdSubmission, returnSubmission } from '../src/engine/work-queue';
import { storeOf } from './helpers/store';
import { WorkflowKernel } from '../src/engine/kernel';
import { stopReasonOf, WorkflowRuntime, type WorkerRunSpec, type WorkflowRoot } from '../src';
import type { ExecutionObservation, WorkflowTask, WorkflowWorkerRequest, WorkflowWorkerResult } from '../src/engine/types';

type Grant = { claimId: string; generation: number };
const cleanup: Array<() => Promise<unknown>> = [];
afterEach(async () => { for (const close of cleanup.splice(0).reverse()) await close(); });
const root: WorkflowRoot = { scopeId: 'governed', profile: 'default', agentKind: 'codex', cwdRealpath: '/workspace',
  policyFingerprint: 'policy', catalogBinding: 'root', modelSettings: {} };

/** A kernel whose native turns outlive cancellation until the test settles them. */
async function harness(options: { ledger?: boolean; path?: string } = {}) {
  let now = 1_000_000;
  const receipts = new Map<string, ExecutionObservation>();
  const lookups = new Set<string>();
  const requests: WorkflowWorkerRequest[] = [];
  const finishers = new Map<string, (result: WorkflowWorkerResult) => void>();
  const host = { resolveRoot: async () => root, wakeMain: async () => {},
    ...(options.ledger === false ? {} : { executionLedger: { lookupExecution: async (id: string, scopeId: string) => {
      lookups.add(scopeId);
      return receipts.get(id) ?? { state: 'not-submitted' as const, proof: 'fixture' };
    } } }),
    execute: async (request: WorkflowWorkerRequest) => {
      requests.push(request);
      request.onRun('run-' + request.attemptId);
      request.onSession('native-' + request.session.sessionRef);
      return new Promise<WorkflowWorkerResult>(resolve => {
        finishers.set(request.attemptId, resolve);
        // A cancelled turn may outlive its signal; only process shutdown ends this fixture on its own.
        request.signal.addEventListener('abort', () => {
          if (stopReasonOf(request.signal) === 'shutdown') resolve({ status: 'stopped', stopReason: 'shutdown', quiescence: 'unknown' });
        }, { once: true });
      });
    } };
  const open = async () => {
    const opened = new WorkflowKernel(options.path ?? ':memory:', host, () => now);
    await opened.reconcileExecutions();
    return opened;
  };
  let kernel = await open();
  cleanup.push(async () => {
    for (const finish of finishers.values()) finish({ status: 'stopped', quiescence: 'quiescent' });
    await kernel.close();
  });
  let workflowId: string | undefined;
  const state = () => {
    const current = workflowId ? kernel.state(root.scopeId, workflowId) : kernel.state(root.scopeId);
    workflowId = current?.workflowId;
    return current!;
  };
  const call = (method: string, args: Record<string, unknown> = {}) => kernel.call({ kind: 'main', scopeId: root.scopeId, allowStart: true }, method,
    { operationId: randomUUID(), workflowId: state()?.workflowId, expectedStateVersion: state()?.stateVersion, ...args });
  const worker = (request: WorkflowWorkerRequest, method: string, args: Record<string, unknown> = {}) => kernel.call({ kind: 'worker',
    scopeId: root.scopeId, workflowId: state().workflowId, taskId: request.task.taskId, attemptId: request.attemptId }, method,
  { operationId: randomUUID(), ...args });
  const claimed = async (swarm = false) => {
    await call('run_script', { goal: 'Consume work', plan: 'One member consumes one item.', script: 'return null;' });
    kernel.beginScript(root.scopeId, state().workflowId);
    await kernel.scriptWork(root.scopeId, state().workflowId, state().script!.runId, { kind: 'enqueue', key: 'item', title: 'Item' });
    if (swarm) await kernel.scriptWork(root.scopeId, state().workflowId, state().script!.runId,
      { kind: 'swarm', key: 'workers', task: 'Consume work', members: [{ name: 'A', queue: 'default' }] });
    else await kernel.scriptAgent(root.scopeId, state().workflowId, state().script!.runId, { key: 'member', member: 'A', prompt: 'Consume the queue' });
    await kernel.tick();
    await vi.waitFor(() => expect(requests).toHaveLength(1));
    const request = requests[0]!;
    await vi.waitFor(() => expect(state().tasks[0]!.status).toBe('running'));
    return { request, grant: await worker(request, 'claim_work') as Grant };
  };
  return { get kernel() { return kernel; }, state, call, worker, requests, receipts, lookups, finishers, claimed,
    advance: (milliseconds: number) => { now += milliseconds; },
    deadline: () => state().deadlineAt - now,
    restart: async () => { await kernel.close(); kernel = await open(); },
    settle: (status: string) => vi.waitFor(() => expect(state().tasks[0]!.status).toBe(status)) };
}

// Stand in for the train accepting the handoff, then exercise its real conflict path three times.
async function returnedClaim(h: Awaited<ReturnType<typeof harness>>, swarm = false, deferLast = false) {
  const { request, grant } = await h.claimed(swarm);
  const store = storeOf(h.kernel);
  let held = grant;
  for (let attempt = 1; attempt <= 3; attempt++) {
    if (attempt > 1) held = await h.worker(request, 'claim_work') as Grant;
    store.transact(() => {
      const state = store.state(root.scopeId)!;
      emit(state, { type: 'claim_submitted', claimId: held.claimId,
        landing: { since: 1_000_000, targetCommit: 'base', headCommit: 'same', commits: 1 } });
      if (!deferLast || attempt < 3) returnSubmission(state, held, 1_000_000, { status: 'conflict' });
    });
  }
  if (deferLast) return { request, held };
  expect(h.state().workQueue!.items[0]!.landing).toMatchObject({ status: 'returned', attempts: 3 });
  expect(await h.worker(request, 'claim_work')).toBeNull();
  const live = store.state(root.scopeId)!;
  expect(heldWork(live, live.tasks[0]!)).toBeUndefined();
  return { request, held };
}

describe('claims held for a repair turn', () => {
  it('adopts a late return after the original settled turn has been archived', async () => {
    const h = await harness();
    const { request, held } = await returnedClaim(h, false, true);
    h.finishers.get(request.attemptId)!({ status: 'completed', text: 'submitted', quiescence: 'quiescent' });
    await h.settle('result_ready');
    const next = async (key: string, count: number) => {
      await h.kernel.scriptAgent(root.scopeId, h.state().workflowId, h.state().script!.runId,
        { key, member: 'A', prompt: key });
      await h.kernel.tick();
      await vi.waitFor(() => expect(h.requests).toHaveLength(count));
      return h.requests[count - 1]!;
    };
    const other = await next('other', 2);
    h.finishers.get(other.attemptId)!({ status: 'completed', text: 'other', quiescence: 'quiescent' });
    await vi.waitFor(() => expect(h.state().tasks[1]!.status).toBe('result_ready'));
    // The queue can take longer than the archive window. Reduce the batch size for this fixture.
    const store = storeOf(h.kernel);
    h.advance(5 * 60_000);
    store.transact(() => holdSubmission(store.state(root.scopeId)!, held, 1_300_000));
    h.advance(6 * 60_000);
    store.transact(() => expect(archiveFinished(store.state(root.scopeId)!, 1_660_000, undefined, 1)).toBe(1));
    expect(h.state().tasks.some(task => task.taskId === request.task.taskId)).toBe(false);
    store.transact(() => returnSubmission(store.state(root.scopeId)!, held, 1_660_000, { status: 'conflict' }));
    const repair = await next('repair', 3);
    const token = { claimId: held.claimId, generation: held.generation };
    expect(await h.worker(repair, 'claim_work')).toMatchObject(token);
    await expect(h.worker(repair, 'complete_work', { ...token, result: 'repaired' })).resolves.toMatchObject({ status: 'completed' });
  });

  it.each([true, false])('adopts the same grant once after settlement (ledger %s)', async ledger => {
    const h = await harness({ ledger });
    const { request, held } = await returnedClaim(h);
    h.finishers.get(request.attemptId)!({ status: 'completed', text: 'returned', quiescence: 'quiescent' });
    await h.settle('result_ready');
    await h.kernel.scriptAgent(root.scopeId, h.state().workflowId, h.state().script!.runId,
      { key: 'repair', member: 'A', prompt: 'Repair returned work' });
    await h.kernel.tick();
    await vi.waitFor(() => expect(h.requests).toHaveLength(2));
    const next = h.requests[1]!;
    const token = { claimId: held.claimId, generation: held.generation };
    expect(await h.worker(next, 'claim_work')).toMatchObject(token);
    expect(h.state().workQueue!.claims.filter(c => c.status === 'active')).toMatchObject([{ id: held.claimId, attemptId: next.attemptId }]);
    await expect(h.worker(request, 'complete_work', { ...token, result: 'late' })).rejects.toThrow('inactive');
    await expect(h.worker(next, 'complete_work', { ...token, result: 'repaired' })).resolves.toMatchObject({ status: 'completed' });
  });

  it.each([true, false])('releases a settled reservation after retirement (ledger %s)', async ledger => {
    const h = await harness({ ledger });
    const { request } = await returnedClaim(h, true);
    h.finishers.get(request.attemptId)!({ status: 'completed', text: 'returned', quiescence: 'quiescent' });
    await h.settle('result_ready');
    await h.call('staff_swarm', { swarm: 'workers', retire: ['A'] });
    await h.kernel.tick();
    expect(h.state().workQueue!.items[0]!.status).toBe('pending');
    expect(h.state().workQueue!.claims.filter(c => c.status === 'active')).toEqual([]);
  });

  it('does not strand a retired reservation when cancellation precedes the next tick', async () => {
    const h = await harness();
    const { request } = await returnedClaim(h, true);
    h.finishers.get(request.attemptId)!({ status: 'completed', text: 'returned', quiescence: 'quiescent' });
    await h.settle('result_ready');
    await h.call('staff_swarm', { swarm: 'workers', retire: ['A'] });
    await h.call('cancel_workflow');
    expect(h.state().status).toBe('cancelled');
    expect(h.state().workQueue!.items[0]!.status).toBe('cancelled');
    expect(h.state().workQueue!.claims.filter(c => c.status === 'active')).toEqual([]);
  });

  it('revokes both the reservation and current claim on retirement without accepting a late result', async () => {
    const h = await harness();
    const { request } = await returnedClaim(h, true);
    await h.kernel.scriptWork(root.scopeId, h.state().workflowId, h.state().script!.runId,
      { kind: 'enqueue', key: 'other', title: 'Other' });
    const { claimId, generation } = await h.worker(request, 'claim_work') as Grant;
    await h.call('staff_swarm', { swarm: 'workers', retire: ['A'] });
    await h.kernel.tick();
    const active = h.state().workQueue!.claims.filter(c => c.status === 'active');
    expect(active).toHaveLength(2);
    expect(active.every(c => c.frozen)).toBe(true);
    await expect(h.worker(request, 'complete_work', { claimId, generation, result: 'late' })).resolves.toMatchObject({ revoked: true });
    h.finishers.get(request.attemptId)!({ status: 'completed', text: 'retired', quiescence: 'quiescent' });
    await h.settle('result_ready');
    expect(h.state().workQueue!.items.map(i => i.status)).toEqual(['pending', 'pending']);
    expect(h.state().workQueue!.claims.filter(c => c.status === 'active')).toEqual([]);
  });

  it('preserves the original repair timeout through a ledger restart', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'claim-restart-'));
    cleanup.push(() => rm(dir, { recursive: true, force: true }));
    const h = await harness({ path: join(dir, 'workflow.sqlite') });
    const { request } = await returnedClaim(h);
    h.finishers.get(request.attemptId)!({ status: 'completed', text: 'returned', quiescence: 'quiescent' });
    await h.settle('result_ready');
    h.advance(29 * 60_000);
    await h.restart();
    const claim = h.state().workQueue!.claims.at(-1)!;
    expect(claim.frozen).not.toBe(true);
    expect(claim.heldUntil).toBe(1_000_000 + 30 * 60_000);
    await h.call('resume');
    await h.kernel.tick();
    expect(h.state().workQueue!.items[0]!.status).toBe('claimed');
    h.advance(60_001);
    await h.kernel.tick();
    expect(h.state().workQueue!.items[0]!.status).toBe('pending');
    expect(h.state().workQueue!.claims.filter(c => c.status === 'active')).toEqual([]);
  });

  it('does not expire a returned claim while the ledger attempt is still running', async () => {
    const h = await harness();
    await returnedClaim(h);
    h.advance(30 * 60_000 + 1);
    await h.kernel.tick();
    expect(h.state().workQueue!.claims.at(-1)).toMatchObject({ frozen: true, status: 'active' });
  });

  it.each([false, true])('keeps an uncertain writer fenced after the repair timeout, late return=%s', async late => {
    const h = await harness();
    const { request, held } = await returnedClaim(h, false, late);
    h.receipts.set(request.executionId, { state: 'unknown' });
    h.finishers.get(request.attemptId)!({ status: 'unknown', quiescence: 'unknown' });
    await h.settle('unknown');
    if (late) {
      const store = storeOf(h.kernel);
      store.transact(() => returnSubmission(store.state(root.scopeId)!, held, 1_000_000, { status: 'conflict' }));
    }
    expect(h.state().workQueue!.claims.at(-1)).toMatchObject({ frozen: true, status: 'active' });
    h.advance(30 * 60_000 + 1);
    await h.kernel.tick();
    expect(h.state().workQueue!.claims.at(-1)).toMatchObject({ frozen: true, status: 'active' });
    h.receipts.set(request.executionId, { state: 'completed', result: { status: 'stopped', quiescence: 'quiescent' } });
    await h.kernel.reconcileExecutions();
    expect(h.state().workQueue!.items[0]!.status).toBe('pending');
  });
});

describe('workflow kernel with a host execution ledger', () => {
  it.each(['cancel_workflow', 'pause'])('rejects a late success after restarting a committed %s', async method => {
    const dir = await mkdtemp(join(tmpdir(), 'cancel-recovery-'));
    cleanup.push(() => rm(dir, { recursive: true, force: true }));
    const h = await harness({ path: join(dir, 'live.sqlite') });
    const { request } = await h.claimed();
    const { executionId } = request;
    const workflowId = h.state().workflowId;
    const refs = h.state().artifacts.map(entry => entry.ref);
    await h.call(method);
    // Reopen exactly the committed cancellation, before the old executor acknowledges its signal.
    const path = join(dir, 'crash.sqlite');
    await storeOf(h.kernel).db.backup(path);
    const receipts = new Map<string, ExecutionObservation>();
    const recovered = new WorkflowKernel(path, {
      resolveRoot: async () => root, wakeMain: async () => {},
      execute: async () => { throw new Error('Unexpected resubmission'); },
      executionLedger: { lookupExecution: async id => receipts.get(id) ?? { state: 'unknown' } },
    });
    cleanup.push(() => recovered.close());
    const state = () => recovered.state(root.scopeId, workflowId)!;
    await recovered.reconcileExecutions();
    expect(state().tasks[0]).toMatchObject({ status: 'unknown', quiescence: 'unknown' });
    expect(state().workQueue!.claims[0]).toMatchObject({ status: 'active', frozen: true });
    const pending = state().status;
    receipts.set(executionId, { state: 'completed', result: { status: 'completed', quiescence: 'quiescent', text: 'late' } });
    expect(await recovered.reconcileExecutions()).toEqual({ failures: [] });
    expect(state().tasks[0]).toMatchObject({ status: 'cancelled', quiescence: 'quiescent', resultRefs: [] });
    expect(state().artifacts.map(entry => entry.ref)).toEqual(refs);
    expect(state().workQueue!.claims[0]!.status).toBe('cancelled');
    if (method === 'cancel_workflow') {
      expect(pending).toBe('cancelling');
      expect(state()).toMatchObject({ status: 'cancelled', script: { status: 'cancelled' } });
      expect(state().workQueue!.items[0]!.status).toBe('cancelled');
      expect(recovered.state(root.scopeId)).toBeUndefined();
    } else {
      expect(state().status).toBe('interrupted');
      expect(state().workQueue!.items[0]!.status).toBe('pending');
    }
    await expect(recovered.notifyExecution(root.scopeId, workflowId, executionId)).resolves.toMatchObject({ accepted: true });
    expect(state().tasks[0]!.resultRefs).toEqual([]);
  });

  it('only sends a stop signal after the cancellation transaction commits', async () => {
    const h = await harness();
    const { request } = await h.claimed();
    const store = storeOf(h.kernel);
    const modes: unknown[] = [];
    let rollback = true;
    store.beforeCommit = events => {
      if (!events.some(event => event.type === 'workflow_cancel_requested')) return;
      modes.push(store.db.pragma('synchronous', { simple: true }));
      if (rollback) throw new Error('injected failure');
    };
    await expect(h.call('cancel_workflow')).rejects.toThrow('injected failure');
    expect(request.signal.aborted).toBe(false);
    expect(h.state().tasks[0]!.status).toBe('running');
    rollback = false;
    let inTransaction: boolean | undefined;
    request.signal.addEventListener('abort', () => { inTransaction = store.db.inTransaction; });
    await h.call('cancel_workflow');
    expect(inTransaction).toBe(false);
    expect(modes).toEqual([2, 2]);
    for (const event of ['workflow_cancel_requested', 'execution_stop_requested', 'task_cancelled', 'task_script_cancelled'])
      expect(durableEvent(event), event).toBe(true);
  });

  it('freezes a claim on cancel until the old native turn proves quiescence', async () => {
    const h = await harness();
    const { request, grant } = await h.claimed();
    await h.call('cancel_workflow');
    expect(h.state()).toMatchObject({ status: 'cancelling' });
    expect(h.state().tasks[0]!.status).toBe('cancelling');
    expect(h.state().workQueue!.claims[0]).toMatchObject({ status: 'active', frozen: true });
    expect(h.state().workQueue!.items[0]!.status).toBe('claimed');
    await expect(h.worker(request, 'complete_work', { ...grant, result: 'late' })).rejects.toThrow();

    h.finishers.get(request.attemptId)!({ status: 'stopped', quiescence: 'quiescent' });
    await h.settle('cancelled');
    expect(h.state().status).toBe('cancelled');
    expect(h.state().workQueue!.items[0]!.status).toBe('cancelled');
    expect(h.state().workQueue!.claims[0]!.status).not.toBe('active');
    expect([...h.lookups]).toEqual([root.scopeId]);
  });

  it('resumes a quiescent paused turn as a new execution in the same native conversation', async () => {
    const h = await harness();
    const { request } = await h.claimed();
    await h.call('pause');
    const stopped: WorkflowWorkerResult = { status: 'stopped', quiescence: 'quiescent' };
    h.receipts.set(request.executionId, { state: 'completed', result: stopped });
    h.finishers.get(request.attemptId)!(stopped);
    await h.settle('cancelled');
    const nativeSessionId = h.state().sessions[0]!.nativeSessionId;
    await h.call('resume');
    h.kernel.beginScript(root.scopeId, h.state().workflowId);
    await h.kernel.scriptAgent(root.scopeId, h.state().workflowId, h.state().script!.runId,
      { key: 'member', member: 'A', prompt: 'Consume the queue' });
    await h.kernel.tick();
    await vi.waitFor(() => expect(h.requests).toHaveLength(2));
    const resumed = h.requests[1]!;
    expect(resumed.executionId).not.toBe(request.executionId);
    expect(resumed.logicalCallId).toBe(request.logicalCallId);
    expect(resumed.session.nativeSessionId).toBe(nativeSessionId);
    expect(resumed.session.sessionRef).toBe(request.session.sessionRef);
    const complete: WorkflowWorkerResult = { status: 'completed', quiescence: 'quiescent', text: 'continued' };
    h.receipts.set(resumed.executionId, { state: 'completed', result: complete });
    h.finishers.get(resumed.attemptId)!(complete);
    await h.settle('result_ready');
    expect(h.state().tasks[0]!.attempts).toHaveLength(2);
    expect(h.state().tasks[0]!.resultRefs).toHaveLength(1);
  });

  it('revokes at once and waits for termination even without a ledger', async () => {
    const h = await harness({ ledger: false });
    const { request } = await h.claimed();
    await h.call('cancel_workflow');
    expect(h.state().status).toBe('cancelled');
    expect(h.state().workQueue!.claims[0]).toMatchObject({ status: 'active', frozen: true });
    expect(h.state().workQueue!.items[0]!.status).toBe('claimed');
    h.finishers.get(request.attemptId)!({ status: 'completed', text: 'late' });
    await h.settle('cancelled');
    expect(h.state().workQueue!.claims[0]!.status).toBe('cancelled');
    expect(h.state().workQueue!.items[0]!.status).toBe('cancelled');
  });

  it('keeps a turn unknown until the host proves it was never submitted', async () => {
    const h = await harness();
    const { request } = await h.claimed();
    const executionId = h.state().tasks[0]!.attempts[0]!.executionId!;
    await h.call('cancel_workflow');
    h.receipts.set(executionId, { state: 'unknown', reason: 'native settlement lost' });
    h.finishers.get(request.attemptId)!({ status: 'stopped', quiescence: 'unknown', error: 'native settlement lost' });
    await h.settle('unknown');
    expect(h.state()).toMatchObject({ status: 'cancelling' });
    expect(h.state().workQueue!.claims[0]).toMatchObject({ status: 'active', frozen: true });

    h.receipts.set(executionId, { state: 'not-submitted', proof: 'host proof' });
    await h.kernel.reconcileExecutions();
    await h.settle('cancelled');
    expect(h.state().status).toBe('cancelled');
  });

  it('marks a submitted attempt unknown across a restart and settles its durable completion once', async () => {
    const directory = await mkdtemp(join(tmpdir(), 'governed-execution-'));
    cleanup.push(() => rm(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 }));
    const h = await harness({ path: join(directory, 'workflow.sqlite') });
    await h.claimed();
    const executionId = h.state().tasks[0]!.attempts[0]!.executionId!;
    h.receipts.set(executionId, { state: 'unknown' });
    await h.restart();
    expect(h.state().tasks[0]).toMatchObject({ status: 'unknown', quiescence: 'unknown' });
    expect(h.requests).toHaveLength(1);

    const result: WorkflowWorkerResult = { status: 'completed', quiescence: 'quiescent', text: 'stored answer' };
    h.receipts.set(executionId, { state: 'completed', result });
    await h.kernel.reconcileExecutions();
    expect(h.state().tasks[0]).toMatchObject({ status: 'result_ready' });
    expect(h.state().tasks[0]!.resultRefs).toHaveLength(1);
    await expect(h.kernel.notifyExecution(root.scopeId, h.state().workflowId, executionId))
      .resolves.toMatchObject({ state: 'completed', accepted: true });
    expect(h.state().tasks[0]!.resultRefs).toHaveLength(1);
    h.receipts.set(executionId, { state: 'completed', result: { ...result, text: 'changed' } });
    await expect(h.kernel.notifyExecution(root.scopeId, h.state().workflowId, executionId)).rejects.toThrow('completion changed');
    expect(h.requests).toHaveLength(1);
  });

  it.each([[true, 'deadline'], [false, undefined]])('fails a script at its deadline (ledger %s)', async (ledger, stopReason) => {
    const h = await harness({ ledger });
    const { request } = await h.claimed();
    h.advance(h.deadline() + 1);
    await h.kernel.tick();
    expect(h.state().script).toMatchObject({ status: 'failed', error: 'Workflow deadline reached' });
    expect(h.state().script!.stopReason).toBe(stopReason);
    expect(h.state().workQueue!.claims[0]!.frozen).toBe(true);
    expect(h.state().workQueue!.items[0]!.status).toBe('claimed');
    h.finishers.get(request.attemptId)!({ status: 'stopped', quiescence: 'quiescent' });
    await h.settle('cancelled');
    expect(h.state().workQueue!.items[0]!.status).toBe('pending');
  });

  it('never expires a claim from under a running governed turn', async () => {
    const h = await harness();
    const { request } = await h.claimed();
    h.advance(h.state().workQueue!.claims[0]!.leaseUntil - 1_000_000 + 1);
    await h.kernel.tick();
    expect(h.state().workQueue!.claims[0]).toMatchObject({ status: 'active', frozen: true });
    expect(h.state().workQueue!.items[0]!.status).toBe('claimed');
    expect(h.state().tasks[0]!.status).toBe('cancelling');
    expect(request.signal.aborted).toBe(true);
  });
});

describe('workflow runtime with host tools', () => {
  it('names no shell CLI in any instruction', () => {
    const member = { agentId: 'member', workflowTool: true } as WorkflowTask;
    const oneShot = {} as WorkflowTask;
    for (const text of [WORKFLOW_TOOL_INSTRUCTIONS, WORKFLOW_WAKE_INSTRUCTIONS, WORKFLOW_MESSAGE_INSTRUCTIONS, WORKFLOW_GUIDE, workflowWorkerInstructions(member), workflowWorkerInstructions(oneShot)]) {
      expect(hostToolInstructions(text)).not.toContain('AGENT_WORKFLOW_CLI');
    }
    expect(hostToolInstructions(WORKFLOW_TOOL_INSTRUCTIONS)).toContain('workflow_call');
    expect(hostToolInstructions(workflowWorkerInstructions(member))).toContain('workflow_call({method:"run_workflow"');
  });

  it('gives a governed worker one native turn, a host tool and input references it can read', async () => {
    const receipts = new Map<string, ExecutionObservation>();
    const specs: WorkerRunSpec[] = [];
    const runtime = new WorkflowRuntime({
      path: ':memory:', hostTools: true, resolveRoot: async () => root, wakeMain: async () => {},
      executionLedger: { lookupExecution: async id => receipts.get(id) ?? { state: 'not-submitted', proof: 'fixture' } },
      runner: {
        async start(spec) {
          specs.push(spec);
          await spec.validateBeforeRun();
          const text = specs.length === 1 ? 'first answer' : 'not json';
          return {
            runId: `run-${specs.length}`, result: Promise.resolve('completed'), stop: async () => {},
            waitForExit: async () => false, waitForQuiescence: async () => ({ state: 'quiescent' }), stopReason: () => undefined,
            async *events() {
              yield { type: 'session', nativeSessionId: `native-${specs.length}` };
              yield { type: 'final_text', text };
              receipts.set(spec.executionId, { state: 'completed', result: { status: 'completed', quiescence: 'quiescent', text } });
              yield { type: 'done', normal: true };
            },
          };
        },
      },
    });
    await runtime.start();
    cleanup.push(() => runtime.close());
    const main = runtime.bindMain(root.scopeId, 'start');
    expect(main.env).toEqual({});
    expect(main.instructions).not.toContain('AGENT_WORKFLOW_CLI');
    await main.call!('run_script', { operationId: randomUUID(), goal: 'read', plan: 'One worker reads the result of another.',
      script: 'const first = await agent("first", {key:"a"}); return await agent("second", {key:"b", inputs:["a"], output:"json"});' });
    await vi.waitFor(async () => {
      await runtime.tick();
      expect(runtime.kernel.state(root.scopeId)!.tasks.map(task => task.status)).toEqual(['result_ready', expect.stringMatching(/^(result_ready|failed)$/)]);
    });
    expect(specs).toHaveLength(2);
    for (const spec of specs) {
      expect(spec.env).toEqual({});
      expect(spec.systemPrompt).not.toContain('AGENT_WORKFLOW_CLI');
      expect(spec.workflowTools!.definitions).toHaveLength(1);
    }
    expect(specs[1]!.prompt).toContain('workflow_call({method:"read_artifact"');
    expect(specs[1]!.prompt).not.toContain('AGENT_WORKFLOW_CLI');
  });
});
