import { describe, expect, it } from 'vitest';
import { renderWorkflowStatus, renderWorkStatus } from '../src/chat/status';
import { members, overview } from '../src/dashboard/views';
import { sendMessage } from '../src/engine/durable-agents';
import { emit } from '../src/engine/kernel-store';
import { memberInbox, queueLead, setMemberTimer, swarmSummary, takesTurns } from '../src/engine/swarm';
import { rejoinSwarm } from '../src/engine/swarm-lifecycle';
import { staffSwarm } from '../src/engine/swarm-staffing';
import { consumes } from '../src/engine/work-routing';
import { item, member, setup, swarm } from './helpers/swarm';

describe('a member across scheduling, delivery and status', () => {
  it('keeps the last turn reachable, retries it for free and still needs budget for a new wake-up', () => {
    const { state, store, pump } = setup([swarm('s', [member('dev', { queue: 'q' })], { maxTurns: 1 })],
      [item('work', { queue: 'q' })]);
    pump();
    const crew = state.swarms![0]!;
    const first = state.tasks[0]!.taskId;
    store.transact(() => {
      emit(state, { type: 'attempt_started', taskId: first, attempt: { attemptId: 'first', startedAt: 10, sessionGeneration: 1 } });
      emit(state, { type: 'attempt_ended', taskId: first, at: 20, result: 'done', status: 'result_ready' });
      emit(state, { type: 'member_turn_completed', taskId: first });
      sendMessage(state, 'dev', 'another turn', 30);
    });
    expect(pump().turns).toEqual(['dev', 'dev']);
    const taskId = state.tasks[1]!.taskId;
    expect(memberInbox(state, 'dev')).toMatchObject({ status: 'busy', hasWakeups: false });
    expect(takesTurns(state, 'dev')).toBe(true);
    expect(consumes(state, 'dev', 'q')).toBe(false);
    store.transact(() => {
      emit(state, { type: 'task_interrupted', taskId, error: 'pause' });
      emit(state, { type: 'script_replayed', runId: 'again', counted: false });
      emit(state, { type: 'script_started' });
      rejoinSwarm(state, crew);
    });
    expect(memberInbox(state, 'dev')).toMatchObject({ status: 'idle', hasWakeups: false });
    expect(takesTurns(state, 'dev')).toBe(true);
    expect(consumes(state, 'dev', 'q')).toBe(false);
    const summary = swarmSummary(state, crew);
    expect(summary).toMatchObject({ queues: { q: { idle: 1, idleWithBudget: 0 } } });
    expect(summary).not.toHaveProperty('members.0.wakeBlocked');
    expect(renderWorkflowStatus(store.public(state), 'dev')).not.toContain('唤醒次数已用完');
    expect(pump([], 0).turns).toEqual(['dev', 'dev']);
    expect(state.script!.calls.map(call => call.taskId)).toEqual([first, taskId]);
    expect(crew.members[0]!.turns).toBe(1);
  });

  it('lets a retired turn drain and cancel a timer but refuses a wake-up that will never fire', () => {
    const { state, store, pump } = setup([swarm('s', [member('dev'), member('other')])], [], 1);
    expect(pump().turns).toEqual(['dev']);
    const timer = (afterMinutes: number) => store.transact(() => setMemberTimer(state, 'dev', { afterMinutes }, 1_000));
    timer(1);
    store.transact(() => staffSwarm(state, { input: { retire: ['dev'] } }, undefined, 1_000));
    expect(takesTurns(state, 'dev')).toBe(false);
    expect(memberInbox(state, 'dev')).toBeUndefined();
    expect(timer(0)).toEqual({ wakeAt: null });
    expect(() => timer(1)).toThrow('has stopped');
    expect(state.swarms![0]!.members[0]!.wakeAt).toBeUndefined();
    expect(pump().turns).toEqual(['dev']);
    store.transact(() => emit(state, { type: 'task_failed', taskId: state.tasks[0]!.taskId, error: 'done' }));
    expect(pump().turns).toEqual(['dev', 'other']);
  });

  it('excludes a cleaned member revived by an old controller even before the next scheduling pass', () => {
    const { state, store, pump } = setup([swarm('s', [
      member('dev', { cleaned: true, queue: 'q' }), member('peer', { queue: 'q' }),
      member('planner', { cleaned: true, leads: ['q'] }), member('boss'),
    ], { lead: 'boss' })]);
    const crew = state.swarms![0]!;
    expect(takesTurns(state, 'dev')).toBe(false);
    expect(consumes(state, 'dev', 'q')).toBe(false);
    expect(swarmSummary(state, crew)).toMatchObject({
      queues: { q: { members: 1, idle: 1, idleWithBudget: 1 } },
      members: [{ status: 'failed', cleaned: true }, { status: 'waiting' }, { status: 'failed', cleaned: true }, { status: 'waiting' }],
    });
    expect(queueLead(crew, 'q')).toBeUndefined();
    const snapshot = store.public(state);
    const view = overview(snapshot, 1_000);
    expect(view.summary.members.stopped).toBe(2);
    expect(view.swarms[0]!.stopped).toBe(2);
    expect(view.queues.find(queue => queue.name === 'q')).toMatchObject({ staffed: 1, lead: 'boss' });
    expect(members(snapshot).members[0]).toMatchObject({ name: 'dev', phase: 'failed' });
    expect(renderWorkStatus(snapshot)).toContain('dev（q，已停止）');
    expect(renderWorkflowStatus(snapshot, 'dev')).toContain('已失败并停止');
    expect(crew.members[0]!.stopped).toBeUndefined();
    pump();
    expect(crew.members[0]!.stopped).toBe('failed');
  });

  it('never turns a replay with a missing task into a fresh call past maxTurns', () => {
    const { state, store, pump } = setup([swarm('s', [
      member('dev', { taskId: 'lost', retryPending: true, turns: 1 }), member('peer', { queue: 'q' }),
    ], { maxTurns: 1 })]);
    expect(pump().turns).toEqual([]);
    const crew = state.swarms![0]!;
    expect(crew.members[0]).toMatchObject({ stopped: 'failed', turns: 1 });
    expect(state.script!.calls).toEqual([]);
    const version = state.stateVersion;
    pump();
    expect(state.stateVersion).toBe(version);
    store.transact(() => {
      emit(state, { type: 'script_replayed', runId: 'again', counted: false });
      emit(state, { type: 'script_started' });
      rejoinSwarm(state, crew);
    });
    const revive = (value: string | string[]) => store.transact(() => staffSwarm(state, { input: { revive: value } }, undefined, 1_000));
    expect(revive('failed')).toMatchObject({ revived: [] });
    expect(() => revive(['dev'])).toThrow('interrupted turn is missing');
    expect(crew.members[0]!.stopped).toBe('failed');
  });

  it('requires a fresh wake-up when a replacement takes over an existing seat', () => {
    const { state, store, pump } = setup([swarm('s', [
      member('dev', { takeover: { by: 'main' }, turns: 1 }), member('peer', { queue: 'q' }),
    ], { maxTurns: 1 })]);
    expect(takesTurns(state, 'dev')).toBe(false);
    expect(pump().turns).toEqual([]);
    expect(swarmSummary(state, state.swarms![0]!)).toHaveProperty('members.0.wakeBlocked', 'max_turns');
    store.transact(() => staffSwarm(state, { input: { maxTurns: 2 } }, undefined, 1_000));
    expect(takesTurns(state, 'dev')).toBe(true);
    expect(pump().turns).toEqual(['dev']);
    expect(state.swarms![0]!.members[0]!.turns).toBe(2);
  });
});
