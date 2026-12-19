import assert from 'node:assert/strict';
import { it } from 'vitest';
import { emit } from '../src/engine/kernel-store';
import { enqueueWork, mutateWork, recoverSwarmClaims } from '../src/engine/work-queue';
import { item, member, swarm } from './helpers/swarm';
import { harness } from './helpers/swarm-turns';

// Two producers refill their queues on completion. A third queue needs
// both locks. A fourth must wait for the current version of that job.
const faults = ['return', 'restart', 'fail', 'replace'] as const;
type Fault = typeof faults[number];
function compete(capacity: number, shared: boolean, apart: boolean, fault: Fault, order: string, priority: number, pinned: boolean) {
  const members = ['x', 'y', 'p', 'c'].map(queue => member(queue, { queue,
    ...(shared && (queue === 'x' || queue === 'p') ? { workspace: 'tree' } : {}) }));
  const groups = apart ? members.map(m => swarm(m.name, [m], { maxTurns: 60 })) : [swarm('s', members, { maxTurns: 60 })];
  const h = harness(groups, ['x', 'y'].map(q => item(q, { queue: q, resources: [q] })), capacity, 512);
  const { state } = h;
  const active = new Map<string, ReturnType<typeof h.claim>>();
  const jobs = state.workQueue!.items;
  const history: string[] = [];
  const add = (key: string, queue: string, resources: string[], extra = {}) =>
    h.tx(() => enqueueWork(state, { key, queue, title: key, resources, ...extra }, 1000));
  const dispatch = () => {
    h.pump();
    for (const task of h.queued()) h.start(task);
    const live = state.tasks.filter(t => t.status === 'running');
    assert(live.length <= capacity);
    assert(live.filter(t => t.workspaceId === 'tree').length <= 1);
  };
  const checkLocks = () => {
    const locks = jobs.filter(j => j.status === 'claimed').flatMap(j => j.resources);
    assert.equal(new Set(locks).size, locks.length);
  };
  let parent = 'pair', injected = false, refill = 0;
  try {
    dispatch();
    for (const task of state.tasks) active.set(task.taskId, h.claim(task));
    add(parent, 'p', ['x', 'y'], pinned ? { assignee: 'p' } : {});
    add('child', 'c', ['y'], { dependsOn: [parent] });
    const done = (key: string) => jobs.some(j => j.key === key && j.status === 'completed');
    for (let round = 0; round < 48 && !done('child'); round++) {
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
          } else {
            if (fault === 'return') {
              h.tx(() => mutateWork(state, t, t.attempts.at(-1)!.attemptId, 'release_claim',
                { claimId: grant.claimId, generation: grant.generation, operationId: 'return', reason: 'retry' }, 1000));
            } else {
              if (fault === 'replace') {
                add('replacement', 'p', ['x', 'y'], { supersedes: [parent] });
                parent = 'replacement';
              } else {
                const target = apart ? 'p' : 's';
                h.staff({ swarm: target, confirmFailure: { member: 'p', evidence: 'gone' } });
                h.staff({ swarm: target, add: ['r'], predecessor: 'p' });
              }
              dispatch();
              assert(jobs.find(j => j.key === key)?.status === 'claimed');
              assert.deepEqual(jobs.find(j => j.key === 'child')?.dependsOn, [parent]);
              assert.equal((h.complete(t, grant) as { revoked?: boolean }).revoked, true);
            }
            h.finish(t);
          }
        } else {
          h.complete(t, grant);
          if (name === 'x' || name === 'y') add(name + ++refill, name, [name], { priority });
        }
        checkLocks();
      }
    }
    assert(injected && done(parent) && done('child'), 'no progress within 48 fair rounds');
    assert.equal(jobs.filter(j => j.queue === 'p' && j.status === 'completed').length, 1);
  } catch (error) {
    throw new Error(JSON.stringify({ capacity, shared, apart, fault, order, priority, pinned, history }), { cause: error });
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
  for (const shared of [false, true]) for (const apart of [false, true]) {
    for (const order of orders) for (const priority of extended ? [0, 1] : [1])
      for (const pinned of extended ? [false, true] : [false]) compete(capacity, shared, apart, fault, order, priority, pinned);
  }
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
