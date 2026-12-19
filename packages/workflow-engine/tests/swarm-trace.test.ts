import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { expect, it } from 'vitest';
import { emit } from '../src/engine/kernel-store';
import { membership } from '../src/engine/swarm-membership';
import type { TaskView, WorkflowView } from '../src/engine/types';
import { enqueueWork, mutateWork, recoverSwarmClaims, releaseWorkClaims, updateWork } from '../src/engine/work-queue';
import { item, member, swarm } from './helpers/swarm';
import { harness } from './helpers/swarm-turns';

// SwarmTrace.cfg uses two initial seats and two spare IDs.
// A successful stream job is immediately followed by a fresh key in slot 3.
const ids = [1, 2, 3, 4];
const id = (name?: string) => name ? Number.parseInt(name.slice(1), 10) : 0;
function snapshot(state: WorkflowView) {
  const { items, claims, owed } = state.workQueue!;
  const group = state.swarms![0]!;
  const { team, tickets, needsStaff } = membership(group);
  const slots = new Map(items.map(entry => [id(entry.key), entry]));
  const slot = (j: number) => slots.get(j);
  const deps = slot(2)?.dependsOn;
  if (deps?.length !== 1) throw new Error('The child must have exactly one dependency');
  const number = (itemId: string) => id(items.find(entry => entry.id === itemId)!.key);
  const active = ids.map(w => claims.find(c => c.status === 'active' &&
    state.agents?.some(a => a.agentId === c.agentId && a.key === 'w' + w)));
  return {
    line: items.map((job, i) => ({ job, pos: job.position ?? i })).filter(({ job }) => job.status === 'pending')
      .sort((a, b) => a.pos - b.pos).map(({ job }) => id(job.key)),
    running: active.map(c => c ? number(c.itemId) : 0), frozen: active.map(c => Boolean(c?.frozen)),
    last: ids.map(j => id(slot(j)?.handedBack?.by)),
    done: ids.map(j => slot(j)?.status === 'completed'),
    fenced: ids.map(j => Boolean(slot(j)?.withdrawn || slot(j)?.supersededBy || slot(j)?.status === 'cancelled')),
    parent: slot(4) ? 4 : 1, child: id(deps[0]),
    urgent: (slot(3)?.priority ?? 0) > 0, owed: Boolean(owed),
    team: ids.map(w => team.some(m => id(m.name) === w)),
    responsive: ids.map(w => team.some(m => id(m.name) === w && !m.needsPoll)),
    tickets: ids.map(w => tickets.some(m => id(m.name) === w)), needsStaff,
    failures: ids.map(w => {
      const event = group.members[w - 1]?.failure;
      return event ? [event.job ? number(event.job) : 0, event.needsStaff] : [];
    }),
  };
}

