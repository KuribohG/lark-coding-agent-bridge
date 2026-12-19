import { describe, expect, it } from 'vitest';
import { sendMessage } from '../src/engine/durable-agents';
import { emit } from '../src/engine/kernel-store';
import { bindSwarm, finishSwarm, type parseSwarm } from '../src/engine/swarm';
import { staffSwarm } from '../src/engine/swarm-staffing';
import { execution, member, setup, swarm as roster } from './helpers/swarm';

/** Leave a second member in a turn to keep the swarm open during staffing changes. */
function crew(maxTurns = 3) {
  const { store, state, pump } = setup([]);
  const spec: ReturnType<typeof parseSwarm> = { key: 's', task: 'task', maxTurns, members: [
    { name: 'worker', selection: { agentKind: 'codex' }, workspace: 'tree' },
    { name: 'peer', selection: { agentKind: 'codex' } },
  ] };
  const cleaning = new Set<string>();
  const bind = () => bindSwarm(state, spec, [execution, execution], 1_000, cleaning);
  store.transact(bind);
  pump();
  const swarm = state.swarms![0]!;
  const worker = swarm.members[0]!;
  const staff = (input: Record<string, unknown>) => store.transact(() => staffSwarm(state, { input }, undefined, 1_000));
  const fail = () => {
    store.transact(() => emit(state, { type: 'task_failed', taskId: worker.taskId!, error: 'failed turn' }));
    pump();
  };
  const replay = () => store.transact(() => {
    emit(state, { type: 'script_replayed', runId: 'again', counted: false });
    emit(state, { type: 'script_started' });
    bind();
  });
  return { state, store, pump, swarm, worker, staff, fail, replay, cleaning };
}

