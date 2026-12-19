import { describe, expect, it } from 'vitest';
import { archiveRecords } from '../src/engine/archive';
import { sendMessage } from '../src/engine/durable-agents';
import { emit } from '../src/engine/kernel-store';
import { swarmResult } from '../src/engine/swarm';
import { rejoinSwarm } from '../src/engine/swarm-lifecycle';
import { pumpSwarms } from '../src/engine/swarm-pump';
import type { TaskView } from '../src/engine/types';
import { recoverSwarmClaims, cancelWork, closeWorkQueue, enqueueWork, expireWorkClaims, holdWorkClaims, mutateWork, releaseWorkClaims, retryWork, updateWork } from '../src/engine/work-queue';
import { item, member, setup, swarm } from './helpers/swarm';
import { runtimeHarness } from './helpers/swarm-runtime';
import { harness } from './helpers/swarm-turns';

// Reproduce one trace with SWARM_CHAOS_SEED=<number>. Choices depend only on the seed and
// roster order, never wall time, UUIDs, real workers or the order of asynchronous callbacks.
const seed = Number(process.env.SWARM_CHAOS_SEED ?? 1);
const count = Number(process.env.SWARM_CHAOS_RUNS ?? (process.env.SWARM_CHAOS_SEED ? 1 : 12));
if (!Number.isSafeInteger(seed) || !Number.isSafeInteger(count) || count < 1 || count > 10000) throw new Error('Invalid swarm chaos seed or run count');

type Grant = { claimId: string; generation: number; item: { key: string } };
const transient = ['restart', 'crash', 'expire', 'release', 'duplicate', 'mail'] as const;

const handoffs = ['fail', 'noRetry', 'noHint', 'commitCrash', 'checkpointRestart', ...transient] as const;

