import { describe, expect, it } from 'vitest';
import { ask } from '../src/engine/asks';
import { sendMessage } from '../src/engine/durable-agents';
import { emit, readText } from '../src/engine/kernel-store';
import { swarmSummary } from '../src/engine/swarm';
import { rejoinSwarm } from '../src/engine/swarm-lifecycle';
import { pumpSwarms } from '../src/engine/swarm-pump';
import { staffSwarm } from '../src/engine/swarm-staffing';
import type { TaskView, WorkflowSwarm, WorkflowWorkItem } from '../src/engine/types';
import { consumes } from '../src/engine/work-routing';
import { closeWorkQueue, enqueueWork, mutateWork, settleWork } from '../src/engine/work-queue';
import { item, member, setup, swarm } from './helpers/swarm';

function harness(groups: WorkflowSwarm[], items: WorkflowWorkItem[] = [], capacity = 8, maxCalls = 32) {
  const { store, state, pump } = setup(groups, items, capacity, maxCalls);
  const tx = <T>(run: () => T) => store.transact(run);
  const staff = (input: Record<string, unknown>) => tx(() => staffSwarm(state, { input }, undefined, 1000));
  const queued = () => state.tasks.filter(task => task.status === 'queued');
  const start = (task: TaskView) => tx(() => {
    const attemptId = task.taskId + '-' + task.attempts.length;
    emit(state, { type: 'attempt_started', taskId: task.taskId, attempt: { attemptId, startedAt: 1000, sessionGeneration: 1 } });
    emit(state, { type: 'attempt_spawned', taskId: task.taskId, runId: attemptId, at: 1000 });
  });
  const finish = (task: TaskView, failed = false) => tx(() => {
    emit(state, { type: 'attempt_ended', taskId: task.taskId, at: 1000, result: failed ? 'failed' : 'done',
      status: failed ? 'failed' : 'result_ready' });
    if (!failed) emit(state, { type: 'member_turn_completed', taskId: task.taskId });
  });
  const claim = (task: TaskView) => tx(() => mutateWork(state, task, task.attempts.at(-1)!.attemptId,
    'claim_work', { operationId: 'take' }, 1000)) as { claimId: string; generation: number; item: { key: string } };
  const complete = (task: TaskView, grant: ReturnType<typeof claim>) => tx(() =>
    mutateWork(state, task, task.attempts.at(-1)!.attemptId, 'complete_work',
      { operationId: 'done', claimId: grant.claimId, generation: grant.generation, result: 'ok' }, 1000));
  const replay = (task?: TaskView) => tx(() => {
    emit(state, { type: 'workflow_paused' });
    if (task) emit(state, { type: 'task_interrupted', taskId: task.taskId, error: 'pause' });
    emit(state, { type: 'script_replayed', runId: 'again', counted: false });
    emit(state, { type: 'script_started' });
    for (const group of state.swarms!) rejoinSwarm(state, group);
  });
  return { state, pump, queued, start, finish, claim, complete, replay, staff, tx };
}

const group = (name: string, queue = name) => swarm(name, [member(name, { queue })]);

