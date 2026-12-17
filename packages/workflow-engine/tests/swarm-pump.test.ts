import { describe, expect, it } from 'vitest';
import { sendMessage } from '../src/engine/durable-agents';
import { emit } from '../src/engine/kernel-store';
import { rejoinSwarm } from '../src/engine/swarm-lifecycle';
import { pumpSwarms } from '../src/engine/swarm-pump';
import { indexQueues } from '../src/engine/work-queue';
import { item, member, setup, swarm } from './helpers/swarm';

describe('a swarm scheduling pass', () => {
  it('shares active locks across queues and keeps pending reservations local to each selection', () => {
    const { state } = setup([], [
      item('busy', { queue: 'a', status: 'claimed', resources: ['locked'] }),
      item('blocked', { queue: 'b', resources: ['locked'] }),
      item('later', { queue: 'a', resources: ['shared'] }),
      item('first', { queue: 'a', resources: ['shared'], priority: 1 }),
      item('other', { queue: 'b', resources: ['shared'] }),
      item('held', { queue: 'b', hold: true }),
      item('gate', { gate: true }),
      item('waiting', { dependsOn: ['gate'] }),
    ]);
    const queue = indexQueues(state);
    expect(queue('a').available.map(entry => entry.key)).toEqual(['first']);
    expect(queue('b').available.map(entry => entry.key)).toEqual(['other']);
    expect(queue('b').standing()).toMatchObject({ claimable: 1, blocked: 2, onHold: 1, heldReady: 1 });
    expect(queue('default').standing()).toMatchObject({ claimable: 0, blocked: 1, gates: 1 });
    expect(queue().available.map(entry => entry.key)).toEqual(['first']);
    expect(queue().items.map(entry => entry.key)).toEqual(['busy', 'blocked', 'later', 'first', 'other', 'held', 'gate', 'waiting']);
  });

  it('reserves shared demand only for turns that need it, including turns already in flight', () => {
    const workers = ['owner', 'first', 'second'].map(name => member(name, { queue: 'default' }));
    const { pump } = setup([swarm('s', workers)], [item('kept', { assignee: 'owner' }), item('shared')]);
    expect(pump().turns).toEqual(['owner', 'first']);
    expect(pump()).toMatchObject({ changed: false, turns: ['owner', 'first'] });
  });

  it('keeps pending resource reservations local to a survey while claimed resources block every queue', () => {
    const { state, pump } = setup([
      swarm('a', [member('a-worker', { queue: 'a' })]),
      swarm('b', [member('b-worker', { queue: 'b' })]),
      swarm('blocked', [member('blocked-worker', { queue: 'c' })]),
    ], [
      item('active', { queue: 'a', status: 'claimed', resources: ['locked'] }),
      item('pending-a', { queue: 'a', resources: ['shared'] }),
      item('pending-b', { queue: 'b', resources: ['shared'] }),
      item('blocked', { queue: 'c', resources: ['locked'] }),
    ]);
    expect(pump()).toMatchObject({ changed: true, turns: ['a-worker', 'b-worker'] });
    expect(state.swarms!.map(entry => entry.turns.map(turn => turn.member))).toEqual([['a-worker'], ['b-worker'], []]);
    expect(state.swarms![2]).toMatchObject({ status: 'running' });
  });

  it('lets ready members take work first, then prioritizes leads and only the remaining demand', () => {
    const workers = ['early', 'ready', 'late'].map(name => member(name, { queue: 'default', workspace: name }));
    const { pump } = setup([swarm('s', [...workers, member('lead', { workspace: 'lead' })], { lead: 'lead' })], [item('a'), item('b')]);
    expect(pump(['early', 'late', 'lead'])).toEqual({ changed: true, turns: ['ready'], wanted: ['lead', 'early'] });
    expect(pump(['late', 'lead'])).toMatchObject({ turns: ['ready', 'early'], wanted: ['lead'] });
  });

  it('spends the only item on the ready member without preparing an earlier blocked worktree afterwards', () => {
    const { state, pump } = setup([swarm('s', [
      member('early', { queue: 'default', workspace: 'early' }),
      member('ready', { queue: 'default', workspace: 'ready' }),
    ])], [item('only')]);
    expect(pump(['early'])).toEqual({ changed: true, turns: ['ready'], wanted: [] });
    expect(state.swarms![0]!.members[0]!.taskId).toBeUndefined();
    expect(pump(['early'])).toMatchObject({ changed: false, turns: ['ready'], wanted: [] });
  });

  it('holds a busy workspace and spends the workflow concurrency limit across swarms', () => {
    const { pump } = setup([swarm('a', [member('one', { workspace: 'shared' }), member('two', { workspace: 'shared' })]),
      swarm('b', [member('three'), member('four')])], [], 2);
    expect(pump().turns).toEqual(['one', 'three']);
    expect(pump().changed).toBe(false);
  });

  it('distinguishes waiting for a free slot from having no turns left to run', () => {
    const { state, pump } = setup([
      swarm('a', [member('running')]),
      swarm('b', [member('waiting')]),
      swarm('c', [member('gone', { stopped: 'retired' })]),
    ], [], 1);
    expect(pump().turns).toEqual(['running']);
    expect(state.swarms!.map(s => s.stop ?? s.status)).toEqual(['running', 'running', 'quiet']);
  });

  it('spends the last new turn only once across swarms and waits for active members before failing', () => {
    const { state, pump } = setup([swarm('a', [member('one'), member('two')]), swarm('b', [member('three')])]);
    expect(pump([], 1).turns).toEqual(['one']);
    expect(state.swarms![0]!.status).toBe('running');
    expect(state.swarms![1]).toMatchObject({ stop: 'failed', reason: expect.stringContaining('agent call budget') });
  });

  it('replays the same interrupted turn without charging a second turn to the tree', () => {
    const { store, state, pump } = setup([swarm('a', [member('one')]), swarm('b', [member('two', { workspace: 'later' })])]);
    expect(pump(['later']).turns).toEqual(['one']);
    const taskId = state.tasks[0]!.taskId;
    store.transact(() => {
      emit(state, { type: 'task_interrupted', taskId, error: 'pause' });
      emit(state, { type: 'script_replayed', runId: 'replay', counted: false });
      emit(state, { type: 'script_started' });
      emit(state, { type: 'swarm_rebound', swarmId: 'a', runId: 'replay', retryPending: ['one'] });
      emit(state, { type: 'swarm_rebound', swarmId: 'b', runId: 'replay', retryPending: [] });
    });
    expect(pump([], 1).turns).toEqual(['one', 'two']);
    expect(state.tasks[0]!.status).toBe('queued');
    expect(state.script!.calls.map(call => call.taskId)).toEqual([taskId, state.tasks[1]!.taskId]);
  });

  it('replays a retry with no new-turn budget but checks maxCalls before the next retry', () => {
    const { store, state, pump } = setup([swarm('s', [member('one'), member('two')])]);
    expect(pump().turns).toEqual(['one', 'two']);
    const tasks = state.tasks.map(entry => entry.taskId);
    store.transact(() => {
      for (const taskId of tasks) emit(state, { type: 'task_interrupted', taskId, error: 'pause' });
      emit(state, { type: 'script_replayed', runId: 'replay', counted: false });
      emit(state, { type: 'script_started' });
      const script = state.script!;
      emit(state, { type: 'script_set', script: { ...script, maxCalls: 1, defaults: { ...script.defaults },
        calls: [...script.calls], mailboxCalls: [...(script.mailboxCalls ?? [])], workCalls: [...(script.workCalls ?? [])],
        controlCalls: [...(script.controlCalls ?? [])], workspaceCalls: [...(script.workspaceCalls ?? [])],
        logs: [...script.logs], writes: script.writes ? [...script.writes] : undefined } });
      rejoinSwarm(state, state.swarms![0]!);
    });
    expect(pump([], 0).turns).toEqual(['one', 'two']);
    expect(state.tasks.map(task => task.status)).toEqual(['queued', 'interrupted']);
    expect(state.script!.calls).toEqual([{ key: state.tasks[0]!.scriptKey, taskId: tasks[0], cached: false }]);
    expect(state.swarms![0]!.members[1]!.retryPending).toBe(true);
  });

  it('lets a retry through with no new-turn budget while an ordinary message turn still waits for one', () => {
    const { store, state, pump } = setup([swarm('s', [member('retry'), member('messaged')])]);
    expect(pump().turns).toEqual(['retry', 'messaged']);
    const [retryTask, messageTask] = state.tasks.map(entry => entry.taskId);
    store.transact(() => {
      emit(state, { type: 'attempt_started', taskId: messageTask!, attempt: { attemptId: 'first', startedAt: 10, sessionGeneration: 1 } });
      emit(state, { type: 'attempt_ended', taskId: messageTask!, at: 20, result: 'done', status: 'result_ready' });
      emit(state, { type: 'member_turn_completed', taskId: messageTask! });
      sendMessage(state, 'messaged', 'another turn', 30);
      emit(state, { type: 'task_interrupted', taskId: retryTask!, error: 'pause' });
      emit(state, { type: 'script_replayed', runId: 'replay', counted: false });
      emit(state, { type: 'script_started' });
      rejoinSwarm(state, state.swarms![0]!);
    });
    expect(pump([], 0).turns).toEqual(['retry', 'messaged']);
    expect(state.tasks.map(task => task.taskId)).toEqual([retryTask, messageTask]);
    expect(state.tasks[0]).toMatchObject({ status: 'queued' });
    expect(state.tasks[1]).toMatchObject({ status: 'result_ready' });
    expect(state.script!.calls.map(call => call.taskId)).toEqual([messageTask, retryTask]);
  });

  it('rechecks whether the first planner became busy before deciding on the second planner', () => {
    const { store, state, pump } = setup([swarm('s', [
      member('lead'),
      member('planner', { leads: ['q'] }),
      member('worker', { queue: 'q' }),
    ], { lead: 'lead' })]);
    expect(pump().turns).toEqual(['lead', 'planner']);
    const [leadTask, plannerTask] = state.tasks;
    const agent = (name: string) => state.agents!.find(entry => entry.key === name)!;
    store.transact(() => {
      for (const [index, task] of [leadTask!, plannerTask!].entries()) {
        emit(state, { type: 'attempt_started', taskId: task.taskId, attempt: { attemptId: `first-${index}`, startedAt: 0, sessionGeneration: 1 } });
        emit(state, { type: 'attempt_ended', taskId: task.taskId, at: 0, result: 'done', status: 'result_ready' });
        emit(state, { type: 'member_turn_completed', taskId: task.taskId });
      }
      emit(state, { type: 'work_enqueued', item: item('for-lead') });
      emit(state, { type: 'work_enqueued', item: item('for-planner', { queue: 'q' }) });
      emit(state, { type: 'work_claimed', claim: { id: 'claim-lead', itemId: 'for-lead', agentId: agent('planner').agentId,
        taskId: plannerTask!.taskId, attemptId: 'first-1', generation: 0, leaseUntil: 10_000, status: 'active', createdAt: 100 } });
      emit(state, { type: 'work_completed', claimId: 'claim-lead', result: 'done', at: 100 });
      emit(state, { type: 'work_claimed', claim: { id: 'claim-planner', itemId: 'for-planner', agentId: agent('lead').agentId,
        taskId: leadTask!.taskId, attemptId: 'first-0', generation: 0, leaseUntil: 10_000, status: 'active', createdAt: 100 } });
      emit(state, { type: 'work_completed', claimId: 'claim-planner', result: 'done', at: 100 });
    });
    expect(pump().turns).toEqual(['lead', 'planner', 'lead']);
    expect(state.swarms![0]!.results?.map(entry => entry.item)).toEqual(['for-planner']);
    const at = (now: number) => store.transact(() => pumpSwarms(state, () => 'threadId', now, Infinity,
      () => 'ready', () => undefined));
    expect(at(29_999)).toBe(false);
    expect(state.tasks).toHaveLength(3);
    expect(at(30_000)).toBe(true);
    expect(state.tasks.at(-1)).toMatchObject({ agentId: agent('planner').agentId });
    expect(state.swarms![0]!.results).toBeUndefined();
  });

  it('does not let a failed dispatch consume a queue slot or a turn', () => {
    const { state, pump } = setup([swarm('s', [member('broken', { queue: 'default' }), member('next', { queue: 'default' })])], [item('only')], 1);
    let first = true;
    const result = pump([], 1, () => {
      if (first) { first = false; throw new Error('execution unavailable'); }
      return 'threadId';
    });
    expect(result.turns).toEqual(['next']);
    expect(state.swarms![0]!.members[0]).toMatchObject({ stopped: 'failed', detail: 'cannot be scheduled: execution unavailable' });
  });
});
