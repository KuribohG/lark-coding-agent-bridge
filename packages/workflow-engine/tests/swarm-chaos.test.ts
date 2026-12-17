import { describe, expect, it } from 'vitest';
import { sendMessage } from '../src/engine/durable-agents';
import { emit } from '../src/engine/kernel-store';
import { swarmResult } from '../src/engine/swarm';
import { rejoinSwarm } from '../src/engine/swarm-lifecycle';
import { pumpSwarms } from '../src/engine/swarm-pump';
import type { TaskView } from '../src/engine/types';
import { adoptWorkClaims, cancelWork, closeWorkQueue, expireWorkClaims, holdWorkClaims, mutateWork, releaseWorkClaims } from '../src/engine/work-queue';
import { item, member, setup, swarm } from './helpers/swarm';

// Reproduce one trace with SWARM_CHAOS_SEED=<number>. Choices depend only on the seed and
// roster order, never wall time, UUIDs, real workers or the order of asynchronous callbacks.
const seed = Number(process.env.SWARM_CHAOS_SEED ?? 1);
const count = Number(process.env.SWARM_CHAOS_RUNS ?? (process.env.SWARM_CHAOS_SEED ? 1 : 12));
if (!Number.isSafeInteger(seed) || !Number.isSafeInteger(count) || count < 1 || count > 10000) throw new Error('Invalid swarm chaos seed or run count');

type Grant = { claimId: string; generation: number; item: { key: string } };
const transient = ['restart', 'crash', 'expire', 'release', 'duplicate', 'mail'] as const;

const handoffs = ['fail', 'noRetry', 'noHint', 'commitCrash', 'checkpointRestart', ...transient] as const;

function exercise(initial: number, handoff: boolean) {
  const faults = handoff ? handoffs : transient;
  let random = initial >>> 0;
  const pick = (size: number) => {
    random = (Math.imul(random, 1664525) + 1013904223) >>> 0;
    return Math.floor(random / 0x100000000 * size);
  };
  const queues = ['build', 'check', 'ship'];
  const groups = queues.map((queue, i) => swarm(queue, [0, 1].map(n =>
    member(queue + n, { queue, workspace: n ? queue : 'shared-' + (i % 2) })), { maxTurns: 40 }));
  const jobs = Array.from({ length: 9 }, (_, i) => {
    const queue = queues[i % 3]!;
    return item('j' + i, { queue, maxAttempts: handoff ? 1 : 20, priority: pick(4), resources: ['r' + pick(3)],
      ...(i >= 3 ? { dependsOn: ['j' + pick(i)] } : {}), ...(pick(3) === 0 ? { assignee: queue + pick(2) } : {}) });
  });
  const { state, store } = setup(groups, structuredClone(jobs), 3, 256);
  const trace: string[] = [];
  let now = 1000, run = 0, attempt = 0;
  const pass = () => store.transact(() => {
    // The host renews other live attempts even when an injected expiry jumps the clock.
    expect(expireWorkClaims(state, now, () => true)).toEqual([]);
    return pumpSwarms(state, () => 'threadId', now);
  });
  const active = () => state.tasks.filter(t => t.status === 'queued' || t.status === 'running');
  const owners = new Map<string, Grant>(); // Logical task -> outstanding item, retained across restarts.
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
    holdWorkClaims(state, state.deadlineAt);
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
    expect(busy.length).toBeLessThanOrEqual(3);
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
      if (g.status === 'done') expect(work.items.filter(j => j.queue === g.key).every(j => completed.has(j.key))).toBe(true);
    }
  };
  try {
    store.transact(() => {
      emit(state, { type: 'deadline_extended', deadlineAt: 10_000_000 });
      for (const q of queues) closeWorkQueue(state, now, q);
    });
    // The first fault is forced so the small CI seed range covers every transition.
    let faultCount = 0;
    for (let step = 0; step < 180; step++) {
      now++;
      pass();
      check();
      const runnable = active();
      if (!runnable.length) {
        if (state.swarms!.every(g => g.status === 'done')) break;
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
          adoptWorkClaims(state, t, attemptId, now);
          emit(state, { type: 'attempt_spawned', taskId: t.taskId, runId: attemptId, at: now });
          return;
        }
        const id = attemptOf(t);
        const grant = owners.get(t.taskId);
        if (!grant) {
          const taken = mutateWork(state, t, id, 'claim_work', { operationId: 'claim', leaseMs: 1000 }, now) as Grant | null;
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
          : step < 40 && pick(3) === 0 ? faults[pick(faults.length)] : undefined;
        if (fault) faultCount++;
        const key = grant.item.key;
        if (fault === 'restart') { record(fault); restart(); return; }
        if (fault === 'fail' || fault === 'noRetry' || fault === 'noHint' || fault === 'checkpointRestart') {
          record(fault + ' ' + key);
          const version = (checkpoints.get(key) ?? 0) + 1;
          const checkpoint = { ...ref, operationId: 'progress', expectedProgressVersion: version - 1, state: { key, version } };
          const saved = mutateWork(state, t, id, 'checkpoint_work', checkpoint, now);
          expect(mutateWork(state, t, id, 'checkpoint_work', checkpoint, now)).toEqual(saved);
          checkpoints.set(key, version);
          if (fault === 'checkpointRestart') { restart(); return; }
          const args = { ...ref, operationId: 'fail', error: 'injected', ...(fault === 'noHint' ? {} : { retry: fault === 'fail' }) };
          const result = mutateWork(state, t, id, 'fail_work', args, now);
          expect(result).toMatchObject({ status: 'pending' });
          expect(mutateWork(state, t, id, 'fail_work', args, now)).toEqual(result);
          expect(() => mutateWork(state, t, id, 'complete_work', { ...ref, operationId: 'late', result: 'late' }, now)).toThrow(/stale/);
          failures.set(key, (failures.get(key) ?? 0) + 1);
          owners.delete(t.taskId);
          finish(t);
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
          // Adoption and renewal can extend a lease beyond the original claim request.
          now = state.workQueue!.claims.find(c => c.id === grant.claimId)!.leaseUntil;
          const expired = expireWorkClaims(state, now, c => c.taskId !== t.taskId);
          expect(expired.map(c => c.id)).toEqual([grant.claimId]);
          expect(() => mutateWork(state, t, id, 'complete_work',
            { ...ref, operationId: 'late', result: 'stale' }, now)).toThrow(/stale/);
          owners.delete(t.taskId); finish(t); return;
        }
        if (fault === 'release') {
          record(fault);
          mutateWork(state, t, id, 'release_claim', { ...ref, operationId: 'release', reason: 'transient' }, now);
          owners.delete(t.taskId); finish(t); return;
        }
        if (fault === 'mail') { record(fault); sendMessage(state, name, 'follow up', now); }
        record('complete ' + grant.item.key);
        const complete = () => mutateWork(state, t, id, 'complete_work', { ...ref, operationId: 'complete', result: 'ok' }, now);
        const receipt = complete();
        if (fault === 'duplicate') { record(fault); expect(complete()).toEqual(receipt); }
        completed.add(key);
        owners.delete(t.taskId);
        // The commit is durable even when the worker never sees the acknowledgement.
        if (fault === 'commitCrash' && !crashed.has(name)) {
          record(fault); crashed.add(name);
          releaseWorkClaims(state, now, 'lost acknowledgement', t.taskId, id, true);
          finish(t, true);
        } else finish(t);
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
  it.each(seeds)('replays seed %i, then drains after faults cease', initial => exercise(initial, false));
  it.each(seeds)('preserves every job through failed handoffs and lost replies, seed %i', initial => exercise(initial, true));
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