describe('workflow-wide demand and completion', () => {
  it.each(['same swarm', 'other swarm'])('serves a competing queue despite a busy producer in the %s', layout => {
    const groups = layout === 'same swarm'
      ? [swarm('s', [member('hot', { queue: 'hot' }), member('cold', { queue: 'cold' })], { maxTurns: 12 })]
      : [group('hot'), group('cold')].map(s => ({ ...s, maxTurns: 12 }));
    const h = harness(groups, [item('cold', { queue: 'cold', resources: ['tree'] })], 1);
    const taken: string[] = [];
    for (let wave = 0; wave < 8; wave++) {
      h.tx(() => enqueueWork(h.state, { key: 'hot' + wave, title: 'Hot', queue: 'hot', resources: ['tree'], priority: 100 }, 1000));
      h.pump();
      const task = h.queued()[0]!;
      h.start(task);
      const grant = h.claim(task);
      taken.push(grant.item.key);
      h.complete(task, grant);
      h.finish(task);
      if (grant.item.key === 'cold') break;
    }
    expect(taken.slice(0, 5)).toContain('cold');
  });

  it.each(['slot', 'worktree', 'resource'])('yields a contested %s between claims of one long turn', conflict => {
    const groups = [group('hot'), group('cold')];
    if (conflict === 'worktree') for (const group of groups) group.members[0]!.workspace = 'shared';
    const resources = conflict === 'resource' ? ['shared'] : [];
    const h = harness(groups, [item('initial', { queue: 'hot', resources }), item('old', { queue: 'cold', resources })], conflict === 'slot' ? 1 : 2);
    h.pump();
    const t = h.queued()[0]!;
    h.start(t);
    for (let n = 0; n < 5; n++) {
      const claim = h.tx(() => mutateWork(h.state, t, t.attempts[0]!.attemptId, 'claim_work',
        { operationId: 'take' + n }, 1000)) as ReturnType<typeof h.claim> | null;
      if (n === 4) { expect(claim).toBeNull(); break; }
      expect(claim).toBeTruthy();
      h.tx(() => {
        mutateWork(h.state, t, t.attempts[0]!.attemptId, 'complete_work',
          { operationId: 'done' + n, claimId: claim!.claimId, generation: claim!.generation, result: 'ok' }, 1000);
        enqueueWork(h.state, { key: 'hot' + n, title: 'New', queue: 'hot', resources }, 1000);
      });
    }
    h.finish(t);
    expect(h.pump().turns).toEqual(['hot', 'cold']);
    const next = h.queued()[0]!;
    h.start(next);
    expect(h.claim(next).item.key).toBe('old');
  });

  it('can finish after forty failed attempts without a manual retry or a new key', () => {
    const h = harness([swarm('s', ['a', 'b', 'c'].map(name => member(name, { queue: 'q' })), { maxTurns: 48 })],
      [item('keep', { queue: 'q', maxAttempts: 1 })], 1, 64);
    const turns: string[] = [];
    for (let n = 0; n <= 40; n++) {
      const name = h.pump().turns.at(-1)!;
      expect(name).not.toBe(turns.at(-1));
      turns.push(name);
      const task = h.queued()[0]!;
      h.start(task);
      const grant = h.claim(task);
      expect(grant.generation).toBe(n + 1);
      if (n === 40) h.complete(task, grant);
      else h.tx(() => mutateWork(h.state, task, task.attempts.at(-1)!.attemptId, 'fail_work',
        { operationId: 'failed', claimId: grant.claimId, generation: grant.generation, error: 'cannot finish', retry: n % 2 === 0 }, 1000));
      h.finish(task);
      expect(h.state.workQueue!.items[0]!.status).toBe(n === 40 ? 'completed' : 'pending');
    }
    expect(new Set(turns).size).toBe(3);
    expect(h.state.workQueue!.items).toMatchObject([{ key: 'keep', generation: 41, failures: 40 }]);
  });

  it('delivers the failed handoff to a waiting lead even with one worker slot', () => {
    const h = harness([swarm('s', [member('lead'), member('bad', { queue: 'q' }), member('good', { queue: 'q' })], { lead: 'lead' })],
      [item('work', { queue: 'q', assignee: 'bad' })], 1);
    h.pump();
    const lead = h.queued()[0]!;
    h.start(lead);
    h.finish(lead);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    const grant = h.claim(task);
    h.tx(() => mutateWork(h.state, task, task.attempts.at(-1)!.attemptId, 'fail_work',
      { operationId: 'failed', claimId: grant.claimId, generation: grant.generation, error: 'blocked' }, 1000));
    h.finish(task);
    expect(h.pump().turns).toEqual(['lead', 'bad', 'lead']);
    const review = h.queued()[0]!;
    expect(readText(h.state, review.objective)).toContain('failed "work" (bad)');
    h.start(review);
    h.finish(review);
    expect(h.pump().turns.at(-1)).toBe('good');
  });

  it('rotates a failed assignment to a healthy peer without burning through the first member’s wake-ups', () => {
    const h = harness([swarm('s', [member('bad', { queue: 'q' }), member('good', { queue: 'q' })])],
      [item('work', { queue: 'q', assignee: 'bad' })], 1);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    const grant = h.claim(task);
    h.tx(() => mutateWork(h.state, task, task.attempts.at(-1)!.attemptId, 'fail_work',
      { operationId: 'failed', claimId: grant.claimId, generation: grant.generation, error: 'blocked' }, 1000));
    h.finish(task);
    expect(h.pump().turns).toEqual(['bad', 'good']);
    const next = h.queued()[0]!;
    h.start(next);
    const again = h.claim(next);
    expect(again.generation).toBe(2);
    h.complete(next, again);
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', doneBy: 'good' });
  });

  it.each([1, 2])('keeps a shared queue alive under capacity %i before and after the first claim', capacity => {
    const h = harness([group('a', 'q'), group('b', 'q')], [item('one', { queue: 'q' })], capacity);
    expect(h.pump().turns).toEqual(['a']);
    const t = h.queued()[0]!;
    h.start(t);
    h.pump();
    expect(h.state.swarms![1]!.status).toBe('running');
    const grant = h.claim(t);
    h.tx(() => closeWorkQueue(h.state, 1000, 'q'));
    h.pump();
    expect(h.state.swarms![1]!.status).toBe('running');
    h.complete(t, grant);
    h.finish(t);
    h.pump();
    expect(h.state.swarms!.map(s => s.stop)).toEqual(['quiet', 'quiet']);
  });

  it('shows speculative demand separately from the actual resource lock', () => {
    const h = harness([group('a'), group('b')], ['a', 'b'].map(queue => item(queue, { queue, resources: ['tree'] })));
    const summary = () => swarmSummary(h.state, h.state.swarms![1]!);
    expect(summary()).toMatchObject({ queues: { b: { claimable: 1, unreserved: 1, claimed: 0 } } });
    h.pump();
    expect(summary()).toMatchObject({ queues: { b: { claimable: 1, unreserved: 0, claimed: 0 } } });
    const [t] = h.queued();
    h.start(t!);
    const grant = h.claim(t!);
    expect(summary()).toMatchObject({ queues: { b: { claimable: 0, unreserved: 0, blocked: 1 } } });
    h.complete(t!, grant); h.finish(t!);
    expect(summary()).toMatchObject({ queues: { b: { claimable: 1, unreserved: 1 } } });
  });

  it('does not fail a peer for work assigned to a different swarm', () => {
    const h = harness([group('a', 'q'), group('b', 'q')], [item('one', { queue: 'q', assignee: 'b' })]);
    expect(h.pump().turns).toEqual(['b']);
    expect(h.state.swarms![0]!.status).toBe('running');
  });

  it.each(['dependency', 'resource', 'gate'])('waits for a live cross-swarm %s after closure, in reverse order', kind => {
    const gate = kind === 'gate';
    const lock = kind === 'resource';
    const h = harness(lock ? [group('a'), group('b')] : [group('b'), group('a')], [
      ...(gate ? [item('gate', { queue: 'external', gate: true })] : []),
      item('first', { queue: 'a', resources: ['tree'], dependsOn: gate ? ['gate'] : [] }),
      item('second', { queue: 'b', ...(lock ? { resources: ['tree'] } : { dependsOn: ['first'] }) }),
    ]);
    h.tx(() => { for (const q of ['a', 'b']) closeWorkQueue(h.state, 1000, q); });
    if (gate) {
      h.pump();
      expect(h.state.swarms!.every(s => s.status === 'running')).toBe(true);
      h.tx(() => settleWork(h.state, { key: 'gate', result: 'ok' }, 1000));
    }
    h.pump();
    expect(h.queued()).toHaveLength(1);
    const first = h.queued()[0]!;
    h.start(first);
    const grant = h.claim(first);
    h.pump();
    expect(h.state.swarms!.every(s => s.status === 'running')).toBe(true);
    h.complete(first, grant);
    h.finish(first);
    h.pump();
    const next = h.queued()[0]!;
    h.start(next);
    expect(h.claim(next).item.key).toBe('second');
  });

  it('does not wait for a prerequisite with no consumer or for a failed prerequisite', () => {
    for (const status of ['pending', 'failed'] as const) {
      const h = harness([group('b')], [item('first', { queue: 'a', status }), item('second', { queue: 'b', dependsOn: ['first'] })]);
      h.tx(() => closeWorkQueue(h.state, 1000, 'b'));
      h.pump();
      expect(h.state.swarms![0]!.stop).toBe('failed');
    }
  });

  it('does not let an open gate hide a different failed prerequisite', () => {
    const h = harness([group('b')], [item('gate', { gate: true }), item('bad', { status: 'failed' }),
      item('both', { queue: 'b', dependsOn: ['gate', 'bad'] })]);
    h.tx(() => closeWorkQueue(h.state, 1000, 'b'));
    h.pump();
    expect(h.state.swarms![0]).toMatchObject({ stop: 'failed', reason: expect.stringMatching(/unclaimable/) });
  });

  it('reports unfinished work when the last consumer retires', () => {
    const h = harness([group('a')], [item('one', { queue: 'a' })]);
    h.tx(() => closeWorkQueue(h.state, 1000, 'a'));
    h.staff({ retire: ['a'] });
    h.pump();
    expect(h.state.swarms![0]).toMatchObject({ stop: 'failed', reason: expect.stringMatching(/queue a/) });
  });

  it('returns to the original item after claiming a newer one with higher priority', () => {
    const h = harness([group('a')], [item('old', { queue: 'a' })]);
    h.pump();
    const t = h.queued()[0]!;
    h.start(t);
    h.tx(() => enqueueWork(h.state, { key: 'new', input: null, title: 'new', queue: 'a', priority: 10 }, 1000));
    const grant = h.claim(t);
    expect(grant.item.key).toBe('new');
    h.complete(t, grant); h.finish(t);
    expect(h.pump().turns).toEqual(['a', 'a']);
    const next = h.queued()[0]!;
    h.start(next);
    expect(h.claim(next).item.key).toBe('old');
  });

  it('drains twelve queues sharing a resource in twelve turns, including passes before the claim', () => {
    const names = Array.from({ length: 12 }, (_, i) => 'q' + i);
    const h = harness([swarm('s', names.map(queue => member(queue, { queue })), { maxTurns: 6 })],
      names.map(queue => item(queue, { queue, resources: ['shared'] })), 12);
    h.tx(() => { for (const q of names) closeWorkQueue(h.state, 1000, q); });
    for (const q of names) {
      h.pump();
      expect(h.queued()).toHaveLength(1);
      const t = h.queued()[0]!;
      h.start(t);
      h.pump();
      expect(h.queued()).toHaveLength(0);
      const grant = h.claim(t);
      expect(grant.item.key).toBe(q);
      h.complete(t, grant);
      h.finish(t);
    }
    h.pump();
    expect(h.state.swarms![0]!.stop).toBe('quiet');
    expect(h.state.script!.calls).toHaveLength(12);
  });

  it('keeps the assignment through the last running wake-up and releases it on completion', () => {
    const h = harness([swarm('s', ['a', 'b'].map(n => member(n, { queue: 'q' })), { maxTurns: 1 })],
      ['a', 'b'].map(n => item(n, { queue: 'q', assignee: n })));
    h.pump();
    const first = h.queued();
    first.forEach(h.start);
    const grants = first.map(h.claim);
    first.forEach((task, i) => { h.complete(task, grants[i]!); h.finish(task); });
    h.tx(() => {
      enqueueWork(h.state, { key: 'forA', input: null, title: 'a', queue: 'q', assignee: 'a', priority: 5 }, 1000);
      enqueueWork(h.state, { key: 'shared', input: null, title: 'b', queue: 'q' }, 1000);
    });
    h.pump();
    const [a, b] = h.queued();
    h.start(a!); h.start(b!);
    const peer = h.claim(b!), own = h.claim(a!);
    expect(peer.item.key).toBe('shared');
    expect(own.item.key).toBe('forA');
    h.complete(a!, own); h.finish(a!);
    expect(consumes(h.state, 'a', 'q')).toBe(false);
    h.complete(b!, peer); h.finish(b!);
  });
});