describe('swarm member lifecycle', () => {
  it('requires an auditable fresh-tip sweep before freezing after queued work ran', () => {
    const { store, state } = setup(
      [roster('s', [member('lead'), member('worker', { queue: 'default' })], { lead: 'lead' })],
      [{ id: 'done', key: 'done', digest: 'done', title: 'Done', input: null, resources: [], maxAttempts: 1, generation: 0,
        status: 'completed', progress: { version: 0, state: null }, createdAt: 1, updatedAt: 2 }],
    );
    expect(() => finishSwarm(state, 'lead', { result: 'complete' }))
      .toThrow('Reassess the goal against the latest landing tip');
    const sweep = ['Reviewed recent failures, remaining test gaps and performance opportunities at the latest tip'];
    expect(store.transact(() => finishSwarm(state, 'lead', { result: 'complete', sweep }))).toEqual({ finishing: true, sweep });
    expect(state.swarms![0]!.finish).toEqual({ result: 'complete', sweep });
  });

  it('reuses the turn once automatically and on explicit revival, without a second call or wake-up', () => {
    const { state, worker, staff, fail, pump } = crew();
    const task = state.tasks[0]!;
    fail();
    expect(task.status).toBe('queued');
    expect(worker).toMatchObject({ taskId: task.taskId, autoRevived: 1, turns: 0 });
    fail();
    expect(worker.stopped).toBe('failed');
    expect(staff({ revive: 'failed' }).revived).toEqual(['worker']);
    expect(worker.retryPending).toBe(true);
    expect(task.status).toBe('failed');
    pump();
    expect(task.status).toBe('queued');
    fail();
    expect(worker.stopped).toBe('failed');
    expect(state.script!.calls.filter(call => call.taskId === task.taskId)).toHaveLength(1);
    expect(worker.turns).toBe(0);
  });

  it('lets a retired turn end without an automatic retry and permits replacement under its old name', () => {
    const { worker, state, staff, fail, pump } = crew();
    const old = worker.taskId;
    staff({ retire: ['worker'] });
    expect(state.tasks[0]!.status).toBe('queued');
    fail();
    expect(worker.stopped).toBe('retired');
    expect(state.tasks[0]!.status).toBe('failed');
    staff({ replace: ['worker'], brief: 'new assignment' });
    expect(worker.takeover).toEqual({ was: 'retired', brief: 'new assignment' });
    expect(worker.taskId).toBeUndefined();
    expect(state.script!.calls.some(call => call.taskId === old)).toBe(false);
    pump();
    expect(worker).toMatchObject({ sessions: 2, workspace: 'tree', turns: 1 });
    expect(worker.taskId).not.toBe(old);
    expect(worker.takeover).toBeUndefined();
  });

  it('returns undelivered mail to a new session and keeps the last finished turn as its cursor', () => {
    const { state, worker, staff, fail, pump, store } = crew(1);
    const taskId = worker.taskId!;
    store.transact(() => {
      emit(state, { type: 'attempt_started', taskId, attempt: { attemptId: 'first', startedAt: 10, sessionGeneration: 1 } });
      emit(state, { type: 'attempt_ended', taskId, at: 20, result: 'done', status: 'result_ready' });
      emit(state, { type: 'member_turn_completed', taskId });
      sendMessage(state, 'worker', 'still needed', 30);
    });
    pump();
    const abandoned = worker.taskId!;
    const message = state.mailbox!.messages[0]!;
    expect(message.receiptId).toBeDefined();
    fail();
    fail();
    expect(worker.turns).toBe(1);
    staff({ maxTurns: 2, replace: ['worker'] });
    expect(message.receiptId).toBeUndefined();
    expect(state.agents![0]!.lastTurnId).toBe(taskId);
    expect(state.script!.calls.some(call => call.taskId === abandoned)).toBe(false);
    expect(worker.autoRevived).toBeUndefined();
    pump();
    expect(worker.turns).toBe(2);
    expect(state.tasks.at(-1)!.inputMessageIds).toEqual([message.id]);
    expect(state.mailbox!.receipts.find(receipt => receipt.id === message.receiptId)?.turnId).toBe(worker.taskId);
  });

  it('revives eligible failures in a mixed roster and leaves retired and cleaned members stopped', () => {
    const { store, state } = setup([roster('s', [
      member('cleaned', { stopped: 'failed', cleaned: true }),
      member('retry', { stopped: 'failed', workspace: 'live' }),
      member('gone', { stopped: 'retired' }),
    ])]);
    const result = store.transact(() => staffSwarm(state, { input: { revive: 'failed' } }, undefined, 1_000));
    expect(result.revived).toEqual(['retry']);
    expect(state.swarms![0]!.members.map(m => m.stopped)).toEqual(['failed', undefined, 'retired']);
  });

  it.each(['revive', 'replace'])('rejects an explicit %s of a cleaned member', action => {
    const { store, state } = setup([roster('s', [member('worker', { stopped: 'failed', cleaned: true })])]);
    expect(() => store.transact(() => staffSwarm(state, { input: { [action]: ['worker'] } }, undefined, 1_000)))
      .toThrow("Member worker's worktree was cleaned; add a replacement instead");
  });

  it('settles a cleaned member revived by an old journal once, before dispatching its pending retry', () => {
    const { state, store, swarm, worker, fail, pump } = crew();
    fail();
    fail();
    store.transact(() => {
      emit(state, { type: 'swarm_member_workspace_cleaned', swarmId: swarm.id, member: 'worker' });
      emit(state, { type: 'swarm_member_revived', swarmId: swarm.id, member: 'worker', retry: true });
      emit(state, { type: 'swarm_rebound', swarmId: swarm.id, runId: 'run', retryPending: ['worker'] });
    });
    expect(worker.stopped).toBeUndefined();
    expect(pump().changed).toBe(true);
    expect(worker.stopped).toBe('failed');
    expect(state.tasks[0]!.status).toBe('failed');
    expect(pump().changed).toBe(false);
  });

  it.each(['available', 'cleaning', 'cleaned'])('reopens only recoverable failures after a replay (worktree=%s)', worktree => {
    const { store, state, worker, swarm, staff, fail, replay, pump, cleaning } = crew();
    const available = worktree === 'available';
    fail();
    fail();
    if (worktree === 'cleaning') cleaning.add('tree');
    if (worktree === 'cleaned') store.transact(() => staffSwarm(state, { input: { cleanup: ['worker'] },
      cleanup: [{ name: 'worker', workspace: 'tree' }] }, undefined, 1_000));
    staff({ retire: ['peer'] });
    store.transact(() => emit(state, { type: 'task_failed', taskId: swarm.members[1]!.taskId!, error: 'retired' }));
    pump();
    expect(swarm.stop).toBe('failed');
    replay();
    expect(swarm.members[1]!.stopped).toBe('retired');
    expect(worker.stopped).toBe(available ? undefined : 'failed');
    expect(Boolean(worker.retryPending)).toBe(available);
    pump();
    expect(state.tasks[0]!.status).toBe(available ? 'queued' : 'failed');
    expect(state.script!.calls.length).toBe(available ? 1 : 0);
  });
});