function exercise(initial: number, mode: 'transient' | 'handoff' | 'mixed') {
  const mixed = mode === 'mixed', handoff = mode !== 'transient';
  const faults = handoff ? handoffs : transient;
  let random = initial >>> 0;
  const pick = (size: number) => {
    random = (Math.imul(random, 1664525) + 1013904223) >>> 0;
    return Math.floor(random / 0x100000000 * size);
  };
  const queues = ['build', 'check', 'ship'];
  const groups = queues.map((queue, i) => swarm(queue, [0, 1].map(n =>
    member(queue + n, { queue, workspace: n ? queue : 'shared-' + (i % 2) })), { maxTurns: 40 }));
  // In the mixed trace two independent swarms share each queue. A turn can take
  // several claims, while a delayed workspace and a second prerequisite change eligibility.
  const consumers = mixed ? groups.flatMap(g => g.members.map(m => swarm(m.name, [m], { maxTurns: 40 }))) : groups;
  const jobs = Array.from({ length: mixed ? 15 : 9 }, (_, i) => {
    const queue = queues[i % 3]!;
    const priority = pick(4), resource = pick(3);
    // Vary the resource graph without consuming another draw from the failure stream.
    const resources = ['r' + resource];
    if (handoff && (initial + i) % 3 === 0) resources.push('r' + ((resource + 1) % 3));
    const dependsOn = i >= 3 ? ['j' + pick(i)] : [];
    if (mixed && i >= 6) {
      const second = 'j' + pick(i);
      if (!dependsOn.includes(second)) dependsOn.push(second);
    }
    return item('j' + i, { queue, maxAttempts: handoff ? 1 : 20, priority, resources,
      ...(dependsOn.length ? { dependsOn } : {}), ...(pick(3) === 0 ? { assignee: queue + pick(2) } : {}) });
  });
  const capacity = mixed ? 1 + pick(4) : 3;
  const { state, store } = setup(consumers, structuredClone(jobs), capacity, 256);
  const delayed = mixed ? queues[pick(queues.length)] : undefined;
  let step = 0;
  const worktree = (id: string) => id === delayed && step < 24 ? 'preparing' as const : 'ready' as const;
  const trace: string[] = [];
  let now = 1000, run = 0, attempt = 0;
  const pass = () => store.transact(() => {
    // The host renews other live attempts even when an injected expiry jumps the clock.
    expect(expireWorkClaims(state, now, () => true)).toEqual([]);
    return pumpSwarms(state, () => 'threadId', now, Infinity, worktree);
  });
  const active = () => state.tasks.filter(t => t.status === 'queued' || t.status === 'running');
  const owners = new Map<string, Grant>(); // Logical task -> outstanding item.
  const completed = new Set<string>();
  const generations = new Map<string, number>();
  const crashed = new Set<string>();
  const checkpoints = new Map<string, number>();
  const failures = new Map<string, number>();
  const attemptOf = (t: TaskView) => t.attempts.at(-1)!.attemptId;
  const finish = (t: TaskView, failed = false) => {
    emit(state, { type: 'attempt_ended', taskId: t.taskId, at: now, result: failed ? 'failed' : 'done', status: failed ? 'failed' : 'result_ready' });
    if (!failed) emit(state, { type: 'member_turn_completed', taskId: t.taskId });
  };
  const restart = () => {
    // No durable native processes in this harness. On restart the old
    // attempts are known stopped and their jobs return to the tail.
    recoverSwarmClaims(state, now, new Set());
    owners.clear();
    emit(state, { type: 'workflow_interrupted' });
    for (const t of active()) emit(state, { type: 'task_interrupted', taskId: t.taskId, error: 'restart' });
    emit(state, { type: 'script_replayed', runId: 'restart-' + ++run, counted: false });
    emit(state, { type: 'script_started' });
    for (const g of state.swarms!) rejoinSwarm(state, g);
  };
  // This oracle knows accepted claims and completions. It does not call the scheduler's
  // eligibility, routing or idle-outcome helpers to predict the correct answer.
  const check = () => {
    const busy = active();
    expect(busy.length).toBeLessThanOrEqual(capacity);
    if (delayed && step < 24) expect(busy.some(t => t.workspaceId === delayed)).toBe(false);
    expect(new Set(busy.map(t => t.workspaceId)).size).toBe(busy.length);
    expect(new Set(busy.map(t => t.agentId)).size).toBe(busy.length);
    const calls = state.script!.calls;
    expect(calls.length).toBeLessThanOrEqual(state.script!.maxCalls);
    expect(new Set(calls.map(c => c.taskId)).size).toBe(calls.length);
    for (const t of busy) expect(calls.some(c => c.taskId === t.taskId)).toBe(true);
    const work = state.workQueue!;
    const claims = work.claims.filter(c => c.status === 'active');
    expect(claims.length).toBe(owners.size);
    const resources = new Set<string>();
    for (const c of claims) {
      const grant = owners.get(c.taskId)!;
      expect([c.id, c.itemId, c.generation]).toEqual([grant.claimId, grant.item.key, grant.generation]);
      const t = state.tasks.find(t => t.taskId === c.taskId)!;
      expect(c.agentId).toBe(t.agentId);
      if (c.heldUntil === undefined) {
        expect(t.status).toBe('running');
        expect(c.attemptId).toBe(attemptOf(t));
      }
      const job = work.items.find(j => j.id === c.itemId)!;
      expect(job.claimId).toBe(c.id);
      for (const key of job.resources) {
        expect(resources.has(key)).toBe(false);
        resources.add(key);
      }
    }
    expect(work.items.map(j => j.key)).toEqual(jobs.map(j => j.key));
    for (const j of work.items) {
      expect(j.failures ?? 0).toBe(failures.get(j.key) ?? 0);
      const version = checkpoints.get(j.key) ?? 0;
      expect(j.progress.version).toBe(version);
      if (version) expect(j.progress.state).toEqual({ key: j.key, version });
      expect(j.generation).toBe(generations.get(j.key) ?? 0);
      expect(j.status).toBe(completed.has(j.key) ? 'completed' : claims.some(c => c.itemId === j.id) ? 'claimed' : 'pending');
    }
    for (const g of state.swarms!) {
      if (g.stop === 'failed') throw new Error(g.key + ' ' + g.reason + ' ' + JSON.stringify({
        members: g.members.map(({name, turns, lastWake, stopped}) => ({name, turns, lastWake, stopped})),
        items: work.items.filter(i => i.status !== 'completed').map(({key, status, assignee, dependsOn, resources}) => ({key, status, assignee, dependsOn, resources})),
      }));
      if (g.status === 'done') expect(work.items.filter(j => j.queue === g.members[0]!.queue).every(j => completed.has(j.key))).toBe(true);
    }
  };
  try {
    store.transact(() => {
      emit(state, { type: 'deadline_extended', deadlineAt: 10_000_000 });
      for (const q of queues) closeWorkQueue(state, now, q);
    });
    // The first fault is forced so the small CI seed range covers every transition.
    let faultCount = 0;
    for (; step < (mixed ? 280 : 180); step++) {
      now++;
      pass();
      check();
      const runnable = active();
      if (!runnable.length) {
        if (state.swarms!.every(g => g.status === 'done')) break;
        if (delayed && step < 24) continue;
        throw new Error('No eligible turn, timer, gate or external producer can make progress');
      }
      const t = runnable[pick(runnable.length)]!;
      const name = state.agents!.find(a => a.agentId === t.agentId)!.key;
      const record = (action: string) => trace.push(name + ' ' + action);
      store.transact(() => {
        if (t.status === 'queued') {
          record('start');
          const attemptId = 'a' + ++attempt;
          emit(state, { type: 'attempt_started', taskId: t.taskId, attempt: { attemptId, startedAt: now, sessionGeneration: 1 } });
          emit(state, { type: 'attempt_spawned', taskId: t.taskId, runId: attemptId, at: now });
          return;
        }
        const id = attemptOf(t);
        const grant = owners.get(t.taskId);
        if (!grant) {
          const taken = mutateWork(state, t, id, 'claim_work', { operationId: 'claim' + step, leaseMs: 1000 }, now, { worktree }) as Grant | null;
          record('claim ' + (taken?.item.key ?? 'empty'));
          if (!taken) { finish(t); return; }
          const job = jobs.find(j => j.key === taken.item.key)!;
          expect(job.queue).toBe(name.slice(0, -1));
          expect(job.dependsOn?.every(k => completed.has(k)) ?? true).toBe(true);
          expect(completed.has(job.key)).toBe(false);
          expect(taken.generation).toBe((generations.get(job.key) ?? 0) + 1);
          generations.set(job.key, taken.generation);
          owners.set(t.taskId, taken);
          return;
        }
        const ref = { claimId: grant.claimId, generation: grant.generation };
        // After a bounded fault window use a fair, fault-free suffix and require a complete drain.
        const fault = !faultCount ? faults[(initial >>> 0) % faults.length]
          : step < (mixed ? 64 : 40) && pick(3) === 0 ? faults[pick(faults.length)] : undefined;
        if (fault) faultCount++;
        const key = grant.item.key;
        if (fault === 'restart') { record(fault); restart(); return; }
        if (fault === 'fail' || fault === 'noRetry' || fault === 'noHint' || fault === 'checkpointRestart') {
          record(fault + ' ' + key);
          const version = (checkpoints.get(key) ?? 0) + 1;
          const checkpoint = { ...ref, operationId: 'progress' + step, expectedProgressVersion: version - 1, state: { key, version } };
          const saved = mutateWork(state, t, id, 'checkpoint_work', checkpoint, now);
          expect(mutateWork(state, t, id, 'checkpoint_work', checkpoint, now)).toEqual(saved);
          checkpoints.set(key, version);
          if (fault === 'checkpointRestart') { restart(); return; }
          const args = { ...ref, operationId: 'fail' + step, error: 'injected', ...(fault === 'noHint' ? {} : { retry: fault === 'fail' }) };
          const result = mutateWork(state, t, id, 'fail_work', args, now);
          expect(result).toMatchObject({ status: 'pending' });
          expect(mutateWork(state, t, id, 'fail_work', args, now)).toEqual(result);
          expect(() => mutateWork(state, t, id, 'complete_work', { ...ref, operationId: 'late' + step, result: 'late' }, now)).toThrow(/stale/);
          failures.set(key, (failures.get(key) ?? 0) + 1);
          owners.delete(t.taskId);
          if (!mixed) finish(t);
          return;
        }
        if (fault === 'crash' && !crashed.has(name)) {
          record(fault); crashed.add(name);
          failures.set(key, (failures.get(key) ?? 0) + 1);
          releaseWorkClaims(state, now, 'worker failed', t.taskId, id, true);
          owners.delete(t.taskId); finish(t, true); return;
        }
        if (fault === 'expire') {
          record(fault);
          // Renewal can extend a lease beyond the original claim request.
          now = state.workQueue!.claims.find(c => c.id === grant.claimId)!.leaseUntil;
          const expired = expireWorkClaims(state, now, c => c.taskId !== t.taskId);
          expect(expired.map(c => c.id)).toEqual([grant.claimId]);
          expect(() => mutateWork(state, t, id, 'complete_work',
            { ...ref, operationId: 'late' + step, result: 'stale' }, now)).toThrow(/stale/);
          owners.delete(t.taskId); finish(t); return;
        }
        if (fault === 'release') {
          record(fault);
          mutateWork(state, t, id, 'release_claim', { ...ref, operationId: 'release' + step, reason: 'transient' }, now);
          owners.delete(t.taskId);
          if (!mixed) finish(t);
          return;
        }
        if (fault === 'mail') { record(fault); sendMessage(state, name, 'follow up', now); }
        record('complete ' + grant.item.key);
        const complete = () => mutateWork(state, t, id, 'complete_work', { ...ref, operationId: 'complete' + step, result: 'ok' }, now);
        const receipt = complete();
        if (fault === 'duplicate') { record(fault); expect(complete()).toEqual(receipt); }
        completed.add(key);
        owners.delete(t.taskId);
        // The commit is durable even when the worker never sees the acknowledgement.
        if (fault === 'commitCrash' && !crashed.has(name)) {
          record(fault); crashed.add(name);
          releaseWorkClaims(state, now, 'lost acknowledgement', t.taskId, id, true);
          finish(t, true);
        } else if (!mixed || pick(4) === 0) finish(t);
      });
      check();
    }
    expect(faultCount).toBeGreaterThan(0);
    expect(completed.size).toBe(jobs.length);
    expect(owners.size).toBe(0);
    expect(state.swarms!.every(g => g.stop === 'quiet')).toBe(true);
    expect(pass()).toBe(false);
  } catch (error) {
    throw new Error('SWARM_CHAOS_SEED=' + initial + '\n' + trace.join(' → ') + '\n' + String(error), { cause: error });
  }
}