describe('recovery and admission', () => {
  it.each([undefined, 'original'])('retries the original role (%s) when moving a running worker', role => {
    const h = harness([swarm('s', [member('dev', { queue: 'q', role })])], [item('one', { queue: 'q' })]);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    h.staff({ move: ['dev'], queue: 'next', role: 'reviewer' });
    h.replay(task);
    h.pump();
    expect(h.queued()[0]).toBe(task);
    expect(task.roleLabel).toBe(role);
    expect(h.state.swarms![0]!.members[0]!.role).toBe('reviewer');
  });

  it.each([false, true])('permits a retry with no new tree budget (preparing=%s)', preparing => {
    const h = harness([swarm('s', [member('new'), member('retry', { workspace: 'tree' })])]);
    h.pump();
    const [fresh, retry] = h.queued();
    h.start(fresh!); h.finish(fresh!);
    h.tx(() => sendMessage(h.state, 'new', 'again', 1000));
    h.replay(retry);
    if (preparing) {
      expect(h.pump(['tree'], 0).wanted).toEqual(['tree']);
      expect(h.state.swarms![0]!.status).toBe('running');
    }
    h.pump([], 0);
    expect(h.queued()).toEqual([retry]);
    expect(h.state.swarms![0]!.status).toBe('running');
  });

  it('cannot add a missing call to a full replay while reviving a failed member', () => {
    const h = harness([swarm('s', [member('a'), member('b'), member('idle', { queue: 'more' })])], [], 2, 2);
    h.pump();
    const [a, b] = h.queued();
    h.start(b!); h.finish(b!);
    for (let i = 0; i < 2; i++) { h.start(a!); h.finish(a!, true); h.pump(); }
    h.replay();
    h.tx(() => sendMessage(h.state, 'b', 'again', 1000));
    h.pump();
    expect(h.state.script!.calls).toHaveLength(2);
    expect(() => h.staff({ revive: ['a'] })).toThrow(/call limit/);
    expect(h.state.script!.calls).toHaveLength(2);
    expect(a!.status).toBe('failed');
  });

  it.each(['auto', 'manual'])('waits for a preparing worktree on %s revival, even with an available slot', kind => {
    const h = harness([swarm('s', [member('a', { workspace: 'tree' }), member('peer')])], [], 2, 2);
    h.pump();
    const [task] = h.queued();
    h.start(task!); h.finish(task!, true);
    if (kind === 'manual') {
      h.pump();
      h.start(task!); h.finish(task!, true); h.pump();
      h.staff({ revive: ['a'] });
    }
    expect(h.pump(['tree']).wanted).toEqual(['tree']);
    expect(task!.status).toBe('failed');
    expect(h.pump(['tree']).changed).toBe(false);
    h.pump();
    expect(task!.status).toBe('queued');
    expect(h.state.script!.calls).toHaveLength(2);
    expect(h.state.swarms![0]!.turns).toHaveLength(2);
  });

  it('does not admit a revived turn into an occupied worktree', () => {
    const h = harness([swarm('s', ['a', 'b'].map(name => member(name, { workspace: 'shared' })))]);
    h.pump();
    const a = h.queued()[0]!;
    for (let i = 0; i < 2; i++) { h.start(a); h.finish(a, true); h.pump(); }
    const b = h.queued()[0]!;
    h.start(b);
    h.staff({ revive: ['a'] });
    h.pump();
    expect(h.queued()).toEqual([]);
    h.finish(b);
    h.pump();
    expect(h.queued()).toEqual([a]);
    expect(h.state.script!.calls).toHaveLength(2);
  });

  it('retains every deferred revival when a batch waits on one worker slot', () => {
    const h = harness([swarm('s', ['a', 'b', 'c'].map(name => member(name)))], [], 1, 3);
    h.pump();
    for (let i = 0; i < 4; i++) {
      const [t] = h.queued();
      h.start(t!); h.finish(t!, true); h.pump();
    }
    const [a, b, c] = h.state.tasks;
    h.staff({ revive: ['a', 'b'] });
    expect(h.state.swarms![0]!.members.filter(m => m.retryPending).map(m => m.name)).toEqual(['a', 'b']);
    for (const t of [c, a, b]) {
      expect(h.queued()).toEqual([t]);
      h.start(t!); h.finish(t!); h.pump();
    }
    expect(h.state.swarms![0]!.stop).toBe('quiet');
    expect(h.state.script!.calls).toHaveLength(3);
  });

  it('isolates an unsuccessful receive and delivers the ready receipt after revival', () => {
    const h = harness([swarm('s', [member('a'), member('b')])]);
    h.pump();
    for (const task of h.queued()) { h.start(task); h.finish(task); }
    h.tx(() => { for (const to of ['a', 'b']) sendMessage(h.state, to, 'wake', 1000); });
    let calls = 0;
    h.pump([], Infinity, () => { if (++calls === 1) throw new Error('unavailable'); return 'threadId'; });
    expect(h.queued().map(t => t.inputMessageIds)).toEqual([[h.state.mailbox!.messages[1]!.id]]);
    h.staff({ revive: ['a'] });
    h.pump();
    expect(h.queued().at(-1)?.inputMessageIds).toEqual([h.state.mailbox!.messages[0]!.id]);
    expect(h.state.mailbox!.receipts).toHaveLength(2);
  });

  it.each([true, false])('bounds the wait for an unrejoined swarm (asked while paused: %s)', paused => {
    const h = harness([swarm('s', [member('boss'), member('peer', { queue: 'q' })], { lead: 'boss' })]);
    h.pump();
    const t = h.queued()[0]!;
    h.start(t); h.finish(t);
    const request = () => h.tx(() => ask(h.state, { author: 'main' }, { to: 'boss', text: 'ready?', withinMinutes: 15 }, 1000));
    if (!paused) {
      request(); h.pump();
      const second = h.queued()[0]!;
      h.start(second); h.finish(second);
    }
    h.tx(() => {
      emit(h.state, { type: 'deadline_extended', deadlineAt: 10_000_000 });
      emit(h.state, { type: 'workflow_paused' });
    });
    if (paused) request();
    h.tx(() => {
      emit(h.state, { type: 'script_replayed', runId: 'again', counted: true });
      emit(h.state, { type: 'script_started' });
    });
    const tick = (minutes: number) => h.tx(() => pumpSwarms(h.state, () => 'threadId', 1000 + minutes * 60_000));
    const notices = () => h.state.events.filter(e => e.kind === 'todo' && !e.acknowledged);
    tick(1);
    expect(notices()).toHaveLength(0);
    tick(16);
    expect(notices()).toHaveLength(1);
    tick(17);
    expect(notices()).toHaveLength(1);
  });
});
