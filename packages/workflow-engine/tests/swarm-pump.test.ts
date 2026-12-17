import { describe, expect, it } from 'vitest';
import { emit } from '../src/engine/kernel-store';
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

  it('lets ready members take work first, then prioritizes leads and only the remaining demand', () => {
    const workers = ['early', 'ready', 'late'].map(name => member(name, { queue: 'default', workspace: name }));
    const { pump } = setup([swarm('s', [...workers, member('lead', { workspace: 'lead' })], { lead: 'lead' })], [item('a'), item('b')]);
    expect(pump(['early', 'late', 'lead'])).toEqual({ changed: true, turns: ['ready'], wanted: ['lead', 'early'] });
    expect(pump(['late', 'lead'])).toMatchObject({ turns: ['ready', 'early'], wanted: ['lead'] });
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
