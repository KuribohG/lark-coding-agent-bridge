import { describe, expect, it } from 'vitest';
import { sendMessage } from '../src/engine/durable-agents';
import { emit } from '../src/engine/kernel-store';
import { rejoinSwarm } from '../src/engine/swarm-lifecycle';
import { item, member, setup, swarm } from './helpers/swarm';

describe('demand after each dispatch', () => {
  it('keeps an assigned item separate from shared demand without marking its owner as a message turn', () => {
    const { state, pump } = setup([swarm('s', ['owner', 'shared', 'extra'].map(name => member(name, { queue: 'default' })))],
      [item('own', { assignee: 'owner' }), item('shared')]);
    expect(pump().turns).toEqual(['owner', 'shared']);
    expect(state.tasks.map(task => Boolean(task.consumerMessageTurn))).toEqual([false, false]);
    expect(state.swarms![0]!.members.slice(0, 2).every(worker => worker.lastWake !== undefined)).toBe(true);
  });

  it('does not share a queue demand counter between surveys built in the same pass', () => {
    const { pump } = setup([swarm('a', [member('one', { queue: 'default' })]),
      swarm('b', [member('two', { queue: 'default' })])], [item('only')]);
    expect(pump().turns).toEqual(['one', 'two']);
    expect(pump().changed).toBe(false);
  });

  it.each([0, 1])('reserves preparation demand even for a ready candidate with no dispatch slot (capacity=%s)', capacity => {
    const swarms = capacity ? [swarm('busy', [member('busy')])] : [];
    swarms.push(swarm('s', ['ready', 'waiting'].map(name => member(name, { queue: 'default', workspace: name }))));
    const { state, pump } = setup(swarms, [item('only')], capacity);
    const result = pump(['waiting']);
    expect(result.turns).toEqual(capacity ? ['busy'] : []);
    expect(result.wanted).toEqual([]);
    expect(state.swarms!.at(-1)!.status).toBe('running');
  });

  it('keeps preparation local to each swarm and clears its list after ready members dispatch', () => {
    const { state, pump } = setup(['a', 'b'].map(id => swarm(id, [
      member(id + '-worker', { queue: id, workspace: id + '-worker' }),
      member(id + '-lead', { workspace: id + '-lead' }),
    ], { lead: id + '-lead' })), [item('a', { queue: 'a' }), item('b', { queue: 'b' })]);
    const waiting = ['a-worker', 'a-lead', 'b-worker', 'b-lead'];
    expect(pump(waiting)).toMatchObject({ turns: [], wanted: ['a-lead', 'a-worker', 'b-lead', 'b-worker'] });
    expect(state.swarms!.every(entry => entry.status === 'running')).toBe(true);
    expect(pump()).toMatchObject({ turns: waiting, wanted: [] });
    expect(pump()).toEqual({ changed: false, turns: waiting, wanted: [] });
  });

  it('reserves the retry demand after requeueing its original task, even with zero new-turn budget', () => {
    const { store, state, pump } = setup([swarm('s', ['retry', 'waiting'].map(name => member(name, { queue: 'default', workspace: name })))],
      [item('only')]);
    expect(pump(['waiting']).turns).toEqual(['retry']);
    const original = state.tasks[0]!;
    const digest = original.requestDigest;
    const wake = state.swarms![0]!.members[0]!.lastWake;
    store.transact(() => {
      emit(state, { type: 'task_interrupted', taskId: original.taskId, error: 'pause' });
      emit(state, { type: 'script_replayed', runId: 'replay', counted: false });
      emit(state, { type: 'script_started' });
      rejoinSwarm(state, state.swarms![0]!);
    });
    expect(pump(['waiting'], 0)).toEqual({ changed: true, turns: ['retry'], wanted: [] });
    expect(state.tasks).toHaveLength(1);
    expect(original).toMatchObject({ status: 'queued', requestDigest: digest });
    expect(original.consumerMessageTurn).toBeUndefined();
    expect(state.swarms![0]!.members[0]).toMatchObject({ lastWake: wake, turns: 0 });
    expect(state.script!.calls).toEqual([{ key: original.scriptKey, taskId: original.taskId, cached: false }]);
  });

  it.each([false, true])('distinguishes carried claims at dispatch from preparation reservations (preparing=%s)', preparing => {
    const { store, state, pump } = setup([swarm('s', ['carried', 'waiting'].map(name => member(name, { queue: 'default', workspace: name })))],
      [item('carried')]);
    expect(pump(['waiting']).turns).toEqual(['carried']);
    const taskId = state.tasks[0]!.taskId;
    store.transact(() => {
      emit(state, { type: 'work_claimed', claim: { id: 'claim', itemId: 'carried', agentId: state.agents![0]!.agentId,
        taskId, attemptId: 'old', generation: 1, leaseUntil: 10_000, status: 'active', createdAt: 10 } });
      emit(state, { type: 'task_interrupted', taskId, error: 'replace' });
      emit(state, { type: 'claim_held', claimId: 'claim', until: 10_000 });
      emit(state, { type: 'swarm_member_replaced', swarmId: 's', member: 'carried', by: 'main' });
      emit(state, { type: 'work_enqueued', item: item('shared') });
    });
    if (preparing) {
      expect(pump(['carried', 'waiting'], 1)).toMatchObject({ turns: ['carried'], wanted: ['carried'] });
      expect(state.tasks).toHaveLength(1);
    } else {
      expect(pump(['waiting'], 1)).toMatchObject({ turns: ['carried', 'carried'], wanted: ['waiting'] });
      expect(state.tasks[1]!.consumerMessageTurn).toBe(true);
      expect(state.swarms![0]!.members[0]!.lastWake).toBeUndefined();
      expect(state.swarms![0]!.members[0]!.turns).toBe(1);
      expect(pump([], 0).turns).toEqual(['carried', 'carried']);
      expect(pump([], 1).turns).toEqual(['carried', 'carried', 'waiting']);
    }
  });

  it('leaves a received message bound to its ready receipt when dispatch fails, without consuming the next item', () => {
    const { store, state, pump } = setup([swarm('s', ['broken', 'next'].map(name => member(name, { queue: 'default', workspace: name })))],
      [item('first')], 1);
    expect(pump(['next']).turns).toEqual(['broken']);
    const taskId = state.tasks[0]!.taskId;
    store.transact(() => {
      emit(state, { type: 'attempt_started', taskId, attempt: { attemptId: 'first', startedAt: 10, sessionGeneration: 1 } });
      emit(state, { type: 'attempt_ended', taskId, at: 20, result: 'done', status: 'result_ready' });
      emit(state, { type: 'member_turn_completed', taskId });
      sendMessage(state, 'broken', 'please continue', 30);
    });
    let attempts = 0;
    const seq = (store.db.prepare('SELECT MAX(seq) AS seq FROM wf_events').get() as { seq: number }).seq;
    expect(pump([], 1, () => { if (++attempts === 1) throw new Error('unavailable'); return 'threadId'; }))
      .toEqual({ changed: true, turns: ['broken', 'next'], wanted: [] });
    const receipt = state.mailbox!.receipts[0]!;
    expect(receipt).toMatchObject({ status: 'ready', messageIds: [state.mailbox!.messages[0]!.id] });
    expect(receipt.turnId).toBeUndefined();
    expect(state.mailbox!.messages[0]!.receiptId).toBe(receipt.id);
    expect(state.swarms![0]!.members[0]).toMatchObject({ stopped: 'failed', detail: 'cannot be scheduled: unavailable' });
    expect(state.tasks).toHaveLength(2);
    expect(state.tasks[1]!.consumerMessageTurn).toBeUndefined();
    expect((store.db.prepare('SELECT type FROM wf_events WHERE seq > ? ORDER BY seq').all(seq) as { type: string }[])
      .map(event => event.type).filter(type => !type.startsWith('todo_'))).toEqual([
      'receipt_opened', 'swarm_member_stopped', 'member_created', 'member_turn_scheduled', 'swarm_turn_scheduled', 'script_call_recorded',
    ]);
  });
});