type Grant = { task: TaskView; attempt: string; claimId: string; generation: number; key: string };
type Input = 'pull' | 'ok' | 'back' | 'fail' | 'hire' | 'restart' | 'edit' | 'cancel' | 'replace' | 'late';
const layouts = {
  Split: { parent: ['x'], child: ['y'], stream: ['y'] },
  Both: { parent: ['x', 'y'], child: ['y'], stream: ['x'] },
  NoLocks: { parent: [], child: [], stream: [] },
};
function run(seed: number, prefix: [Input, number?][] = [], layout: keyof typeof layouts = 'Split', capacity = 4) {
  const locks = layouts[layout];
  const initial = swarm('s', ['w1', 'w2'].map(name => member(name, { queue: 'q' })), { maxTurns: 100 });
  const h = harness([initial], [
    item('j1', { queue: 'q', resources: locks.parent }),
    item('j2', { queue: 'q', resources: locks.child, dependsOn: ['j1'] }),
    item('j3', { queue: 'q', resources: locks.stream }),
  ], capacity, 512);
  const { state } = h;
  const group = state.swarms![0]!;
  const steps = [{ op: 'start', w: 0, view: snapshot(state) }];
  const record = (op: string, w: number) => steps.push({ op, w, view: snapshot(state) });
  const active = new Map<number, Grant>();
  const stale = new Map<number, Grant>();
  const dispatch = () => {
    h.pump();
    for (const task of h.queued()) h.start(task);
  };
  const running = (w: number) => state.tasks.find(t => t.taskId === group.members[w - 1]?.taskId && t.status === 'running');
  const stream = () => state.workQueue!.items.filter(job => id(job.key) === 3).at(-1)!;
  let refill = 0;
  function step(op: Input, w = 0) {
    const held = active.get(w);
    const worker = 'w' + w;
    switch (op) {
      case 'pull': {
        const task = running(w);
        if (!task || held) throw new Error('Invalid pull by ' + worker + ' at step ' + steps.length);
        const grant = h.take(task);
        const claim = state.workQueue!.claims.find(c => c.taskId === task.taskId && c.status === 'active');
        if (claim?.id !== grant?.claimId || claim?.generation !== grant?.generation ||
          grant && !state.workQueue!.items.some(job => job.id === claim?.itemId && job.key === grant.item.key))
          throw new Error('Pull result disagrees with the journal for ' + worker);
        if (grant) active.set(w, { task, attempt: task.attempts.at(-1)!.attemptId,
          claimId: grant.claimId, generation: grant.generation, key: grant.item.key });
        else if (seed) h.finish(task);
        break;
      }
      case 'ok':
      case 'back': {
        if (!held) throw new Error(worker + ' received no grant before ' + op);
        const { task, attempt, claimId, generation, key } = held;
        if (op === 'ok') h.tx(() => mutateWork(state, task, attempt, 'complete_work',
          { claimId, generation, operationId: 'ok' + steps.length, result: key }, 1000));
        else h.tx(() => mutateWork(state, task, attempt, 'release_claim',
          { claimId, generation, operationId: 'back' + steps.length, reason: 'interrupted' }, 1000));
        active.delete(w);
        if (stream().status === 'completed') {
          const priority = stream().priority ?? 0;
          h.tx(() => enqueueWork(state, { key: 'j3.' + ++refill, title: key, priority, resources: locks.stream, queue: 'q' }, 1000));
        }
        break;
      }
      case 'edit':
        h.tx(() => updateWork(state, { key: stream().key, priority: stream().priority ? 0 : 1 }, 1000));
        break;
      case 'cancel':
        h.tx(() => updateWork(state, { key: 'j1', cancel: true }, 1000));
        break;
      case 'replace':
        h.tx(() => enqueueWork(state, { key: 'j4', title: 'next', queue: 'q', resources: locks.parent, supersedes: ['j1'] }, 1000));
        break;
      case 'fail':
        h.staff({ confirmFailure: { member: worker, evidence: 'removed' } });
        if (held) stale.set(w, held);
        break;
      case 'hire':
        h.staff({ add: ['w' + (group.members.length + 1)], predecessor: worker });
        break;
      case 'late': {
        const old = [...stale.values()].find(g => g.key === held?.key);
        if (!old) throw new Error('No stale grant to replay against ' + worker);
        expect(() => h.tx(() => mutateWork(state, old.task, old.attempt, 'complete_work', {
          operationId: 'late' + steps.length, claimId: old.claimId, generation: old.generation, result: 'obsolete',
        }, 1000))).toThrow(/stale/i);
        break;
      }
      case 'restart': {
        // Hold every hosted process across recovery. Only independent exit
        // confirmations let the kernel return the jobs to the queue.
        h.tx(() => {
          recoverSwarmClaims(state, 1000, new Set([...active.values()].map(g => g.task.taskId)));
          emit(state, { type: 'workflow_interrupted' });
        });
        record(op, w);
        for (const [owner, grant] of active) {
          h.tx(() => releaseWorkClaims(state, 1000, 'stopped', grant.task.taskId, grant.attempt));
          record('back', owner);
        }
        active.clear();
        h.tx(() => {
          for (const task of state.tasks) if (task.status === 'running')
            emit(state, { type: 'task_interrupted', taskId: task.taskId, error: 'restart' });
        });
        h.replay();
        dispatch();
        return;
      }
    }
    record(op, w);
    if (seed && w && group.members[w - 1]?.failure && !active.has(w)) {
      const stopped = running(w);
      if (stopped) h.finish(stopped);
    }
    dispatch();
  }

  let random = Math.imul(seed, 0x9e3779b1) >>> 0;
  try {
    dispatch();
    for (const [op, w] of prefix) step(op, w);
    for (let n = 0; seed && n < 48; n++) {
      const choices: [Input, number?][] = [['edit'], ['restart']];
      const { team, tickets } = membership(group);
      for (const m of team) {
        const w = id(m.name);
        if (!active.has(w) && running(w)) choices.push(['pull', w], ['pull', w], ['pull', w]);
        if (team.length > 1 || group.members.length < 4) choices.push(['fail', w]);
      }
      if (group.members.length < 4) for (const m of tickets) choices.push(['hire', id(m.name)]);
      for (const [w, grant] of active) {
        choices.push(['ok', w], ['back', w], ['back', w]);
        if ([...stale].some(([prev, old]) => !active.has(prev) && old.key === grant.key)) choices.push(['late', w]);
      }
      const parent = state.workQueue!.items[0]!;
      if (!parent.supersededBy && parent.status !== 'completed') {
        choices.push(['replace']);
        if (!parent.withdrawn && parent.status !== 'cancelled') choices.push(['cancel']);
      }
      random = (Math.imul(random, 1664525) + 1013904223) >>> 0;
      step(...choices[Math.floor(random / 2 ** 32 * choices.length)]!);
    }
    if (seed) {
      // Stop injecting faults, repair a cancelled prerequisite and supply
      // a worker if necessary. Keep the recurring stream under contention.
      const parent = state.workQueue!.items[0]!;
      if (!parent.supersededBy && (parent.withdrawn || parent.status === 'cancelled')) step('replace');
      const { team, tickets } = membership(group);
      if (!team.length) step('hire', id(tickets[0]!.name));
      const before = refill;
      const done = () => state.workQueue!.items[1]!.status === 'completed' && refill > before;
      for (let round = 0; round < 16 && !done(); round++) {
        for (const w of ids) {
          if (active.has(w)) step('ok', w);
          else if (running(w) && !group.members[w - 1]!.failure) step('pull', w);
        }
      }
      if (!done()) throw new Error('No recovery within 16 rounds: ' + JSON.stringify(snapshot(state)));
    }
    return steps;
  } catch (error) {
    throw new Error('Seed ' + seed + ' after ' + steps.map(s => s.op + s.w).join(' '), { cause: error });
  } finally {
    h.close();
  }
}