describe('seeded swarm fault traces', () => {
  const seeds = Array.from({ length: count }, (_, i) => seed + i);
  // Regression: both workers took items that became available after their dispatch.
  if (!process.env.SWARM_CHAOS_SEED && !process.env.SWARM_CHAOS_RUNS) seeds.push(81);
  it.each(seeds)('replays seed %i, then drains after faults cease', initial => exercise(initial, 'transient'));
  it.each(seeds)('preserves every job through failed handoffs and lost replies, seed %i', initial => exercise(initial, 'handoff'));
  it.each(seeds)('drains shared queues across restarts and competing long turns, seed %i', initial => exercise(initial, 'mixed'));
});

// A successful turn says nothing about whether the item was completed. With no healthy
// suffix, require a bounded, actionable outcome and never grant work behind a failed item.
describe('persistent worker faults', () => {
  it.each(['crash', 'fail', 'ignore', 'release'] as const)('stops without spinning when all workers %s', fault => {
    const { state, store, pump } = setup([swarm('s', ['a', 'b'].map(name => member(name, { queue: 'default' })), { maxTurns: 2 })],
      [item('first', { resources: ['tree'], maxAttempts: 4 }), item('after', { dependsOn: ['first'] })], 2, 6);
    store.transact(() => closeWorkQueue(state, 1000));
    let attempts = 0;
    for (; attempts < 8; attempts++) {
      pump();
      const queued = state.tasks.filter(t => t.status === 'queued');
      if (!queued.length) break;
      expect(queued).toHaveLength(1);
      const task = queued[0]!;
      const taskId = task.taskId, attemptId = 'a' + attempts;
      store.transact(() => {
        emit(state, { type: 'attempt_started', taskId, attempt: { attemptId, startedAt: 1000, sessionGeneration: 1 } });
        emit(state, { type: 'attempt_spawned', taskId, runId: attemptId, at: 1000 });
        if (fault !== 'ignore') {
          const grant = mutateWork(state, task, attemptId, 'claim_work', { operationId: 'take' }, 1000) as Grant;
          expect(grant.item.key).toBe('first');
          const ref = { operationId: 'end', claimId: grant.claimId, generation: grant.generation };
          if (fault === 'crash') releaseWorkClaims(state, 1000, 'crash', taskId, attemptId, true);
          if (fault === 'fail') mutateWork(state, task, attemptId, 'fail_work', { ...ref, error: 'failed', retry: true }, 1000);
          if (fault === 'release') mutateWork(state, task, attemptId, 'release_claim', { ...ref, reason: 'unable' }, 1000);
        }
        const failed = fault === 'crash';
        emit(state, { type: 'attempt_ended', taskId, at: 1000, status: failed ? 'failed' : 'result_ready', result: failed ? 'failed' : 'done' });
        if (!failed) emit(state, { type: 'member_turn_completed', taskId });
      });
      expect(state.workQueue!.claims.some(c => c.status === 'active')).toBe(false);
    }
    expect(attempts).toBe({ crash: 4, fail: 6, ignore: 2, release: 6 }[fault]);
    expect(state.swarms![0]!.stop).toBe('failed');
    if (fault === 'crash') {
      // Ordinary member failures must preserve the structured result visible to scripts.
      expect(swarmResult(state, 's')).toMatchObject({ stop: 'failed', failure: 'member', reason: expect.stringContaining('Member a'), queues: { default: { failed: 0, pending: 2 } },
        members: ['a', 'b'].map(name => ({ name, status: 'failed', error: expect.stringMatching(/failed/) })) });
    } else {
      expect(state.swarms![0]).toMatchObject({ failure: 'stalled', reason: expect.stringMatching(/member|work/i) });
      expect(() => swarmResult(state, 's')).toThrow(/member|work/i);
    }
    expect(state.workQueue!.items[0]!.status).toBe('pending');
    if (fault === 'crash' || fault === 'fail') expect(state.workQueue!.items[0]!.failures).toBe(attempts);
    expect(state.workQueue!.items[1]).toMatchObject({ status: 'pending', generation: 0 });
    expect(state.script!.calls).toHaveLength(fault === 'crash' ? 2 : attempts);
    // One reconciliation can retire to-dos for the stopped group, without starting work.
    expect(pump().turns).toHaveLength(fault === 'crash' ? 2 : attempts);
    expect(pump().changed).toBe(false);
  });

  it.each([false, true])('cancels pending and claimed work, including a claim held across restart (held=%s)', held => {
    const { state, store, pump } = setup([swarm('s', [member('a', { queue: 'default' })])],
      [item('first', { resources: ['tree'] }), item('after', { dependsOn: ['first'] })]);
    pump();
    const task = state.tasks[0]!, taskId = task.taskId, attemptId = 'worker';
    store.transact(() => {
      emit(state, { type: 'attempt_started', taskId, attempt: { attemptId, startedAt: 1000, sessionGeneration: 1 } });
      emit(state, { type: 'attempt_spawned', taskId, runId: attemptId, at: 1000 });
      const { claimId, generation } = mutateWork(state, task, attemptId, 'claim_work', { operationId: 'take' }, 1000) as Grant;
      if (held) holdWorkClaims(state, 2000);
      emit(state, { type: 'workflow_cancelled' });
      emit(state, { type: 'task_cancelled', taskId });
      cancelWork(state, 1001);
      expect(() => mutateWork(state, task, attemptId, 'complete_work',
        { operationId: 'late', claimId, generation, result: 'stale' }, 1002)).toThrow(/stale/);
    });
    expect(state.workQueue!.items.map(i => i.status)).toEqual(['cancelled', 'cancelled']);
    expect(state.workQueue!.claims.map(c => c.status)).toEqual(['cancelled']);
    expect(pump()).toMatchObject({ changed: false, turns: ['a'] });
  });

  it('keeps a lead responsible for a failed worker even with no other consumer', () => {
    const { state, store, pump } = setup([swarm('s', [member('worker', { queue: 'default', workspace: 'tree' }),
      member('lead')], { lead: 'lead' })], [item('job')]);
    store.transact(() => {
      closeWorkQueue(state, 1000);
      pumpSwarms(state, () => 'threadId', 1000, 2, () => ({ failed: 'cannot prepare' }));
    });
    expect(state.swarms![0]!.status).toBe('running');
    expect(state.todos!.open).toContainEqual(expect.objectContaining({ subject: 'member:s:worker', told: [{ who: 'lead', at: 1000 }] }));
    expect(state.workQueue!.claims).toHaveLength(0);
    expect(pump().turns).toEqual(['lead']);
  });
});

