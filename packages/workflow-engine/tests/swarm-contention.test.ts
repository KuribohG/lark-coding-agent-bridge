import assert from 'node:assert/strict';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { afterAll, it } from 'vitest';
import type { WorkflowView } from '../src/engine/types';
import { emit } from '../src/engine/kernel-store';
import { enqueueWork, mutateWork, recoverSwarmClaims } from '../src/engine/work-queue';
import { item, member, swarm } from './helpers/swarm';
import { harness } from './helpers/swarm-turns';

// Two producers refill their queues on completion. A third queue needs
// both locks. A fourth must wait for the current version of that job.
const faults = ['return', 'restart', 'fail', 'replace'] as const;
type Fault = typeof faults[number];

// Observe committed state independently of the grants the driver expects.
const dir = process.env.SWARM_TRACE_DIR;
type Step = { op: string; w: string; view: ReturnType<typeof snapshot> };
const traces: { name: string; capacity: number; shared: string[]; urgent: string[]; steps: Step[] }[] = [];
afterAll(() => {
  if (dir) writeFileSync(join(dir, 'traces.json'), JSON.stringify(traces));
});
function snapshot(state: WorkflowView) {
  const { items, claims, owed } = state.workQueue!;
  const members = state.swarms!.flatMap(s => s.members);
  const names = ['x', 'y', 'p', 'c', 'r'];
  const live = state.tasks.filter(t => t.status === 'running');
  const task = (w: string) => live.find(t => t.agentId === state.agents!.find(a => a.key === w)?.agentId);
  const held = claims.filter(c => c.status === 'active').map(c => {
    const w = state.agents!.find(a => a.agentId === c.agentId)!.key;
    const item = items.find(i => i.id === c.itemId)!;
    assert.equal(item.queue, w === 'r' ? 'p' : w);
    assert.equal(task(w)?.taskId, c.taskId);
    return { w, revoked: Boolean(c.frozen || item.supersededBy) };
  });
  const turns = names.filter(task);
  assert.equal(turns.length, live.length);
  assert.equal(new Set(held.map(c => c.w)).size, held.length);
  return {
    line: items.map((job, i) => ({ job, pos: job.position ?? i })).filter(({ job }) => job.status === 'pending')
      .sort((a, b) => a.pos - b.pos).map(({ job }) => job.queue),
    turns, used: turns.filter(w => task(w)!.tookWork), held: names.filter(w => held.some(c => c.w === w)),
    done: ['p', 'c'].filter(q => items.some(i => i.queue === q && i.status === 'completed')),
    owed: Boolean(owed), revoked: held.some(c => c.revoked),
    failed: Boolean(members.find(m => m.name === 'p')!.failure),
    hired: members.some(m => m.name === 'r' && m.predecessor === 'p' && m.queue === 'p'),
    parent: items.find(i => i.key === 'child')!.dependsOn![0],
  };
}