it('reserves a retry for a returning peer only after it actually polls, even if it got no work', () => {
  const restart = run(0, [
    ['pull', 1], ['pull', 2], ['restart'], ['pull', 1], ['pull', 2], ['back', 1],
    ['pull', 1], ['back', 1], ['pull', 1], ['pull', 2],
  ]);
  const successor = run(0, [
    ['pull', 1], ['back', 1], ['fail', 2], ['hire', 2], ['pull', 1], ['back', 1], ['pull', 1],
  ]);
  const late = run(0, [
    ['pull', 1], ['pull', 2], ['fail', 1], ['hire', 1], ['ok', 1], ['ok', 2], ['pull', 2], ['late', 2],
  ]);
  // The pump signals w3 while j1 is still available. Its poll is a real
  // response even though cancellation removes j1 before it gets there.
  const cancelled = run(0, [
    ['edit'], ['pull', 1], ['fail', 2], ['hire', 2], ['cancel'], ['pull', 3], ['back', 1], ['pull', 3],
  ]);
  const pulls = (steps: typeof restart) => steps.filter(s => s.op === 'pull').map(s => s.view.running[s.w - 1]);
  expect(pulls(restart)).toEqual([1, 3, 1, 0, 3, 0, 1]);
  expect(pulls(successor)).toEqual([1, 3, 1]);
  expect(pulls(cancelled)).toEqual([3, 0, 3]);
  expect(cancelled[5]!.view.responsive[2]).toBe(false);
  expect(cancelled[6]!.view.responsive[2]).toBe(true);
  expect(late.at(-1)!.view).toEqual(late.at(-2)!.view);
  expect(late.at(-1)!.view.running).toEqual([0, 1, 0, 0]);

  const dir = process.env.SWARM_TRACE_DIR;
  if (!dir) return;
  const layout = (process.env.SWARM_TRACE_LAYOUT ?? 'Split') as keyof typeof layouts;
  const capacity = Number(process.env.SWARM_TRACE_CAPACITY ?? 4);
  if (!Object.hasOwn(layouts, layout) || ![1, 2, 3, 4].includes(capacity)) throw new Error('Invalid trace layout or capacity');
  const traces = layout === 'Split' && capacity === 4 ? [
    { name: 'cold restart', steps: restart }, { name: 'successor', steps: successor },
    { name: 'late report', steps: late }, { name: 'wake before cancellation', steps: cancelled },
  ] : [{ name: 'first grant', steps: run(0, [['pull', 1]], layout, capacity) }];
  const first = Number(process.env.SWARM_TRACE_SEED ?? 1);
  const count = Number(process.env.SWARM_TRACE_RUNS ?? (process.env.SWARM_TRACE_SEED ? 1 : 128));
  if (!Number.isSafeInteger(first) || first < 1 || first > 0xffffffff || !Number.isSafeInteger(count) || count < 1 || count > 2048)
    throw new Error('Invalid SWARM_TRACE_SEED or SWARM_TRACE_RUNS');
  for (let i = first; i < first + count; i++) traces.push({ name: layout + '/' + capacity + ' seed ' + i, steps: run(i, [], layout, capacity) });
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, 'traces.json'), JSON.stringify(traces));
});