// These faults need several operations in one turn, competing producers, or an actual script replay.
// An oracle that only drains a fixed backlog after the faults stop would miss starvation.
describe('progress under sustained contention', () => {
  it.each([1, 6])('keeps working while the peer worktree is preparing (maxTurns=%i)', maxTurns => {
    const h = harness([swarm('s', [member('hot', { queue: 'hot' }), member('cold', { queue: 'cold', workspace: 'tree' })], { maxTurns })],
      [item('initial', { queue: 'hot' }), item('old', { queue: 'cold' })], 1, 32);
    h.pump(['tree']);
    const task = h.queued()[0]!;
    h.start(task);
    const first = h.claim(task);
    h.tx(() => {
      for (let i = 0; i < 15; i++) enqueueWork(h.state, { key: 'hot' + i, title: 'Fresh', queue: 'hot' }, 1000);
      for (const queue of ['hot', 'cold']) closeWorkQueue(h.state, 1000, queue);
    });
    h.complete(task, first);
    for (let i = 0; i < 15; i++) {
      h.pump(['tree']);
      const grant = h.claim(task);
      expect(grant.item.key).toBe('hot' + i);
      h.complete(task, grant);
    }
    expect(h.take(task)).toBeNull();
    h.finish(task);
    expect(h.pump().turns).toEqual(['hot', 'cold']);
    const peer = h.queued()[0]!;
    h.start(peer);
    h.complete(peer, h.claim(peer));
    h.finish(peer);
    h.pump();
    expect(h.state.swarms![0]!.stop).toBe('quiet');
    expect(h.state.workQueue!.items.filter(i => i.status === 'completed')).toHaveLength(17);
  });

  it('respects the older offer between a peer being dispatched and its first claim', () => {
    const h = harness([swarm('s', [member('hot', { queue: 'hot' }), member('cold', { queue: 'cold', workspace: 'tree' })])],
      [item('old', { queue: 'cold', resources: ['x'] }), ...[1, 2, 3, 4].map(i => item('hot' + i, { queue: 'hot' }))], 2);
    h.pump(['tree']);
    const hot = h.queued()[0]!;
    h.start(hot);
    for (let i = 0; i < 4; i++) h.complete(hot, h.claim(hot));
    expect(h.pump().turns).toEqual(['hot', 'cold']);
    h.tx(() => enqueueWork(h.state, { key: 'fresh', title: 'Fresh', queue: 'hot', resources: ['x'] }, 1000));
    expect(h.take(hot)).toBeNull();
    h.finish(hot);
    const cold = h.queued()[0]!;
    h.start(cold);
    expect(h.claim(cold).item.key).toBe('old');
  });

  it.each(['calls', 'tree'])('keeps the current turn productive when a peer has no remaining %s budget', limit => {
    const h = harness([swarm('s', [member('hot', { queue: 'hot' }), member('cold', { queue: 'cold' })])],
      [item('first', { queue: 'hot' }), item('old', { queue: 'cold' })], 1, limit === 'calls' ? 1 : 32);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    for (let i = 0; i < 6; i++) {
      const grant = h.claim(task);
      h.complete(task, grant);
      if (i < 5) h.tx(() => enqueueWork(h.state, { key: 'hot' + i, title: 'Fresh', queue: 'hot' }, 1000));
      h.pump([], limit === 'tree' ? 0 : Infinity);
    }
    h.finish(task);
    h.pump([], 0);
    expect(h.state.swarms![0]!.failure).toBe('budget');
    expect(h.state.workQueue!.items.filter(i => i.status !== 'completed').map(i => i.key)).toEqual(['old']);
  });

  it('does not let continuous lead mail consume every slot before the first claim', () => {
    const h = harness([swarm('s', [member('boss'), member('worker', { queue: 'q' })], { lead: 'boss' })],
      [item('job', { queue: 'q' })], 1, 80);
    for (let i = 0; i < 32; i++) {
      const name = h.pump().turns.at(-1)!;
      const task = h.queued()[0]!;
      h.start(task);
      if (name === 'worker') {
        h.complete(task, h.claim(task));
        h.finish(task);
        break;
      }
      h.tx(() => sendMessage(h.state, 'boss', 'request ' + i, 1000));
      h.finish(task);
    }
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', doneBy: 'worker', generation: 1 });
    expect(h.pump().turns.at(-1)).toBe('boss');
  });

  it('rotates an unchanged job away from a worker that keeps handing it back in one turn', () => {
    const h = harness([swarm('s', ['giver', 'peer'].map(name => member(name, { queue: 'q' })))],
      [item('job', { queue: 'q', assignee: 'giver' })], 1);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    let returned = 0;
    for (; returned < 30; returned++) {
      const grant = h.take(task);
      if (!grant) break;
      h.tx(() => mutateWork(h.state, task, task.attempts[0]!.attemptId, 'release_claim', {
        operationId: 'return' + returned, claimId: grant.claimId, generation: grant.generation, reason: 'cannot do this',
      }, 1000));
      h.pump();
    }
    expect(returned).toBe(1);
    expect(h.state.todos?.open.some(t => t.kind === 'spin') ?? false).toBe(false);
    h.finish(task);
    expect(h.pump().turns).toEqual(['giver', 'peer']);
    const peer = h.queued()[0]!;
    h.start(peer);
    h.complete(peer, h.claim(peer));
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', doneBy: 'peer', generation: returned + 1 });
  });

  it.each(['solo', 'waitFor', 'abandon'])('preserves useful work when three claims return via %s', mode => {
    const roster = mode === 'abandon' ? ['giver', 'peer'] : ['giver'];
    const h = harness([swarm('s', roster.map(name => member(name, { queue: 'q' })))],
      [item('job', { queue: 'q', assignee: 'giver' }), item('gate', { gate: true })], 1);
    h.pump();
    let task = h.queued()[0]!;
    h.start(task);
    for (let i = 0; i < 3; i++) {
      const grant = h.claim(task);
      const id = task.attempts[0]!.attemptId;
      if (mode === 'abandon') {
        h.tx(() => releaseWorkClaims(h.state, 1000, 'turn ended', task.taskId, id));
        h.finish(task);
        h.pump();
        task = h.queued()[0]!;
        h.start(task);
      } else {
        h.tx(() => mutateWork(h.state, task, id, 'release_claim', {
          operationId: 'back' + i, claimId: grant.claimId, generation: grant.generation, reason: 'defer',
          ...(mode === 'waitFor' && i === 2 ? { waitFor: ['gate'] } : {}),
        }, 1000));
      }
    }
    const job = h.state.workQueue!.items[0]!;
    expect(job.failures ?? 0).toBe(0);
    if (mode === 'waitFor') {
      expect(job).toMatchObject({ status: 'pending', assignee: 'giver', dependsOn: ['gate'] });
      expect(job.idleClaims).toBeUndefined();
      expect(h.take(task)).toBeNull();
      return;
    }
    if (mode === 'solo') {
      h.pump();
      expect(h.state.todos?.open.some(t => t.kind === 'spin')).toBe(true);
    }
    h.complete(task, h.claim(task));
    expect(job).toMatchObject({ doneBy: mode === 'solo' ? 'giver' : 'peer', generation: 4 });
  });

  it('keeps a closed downstream queue alive behind a two-resource offer displaced by another swarm', () => {
    const h = harness(['one', 'two', 'three'].map(name => swarm(name, [member(name, { queue: name })])), [
      item('first', { queue: 'one', resources: ['x'] }),
      item('pair', { queue: 'two', resources: ['x', 'y'] }),
      item('next', { queue: 'two', resources: ['y'] }),
      item('last', { queue: 'three', dependsOn: ['next'] }),
    ]);
    h.tx(() => { for (const name of ['one', 'two', 'three']) closeWorkQueue(h.state, 1000, name); });
    // 'first' displaces 'pair' before any real claim. 'next' still waits behind 'pair' in this pass.
    expect(h.pump().turns).toEqual(['one']);
    expect(h.state.swarms![2]!.status).toBe('running');
    for (const key of ['first', 'pair', 'next', 'last']) {
      const task = h.queued()[0]!;
      h.start(task);
      const grant = h.claim(task);
      expect(grant.item.key).toBe(key);
      h.complete(task, grant);
      h.finish(task);
      h.pump();
    }
    expect(h.state.swarms!.map(g => g.stop)).toEqual(['quiet', 'quiet', 'quiet']);
  });

  it.each(['held', 'gate', 'dependency', 'unstaffed', 'ready'])('only drains conflicting resources for a runnable queue (%s)', mode => {
    const h = harness(['y', 'churn', 'pair', 'x', 'z'].map(name => swarm(name, [member(name, { queue: name })])), [
      item('busy', { queue: 'y', resources: ['y'] }), item('control', { queue: 'churn' }), item('gate', { gate: true }),
      item('pair', { queue: mode === 'unstaffed' ? 'nobody' : 'pair', resources: ['x', 'y'], gate: mode === 'gate',
        hold: mode === 'held', ...(mode === 'dependency' ? { dependsOn: ['gate'] } : {}) }),
    ], 5);
    h.pump();
    const [holder, churn] = h.queued();
    h.start(holder!);
    const busy = h.claim(holder!);
    h.start(churn!);
    for (let i = 0; i < 3; i++) {
      h.complete(churn!, h.claim(churn!));
      if (i < 2) h.tx(() => enqueueWork(h.state, { key: 'turn' + i, title: 'Churn', queue: 'churn' }, 1000));
    }
    h.finish(churn!);
    h.tx(() => {
      for (const key of ['x', 'z']) {
        enqueueWork(h.state, { key, title: key, queue: key, resources: [key] }, 1000);
        closeWorkQueue(h.state, 1000, key);
      }
    });
    const turns = h.pump().turns;
    expect(turns).toContain('z');
    expect(turns.includes('x')).toBe(mode !== 'ready');
    expect(h.state.swarms!.find(g => g.key === 'x')!.status).toBe('running');
    if (mode === 'ready') {
      h.complete(holder!, busy);
      h.finish(holder!);
      expect(h.pump().turns).toContain('pair');
      const pair = h.queued().find(t => t.taskId === h.state.swarms!.find(g => g.key === 'pair')!.members[0]!.taskId)!;
      h.start(pair);
      h.complete(pair, h.claim(pair));
      h.finish(pair);
      expect(h.pump().turns).toContain('x');
    }
  });

  it.each([false, true])('drains alternating locks for an older job needing both (cross-queue=%s)', separate => {
    const workers = ['a', 'b'].map(name => member(name, { queue: 'q' }));
    if (separate) workers.push(member('both', { queue: 'pair' }));
    const h = harness([swarm('s', workers)], [item('first', { queue: 'q', resources: ['x'] }),
      item('second', { queue: 'q', resources: ['y'] })], 2, 64);
    h.pump();
    const tasks = h.queued();
    const claims = tasks.map(t => { h.start(t); return h.claim(t); });
    h.tx(() => enqueueWork(h.state, { key: 'old', title: 'Both', resources: ['x', 'y'], priority: 100, queue: separate ? 'pair' : 'q' }, 1000));
    for (let n = 0; n < 60; n++) {
      const i = n % 2, t = tasks[i]!;
      h.tx(() => enqueueWork(h.state, { key: 'fresh' + n, title: 'Fresh', resources: [i ? 'y' : 'x'], priority: -100, queue: 'q' }, 1000));
      h.complete(t, claims[i]!);
      h.pump();
      const next = h.take(t);
      if (next) { claims[i] = next; continue; }
      h.finish(t);
      const other = tasks[1 - i]!;
      h.complete(other, claims[1 - i]!);
      h.finish(other);
      h.pump();
      const peer = h.queued()[0]!;
      h.start(peer);
      const grant = h.claim(peer);
      expect(grant.item.key).toBe('old');
      h.complete(peer, grant);
      break;
    }
    expect(h.state.workQueue!.items.find(i => i.key === 'old')).toMatchObject({ generation: 1, status: 'completed' });
  });
});