function compete(capacity: number, shared: string, apart: boolean, fault: Fault, order: string, urgent: string, pinned: boolean,
  lateHire = false) {
  const members = ['x', 'y', 'p', 'c'].map(queue => member(queue, { queue,
    ...(shared.includes(queue) ? { workspace: 'tree' } : {}) }));
  const groups = apart ? members.map(m => swarm(m.name, [m], { maxTurns: 60 })) : [swarm('s', members, { maxTurns: 60 })];
  const h = harness(groups, ['x', 'y'].map(q => item(q, { queue: q, resources: [q] })), capacity, 512);
  const { state } = h;
  const active = new Map<string, ReturnType<typeof h.claim>>();
  const jobs = state.workQueue!.items;
  const history: string[] = [];
  const steps: Step[] = [];
  const record = (op: string, w = '') => {
    if (dir) steps.push({ op, w, view: snapshot(state) });
  };
  const add = (key: string, queue: string, resources: string[], extra = {}) =>
    h.tx(() => enqueueWork(state, { key, queue, title: key, resources, ...extra }, 1000));
  const dispatch = () => {
    h.pump();
    for (const task of h.queued()) {
      h.start(task);
      if (steps.length) record('wake', state.agents!.find(a => a.agentId === task.agentId)!.key);
    }
    const live = state.tasks.filter(t => t.status === 'running');
    assert(live.length <= capacity);
    assert(live.filter(t => t.workspaceId === 'tree').length <= 1);
  };
  const checkLocks = () => {
    const locks = jobs.filter(j => j.status === 'claimed').flatMap(j => j.resources);
    assert.equal(new Set(locks).size, locks.length);
  };
  const target = apart ? 'p' : 's';
  const hire = () => {
    h.staff({ swarm: target, add: ['r'], predecessor: 'p' });
    record('hire');
  };
  let parent = 'pair', injected = false, refill = 0;
  try {
    dispatch();
    for (const task of state.tasks) active.set(task.taskId, h.claim(task));
    add(parent, 'p', ['x', 'y'], pinned ? { assignee: 'p' } : {});
    add('child', 'c', ['y'], { dependsOn: [parent] });
    record('start');
    const done = (key: string) => jobs.some(j => j.key === key && j.status === 'completed');
    const resumed = new Set<string>();
    for (let round = 0; round < 48 && resumed.size < 2; round++) {
      for (const name of order + 'r') {
        dispatch();
        const agent = state.agents?.find(a => a.key === name);
        const t = agent && state.tasks.find(t => t.agentId === agent.agentId && t.status === 'running');
        if (!t) continue;
        const grant = active.get(t.taskId);
        if (!grant) {
          const got = h.take(t);
          history.push(name + ':' + (got?.item.key ?? '-'));
          if (!got) h.finish(t);
          else {
            if (got.item.key === 'child') assert(done(parent), 'premature child');
            active.set(t.taskId, got);
          }
          record('poll', name);
          checkLocks();
          continue;
        }
        const key = grant.item.key;
        active.delete(t.taskId);
        history.push(name + '+' + key);
        if (key === parent && !injected) {
          injected = true;
          if (fault === 'restart') {
            h.tx(() => {
              recoverSwarmClaims(state, 1000, new Set());
              emit(state, { type: 'workflow_interrupted' });
              for (const task of state.tasks) if (task.status === 'running')
                emit(state, { type: 'task_interrupted', taskId: task.taskId, error: 'restart' });
            });
            active.clear();
            h.replay();
            record('restart');
          } else {
            if (fault === 'return') {
              h.tx(() => mutateWork(state, t, t.attempts.at(-1)!.attemptId, 'release_claim',
                { claimId: grant.claimId, generation: grant.generation, operationId: 'return', reason: 'retry' }, 1000));
            } else {
              if (fault === 'replace') {
                add('replacement', 'p', ['x', 'y'], { supersedes: [parent] });
                parent = 'replacement';
                record('replace');
              } else {
                h.staff({ swarm: target, confirmFailure: { member: 'p', evidence: 'gone' } });
                record('failed');
                if (!lateHire) hire();
              }
              dispatch();
              assert(jobs.find(j => j.key === key)?.status === 'claimed');
              assert.deepEqual(jobs.find(j => j.key === 'child')?.dependsOn, [parent]);
              assert.equal((h.complete(t, grant) as { revoked?: boolean }).revoked, true);
            }
            h.finish(t);
            record(fault === 'return' ? 'return' : 'stop');
            if (fault === 'fail' && lateHire) hire();
          }
        } else {
          h.complete(t, grant);
          if (name === 'x' || name === 'y') {
            if (done('child')) resumed.add(name);
            add(name + ++refill, name, [name], { priority: urgent.includes(name) ? 1 : 0 });
          }
          record('ok', name);
        }
        checkLocks();
      }
    }
    if (dir) traces.push({ name: [capacity, shared, apart, fault, order, urgent, pinned, lateHire].join('/'),
      capacity, shared: [...shared], urgent: [...urgent], steps });
    assert(injected && done(parent) && done('child') && resumed.size === 2, 'no progress within 48 fair rounds');
    assert.equal(jobs.filter(j => j.queue === 'p' && j.status === 'completed').length, 1);
  } catch (error) {
    throw new Error(JSON.stringify({ capacity, shared, apart, fault, order, urgent, pinned, lateHire, history }), { cause: error });
  } finally {
    h.close();
  }
}

function permutations(names: string): string[] {
  if (!names) return [''];
  return [...names].flatMap(name => permutations(names.replace(name, '')).map(rest => name + rest));
}

const extended = process.env.SWARM_EXPLORE_EXTENDED === '1';
const orders = extended ? permutations('xypc') : ['xypc'];
const capacities = extended ? [1, 2, 3, 4] : [1, 2, 3];
for (const fault of faults) it.each(capacities)('recovers under shared locks after ' + fault + ' with capacity %i', capacity => {
  for (const shared of ['', 'xp']) for (const apart of [false, true]) {
    for (const order of orders) for (const urgent of extended ? ['', 'xy'] : ['xy'])
      for (const pinned of extended ? [false, true] : [false]) compete(capacity, shared, apart, fault, order, urgent, pinned);
  }
}, 60_000);

// Cover every initial setting in CrossQueue, including a shared worktree
// between x and c, which have no lock in common. Fill the vacancy after exit.
it.each([1, 2, 3, 4])('replenishes both streams after delayed staffing with capacity %i', capacity => {
  for (const shared of ['', 'xp', 'yp', 'xc']) for (const urgent of ['', 'x', 'y', 'xy'])
    compete(capacity, shared, true, 'fail', 'ycpx', urgent, false, true);
}, 60_000);

it('keeps an assigned job protected when another consumer holds its workspace', () => {
  const h = harness([swarm('s', [
    member('x', { queue: 'x', workspace: 'tree' }),
    member('y', { queue: 'y' }),
    member('p', { queue: 'p', workspace: 'tree' }),
  ])], ['x', 'y'].map(queue => item(queue, { queue, resources: [queue] })), 2);
  try {
    h.pump();
    const [x, y] = h.queued();
    for (const task of [x!, y!]) {
      h.start(task);
      h.complete(task, h.claim(task));
    }
    h.tx(() => {
      enqueueWork(h.state, { key: 'pair', title: 'pair', queue: 'p', assignee: 'p', resources: ['x', 'y'] }, 1000);
      for (const queue of ['x', 'y']) enqueueWork(h.state, {
        key: queue + '1', title: queue, queue, resources: [queue], priority: 1,
      }, 1000);
    });
    const bypass = h.claim(x!);
    assert.equal(bypass.item.key, 'x1');
    assert(h.state.workQueue!.owed);
    assert.equal(h.take(y!), null);
    assert(h.state.workQueue!.owed);
    h.complete(x!, bypass);
    h.finish(x!);
    h.pump();
    const next = h.queued()[0]!;
    h.start(next);
    assert.equal(h.claim(next).item.key, 'pair');
  } finally {
    h.close();
  }
});