describe('replaying a failed consumer after the producer closed the queue', () => {
  it.each(['idle', 'fail-after-claim'] as const)('drains and ends after %s without manual intervention', async fault => {
    const h = await runtimeHarness({ w: fault === 'idle' ? ['idle'] : [fault, fault] });
    const queue = fault === 'idle' ? 'named' : 'default';
    const closed = () => queue === 'default' ? h.state().workQueue!.closedAt : h.state().workQueue!.queues?.[queue]?.closedAt;
    await h.call('run_script', { goal: 'Drain', plan: 'Close before starting the consumer', maxAgents: 32, maxConcurrent: 1,
      script: 'const queue = "' + queue + '"; await enqueueWork({key:"job", title:"Job", input:0, queue}); await closeWorkQueue({key:"end", queue});'
        + 'return await swarm("Process job", {key:"crew", maxTurns:8, members:[{name:"w",queue}]});' });
    await h.until(() => expect(h.state().script?.status).toBe('failed'));
    expect(h.item('job')?.status).toBe('pending');
    expect(closed()).toBeDefined();
    await h.call('replay_script');
    await h.until(() => expect(h.state().script?.revision).toBe(1));
    await h.until(() => expect(h.state().script?.status === 'failed' || h.item('job')?.status === 'completed').toBe(true));
    expect(h.turns.at(-1)).toBe('w:drain');
    expect(closed()).toBeDefined();
    await h.until(() => expect(h.state().script?.status).toBe('result_ready'));
    expect(h.swarm().stop).toBe('quiet');
    expect(h.item('job')).toMatchObject({ status: 'completed', generation: fault === 'idle' ? 1 : 3 });
  });
});

describe('adversarial ordering across consumers', () => {
  it('rotates to a healthy member even if it already finished more work than its peers', () => {
    const names = ['a', 'b', 'good'];
    const h = harness([swarm('s', names.map(name => member(name, { queue: 'q' })), { maxTurns: 30 })], [], 1, 40);
    for (let i = 0; i < 10; i++) {
      h.tx(() => enqueueWork(h.state, { key: 'done' + i, title: 'Warm up', queue: 'q', assignee: 'good' }, 1000));
      h.pump();
      const task = h.queued()[0]!;
      h.start(task);
      h.complete(task, h.claim(task));
      h.finish(task);
    }
    h.tx(() => enqueueWork(h.state, { key: 'job', title: 'Job', queue: 'q', maxAttempts: 1 }, 1000));
    for (let i = 0; i < 6; i++) {
      const name = h.pump().turns.at(-1);
      const task = h.queued()[0]!;
      h.start(task);
      const grant = h.claim(task);
      if (name === 'good') h.complete(task, grant);
      else h.tx(() => mutateWork(h.state, task, task.attempts[0]!.attemptId, 'fail_work',
        { operationId: 'fail', claimId: grant.claimId, generation: grant.generation, error: 'broken' }, 1000));
      h.finish(task);
      if (name === 'good') break;
    }
    expect(h.state.workQueue!.items.at(-1)).toMatchObject({ key: 'job', doneBy: 'good', generation: 3 });
  });

  it('does not turn a long-running consumer back into a first-time claimant after archiving receipts', () => {
    const h = harness([swarm('s', [member('hot', { queue: 'hot' }), member('cold', { queue: 'cold' })])],
      [item('hot', { queue: 'hot' }), item('old', { queue: 'cold' })], 1);
    h.pump();
    const hot = h.queued()[0]!;
    h.start(hot);
    h.complete(hot, h.claim(hot));
    h.tx(() => {
      archiveRecords(h.state, 1000, 0, 1);
      enqueueWork(h.state, { key: 'fresh', title: 'Fresh', queue: 'hot' }, 1000);
    });
    expect(h.state.workQueue!.claims).toHaveLength(0);
    expect(h.take(hot)).toBeNull();
    h.finish(hot);
    expect(h.pump().turns).toEqual(['hot', 'cold']);
  });

  it.each(['failure', 'return'] as const)('reaches the healthy third swarm after repeated %s handoffs', fault => {
    const names = ['a', 'b', 'good'];
    const h = harness(names.map(name => swarm(name, [member(name, { queue: 'q' })], { maxTurns: 40 })),
      [item('job', { queue: 'q' })], 1, 32);
    h.tx(() => closeWorkQueue(h.state, 1000, 'q'));
    const seen: string[] = [];
    for (let i = 0; i < 26; i++) {
      h.pump();
      const task = h.queued()[0]!;
      const name = h.state.agents!.find(a => a.agentId === task.agentId)!.key;
      seen.push(name);
      h.start(task);
      const grant = h.claim(task);
      if (name === 'good') h.complete(task, grant);
      else h.tx(() => mutateWork(h.state, task, task.attempts[0]!.attemptId, fault === 'failure' ? 'fail_work' : 'release_claim', {
        operationId: 'handoff', claimId: grant.claimId, generation: grant.generation,
        ...(fault === 'failure' ? { error: 'fault' } : { reason: 'no progress' }),
      }, 1000));
      h.finish(task);
      if (name === 'good') break;
    }
    expect(seen).toEqual(['a', 'b', 'good']);
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', doneBy: 'good' });
    h.pump();
    expect(h.state.swarms!.every(g => g.stop === 'quiet')).toBe(true);
  });

  it.each(['failure', 'return'] as const)('does not bounce the same job between two live attempts after %s', fault => {
    const h = harness([swarm('s', ['a', 'b', 'good'].map(name => member(name, { queue: 'q' })))],
      [item('job', { queue: 'q' }), item('setup', { queue: 'q', assignee: 'b', priority: 1 })], 2);
    h.pump();
    const tasks = h.queued();
    for (const task of tasks) h.start(task);
    const by = (name: string) => tasks.find(task => h.state.agents!.some(a => a.key === name && a.agentId === task.agentId))!;
    const setup = h.claim(by('b'));
    expect(setup.item.key).toBe('setup');
    h.complete(by('b'), setup);
    let count = 0;
    for (; count < 30; count++) {
      const t = by(count % 2 ? 'b' : 'a');
      const grant = h.take(t);
      if (!grant) break;
      expect(grant.item.key).toBe('job');
      h.tx(() => mutateWork(h.state, t, t.attempts[0]!.attemptId, fault === 'failure' ? 'fail_work' : 'release_claim', {
        operationId: 'handoff' + count, claimId: grant.claimId, generation: grant.generation,
        ...(fault === 'failure' ? { error: 'fault' } : { reason: 'no progress' }),
      }, 1000));
    }
    expect(count).toBe(2);
    h.finish(by('a'));
    h.pump();
    const healthy = h.queued()[0]!;
    h.start(healthy);
    h.complete(healthy, h.claim(healthy));
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', doneBy: 'good' });
  });

  it.each(['retry', 'amend', 'restart'])('allows unrelated work and reopens a handoff on %s', action => {
    const h = harness([swarm('s', [member('worker', { queue: 'q' })])],
      [item('job', { queue: 'q', resources: ['x'] }), item('other', { queue: 'q', resources: ['x'] })], 1);
    h.pump();
    let task = h.queued()[0]!;
    h.start(task);
    const job = h.claim(task);
    expect(job.item.key).toBe('job');
    h.tx(() => mutateWork(h.state, task, task.attempts[0]!.attemptId, 'fail_work',
      { operationId: 'fail', claimId: job.claimId, generation: job.generation, error: 'fault' }, 1000));
    const other = h.claim(task);
    expect(other.item.key).toBe('other');
    h.complete(task, other);
    h.tx(() => archiveRecords(h.state, 1000, 0, 1));
    expect(h.take(task)).toBeNull();
    if (action === 'restart') {
      h.replay(task);
      h.pump();
      task = h.queued()[0]!;
      h.start(task);
    } else h.tx(() => {
      if (action === 'retry') retryWork(h.state, { key: 'job' }, 1000);
      else updateWork(h.state, { key: 'job', title: 'Revised job' }, 1000);
    });
    const next = h.claim(task);
    expect(next).toMatchObject({ item: { key: 'job' }, generation: 2 });
    h.complete(task, next);
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', failures: 1 });
  });

  it('keeps mail-triggered first claims from repeatedly overtaking an older resource offer', () => {
    const h = harness([swarm('s', [member('hot', { queue: 'hot' }), member('cold', { queue: 'cold', workspace: 'tree' })], { maxTurns: 24 })],
      [item('old', { queue: 'cold', resources: ['x'] }), ...[1, 2, 3, 4].map(i => item('hot' + i, { queue: 'hot' }))], 2, 64);
    h.pump(['tree']);
    const init = h.queued()[0]!;
    h.start(init);
    for (let i = 0; i < 4; i++) h.complete(init, h.claim(init));
    h.finish(init);
    for (let i = 0; i < 16; i++) {
      h.tx(() => sendMessage(h.state, 'hot', 'notice ' + i, 1000));
      h.pump();
      const cold = h.queued().find(t => t.agentId !== init.agentId);
      const hot = h.queued().find(t => t.agentId === init.agentId);
      h.start(cold!);
      h.start(hot!);
      h.tx(() => enqueueWork(h.state, { key: 'fresh' + i, title: 'Fresh', queue: 'hot', resources: ['x'] }, 1000));
      const newer = h.take(hot!);
      const older = h.take(cold!);
      if (newer) h.complete(hot!, newer);
      if (older) h.complete(cold!, older);
      h.finish(hot!);
      h.finish(cold!);
      if (older) break;
    }
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', doneBy: 'cold' });
  });
});
