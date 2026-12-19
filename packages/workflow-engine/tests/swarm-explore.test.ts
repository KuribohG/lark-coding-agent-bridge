import { strict as assert } from 'node:assert';
import { describe, it } from 'vitest';
import { sendMessage } from '../src/engine/durable-agents';
import { emit } from '../src/engine/kernel-store';
import { rejoinSwarm } from '../src/engine/swarm-lifecycle';
import { closeWorkQueue, enqueueWork, recoverSwarmClaims, mutateWork, releaseWorkClaims } from '../src/engine/work-queue';
import { item, member, swarm } from './helpers/swarm';
import { harness } from './helpers/swarm-turns';

type Machine = ReturnType<typeof harness>;
type Grant = ReturnType<Machine['claim']>;
type Step = { who: string; action: 'take' | 'complete' | 'fail' | 'release' | 'crash' | 'ignore' | 'restart' };
const layouts = ['parallel', 'resource', 'dependency', 'shared', 'specialists', 'split specialists', 'serial specialists'] as const;
type Layout = typeof layouts[number];

function run(layout: Layout, path: Step[]): Step[] {
  const specialists = layout.endsWith('specialists');
  const capacity = layout === 'serial specialists' ? 1 : 2;
  const workers = ['a', 'b'].map(name => member(name, { queue: 'q' }));
  const groups = layout === 'shared' || layout === 'split specialists' ? workers.map(m => swarm(m.name, [m], { maxTurns: 16 }))
    : [swarm('s', workers, { maxTurns: 16 })];
  const jobs = [
    item('x', { queue: 'q', resources: ['r'] }),
    item('y', { queue: 'q', resources: [layout === 'resource' ? 'r' : 's'], dependsOn: layout === 'dependency' ? ['x'] : [] }),
  ];
  const h = harness(groups, structuredClone(jobs), capacity);
  const { state } = h;
  const owners = new Map<string, Grant>();
  const done = new Set<string>();
  const generations = new Map<string, number>();
  let faultUsed = false;
  let restarted = false;
  const actors = () => state.tasks.filter(t => t.status === 'running' || t.status === 'queued').map(task =>
    ({ task, who: state.agents!.find(a => a.agentId === task.agentId)!.key }));
  // The ledger only sees grants and replies. It never asks the scheduler who should win.
  const examine = () => {
    const active = actors();
    assert(active.length <= capacity && active.length === new Set(active.map(t => t.who)).size);
    const { calls, maxCalls } = state.script!;
    assert(calls.length <= maxCalls && calls.length === new Set(calls.map(c => c.taskId)).size);
    const claims = state.workQueue!.claims.filter(c => c.status === 'active');
    assert.equal(claims.length, owners.size);
    const held = new Set<string>();
    assert.equal(state.workQueue!.items.length, jobs.length);
    for (const job of jobs) {
      const actual = state.workQueue!.items.find(i => i.key === job.key)!;
      const owner = [...owners].find(([, grant]) => grant.item.key === job.key);
      assert.equal(actual.status, owner ? 'claimed' : done.has(job.key) ? 'completed' : 'pending');
      assert.equal(actual.generation, generations.get(job.key) ?? 0);
      if (!owner) continue;
      const [who, grant] = owner;
      const claim = claims.find(c => c.id === grant.claimId)!;
      const task = state.tasks.find(t => t.taskId === claim.taskId)!;
      assert.equal(state.agents!.find(a => a.agentId === task.agentId)!.key, who);
      assert.equal(actual.claimId, grant.claimId);
      assert.equal(claim.itemId, actual.id);
      assert.equal(claim.agentId, task.agentId);
      assert.equal(state.swarms!.flatMap(g => g.members).find(m => m.name === who)!.taskId, task.taskId);
      assert.equal(claim.heldUntil, undefined);
      assert.equal(task.status, 'running');
      assert.equal(claim.attemptId, task.attempts.at(-1)!.attemptId);
      assert.equal(claim.generation, actual.generation);
      assert(job.dependsOn?.every(key => done.has(key)) ?? true);
      for (const resource of job.resources) {
        assert(!held.has(resource));
        held.add(resource);
      }
    }
    for (const group of state.swarms!) {
      assert.notEqual(group.stop, 'failed', group.reason);
      if (group.status === 'done') assert.equal(done.size, jobs.length, 'premature completion');
    }
  };
  try {
    return h.tx(() => {
      closeWorkQueue(state, 1000, 'q');
      h.pump();
      // A decision includes starting a queued worker or ending a finished
      // turn. The pump runs after every decision, including empty claims.
      for (const [index, { who, action }] of path.entries()) {
        if (action === 'restart') {
          restarted = true;
          faultUsed = true;
          recoverSwarmClaims(state, 1000, new Set());
          owners.clear();
          emit(state, { type: 'workflow_interrupted' });
          for (const { task } of actors()) emit(state, { type: 'task_interrupted', taskId: task.taskId, error: 'restart' });
          emit(state, { type: 'script_replayed', runId: 'again', counted: false });
          emit(state, { type: 'script_started' });
          for (const group of state.swarms!) rejoinSwarm(state, group);
          h.pump();
          continue;
        }
        const { task } = actors().find(t => t.who === who)!;
        if (task.status === 'queued') {
          h.start(task);
        }
        if (action === 'ignore') {
          h.finish(task);
          faultUsed = true;
        } else if (action === 'take') {
          const grant = h.take(task);
          if (grant) {
            const key = grant.item.key;
            assert(!done.has(key) && ![...owners.values()].some(g => g.item.key === key));
            assert.equal(grant.generation, (generations.get(key) ?? 0) + 1);
            generations.set(key, grant.generation);
            owners.set(who, grant);
          } else h.finish(task);
        } else {
          const grant = owners.get(who)!;
          const attempt = task.attempts.at(-1)!.attemptId;
          if (action === 'complete') {
            h.complete(task, grant);
            done.add(grant.item.key);
          } else {
            faultUsed = true;
            if (action === 'crash') releaseWorkClaims(state, 1000, 'crash', task.taskId, attempt, true);
            else mutateWork(state, task, attempt, action === 'fail' ? 'fail_work' : 'release_claim', {
              operationId: 'fault' + index, claimId: grant.claimId, generation: grant.generation,
              ...(action === 'fail' ? { error: 'cannot do this job' } : { reason: 'transient' }),
            }, 1000);
          }
          owners.delete(who);
          h.finish(task, action === 'crash');
        }
        h.pump();
      }
      examine();
      const choices: Step[] = [];
      for (const { who } of actors()) {
        const grant = owners.get(who);
        if (specialists) {
          // Skills never change, even after repeated failures or restart.
          const accepts = grant?.item.key === (who === 'a' ? 'y' : 'x');
          choices.push({ who, action: !grant ? 'take' : accepts ? 'complete' : 'fail' });
          continue;
        }
        choices.push({ who, action: grant ? 'complete' : 'take' });
        if (!faultUsed) {
          if (grant) choices.push({ who, action: 'fail' }, { who, action: 'crash' }, { who, action: 'release' });
          else choices.push({ who, action: 'ignore' });
        }
      }
      if (owners.size && !restarted && (specialists || !faultUsed)) choices.push({ who: 'host', action: 'restart' });
      if (!choices.length) {
        assert.equal(done.size, jobs.length, 'no runnable worker with work left');
        assert(state.swarms!.every(g => g.stop === 'quiet'), 'did not settle');
      }
      return choices;
    });
  } finally { h.close(); }
}

// Replay each prefix on a fresh store in breadth-first order. Do not merge histories
// by their visible queue state. Attempt exclusions and wake receipts also affect the next turn.
function explore(layout: Layout) {
  const frontier: Step[][] = [[]];
  const covered = new Set<Step['action']>();
  let terminal = 0;
  for (const path of frontier) {
    if (path.length) covered.add(path.at(-1)!.action);
    try {
      const choices = run(layout, path);
      if (!choices.length) terminal++;
      else {
        // Losing both in-flight executions can add two pulls and another
        // full rotation through the two specialists.
        assert(path.length < (path.some(step => step.action === 'restart') ? 16 : 10), 'work still unfinished at the step bound');
        for (const step of choices) frontier.push([...path, step]);
      }
    } catch (error) {
      const trace = path.map(s => s.who + '.' + s.action).join(' → ');
      throw new Error(layout + ' after ' + trace + ': ' + String(error), { cause: error });
    }
  }
  assert(terminal > 0);
  const faults = layout.endsWith('specialists') ? ['fail', 'restart'] : ['fail', 'release', 'crash', 'ignore', 'restart'];
  assert.deepEqual([...covered].sort(), ['take', 'complete', ...faults].sort());
  if (process.env.SWARM_EXPLORE_REPORT === '1') console.log({ layout, prefixes: frontier.length, terminal });
}

const modes = ['fail', 'alternate', 'checkpoint', 'release', 'abandon', 'priority'] as const;
type Mode = typeof modes[number];

// All workers request work before any replies arrive. Replies can trigger
// dispatch immediately, and the order of the next requests can change.
function waves(orders: string[], capable: string, capacity: number, mode: Mode = 'fail', budget = 30) {
  const names = [...'abc'].slice(0, capable.length);
  const jobs = [...'xyz'].slice(0, capable.length);
  const h = harness([swarm('s', names.map(name => member(name, { queue: 'q' })), { maxTurns: budget })],
    jobs.map((key, index) => item(key, { queue: 'q', ...(mode === 'priority'
      ? { priority: index, resources: index < 2 ? ['shared'] : [] } : {}) })), capacity, budget);
  const { state } = h;
  const trace: string[] = [];
  const saved = new Map<string, number>();
  try {
    return h.tx(() => {
      closeWorkQueue(state, 1000, 'q');
      h.pump();
      for (let i = 0; i < budget && h.queued().length; i++) {
        const order = orders[i % orders.length]!;
        const active = h.queued().map(task => {
          h.start(task);
          const who = state.agents!.find(a => a.agentId === task.agentId)!.key;
          return { task, who };
        }).sort((a, b) => order.indexOf(a.who) - order.indexOf(b.who));
        const taken = active.map(a => ({ ...a, grant: h.take(a.task) }));
        for (const { task, who, grant } of taken.reverse()) {
          if (grant) {
            const key = grant.item.key;
            const attempt = task.attempts.at(-1)!.attemptId;
            const ref = { claimId: grant.claimId, generation: grant.generation };
            trace.push(who + key);
            if (mode === 'checkpoint') {
              const { progress } = grant.item;
              assert.equal(progress.version, saved.get(key) ?? 0);
              if (progress.version) assert.deepEqual(progress.state, { step: progress.version });
            }
            if (who === capable[jobs.indexOf(key)]) h.complete(task, grant);
            else if (mode === 'abandon') releaseWorkClaims(state, 1000, 'turn ended', task.taskId, attempt);
            else if (mode === 'fail' || mode === 'priority' || mode === 'alternate' && grant.generation % 2) {
              mutateWork(state, task, attempt, 'fail_work', { ...ref, operationId: 'failed', error: 'wrong worker' }, 1000);
            } else {
              if (mode === 'checkpoint') {
                const version = saved.get(key) ?? 0;
                mutateWork(state, task, attempt, 'checkpoint_work', {
                  ...ref, operationId: 'save', expectedProgressVersion: version, state: { step: version + 1 },
                }, 1000);
                saved.set(key, version + 1);
              }
              mutateWork(state, task, attempt, 'release_claim', { ...ref, operationId: 'back', reason: 'handover' }, 1000);
            }
          }
          h.finish(task);
          h.pump();
        }
      }
      return { trace, stop: state.swarms![0]!.stop, calls: state.script!.calls.length,
        items: state.workQueue!.items.map(j => j.status), completedBy: state.workQueue!.items.map(j => j.doneBy).join(''),
        active: state.workQueue!.claims.some(c => c.status === 'active'), failure: state.swarms![0]!.failure };
    });
  } finally { h.close(); }
}

describe('bounded exploration of scheduler interleavings', () => {
  it.each(layouts)('drains %s', layout => explore(layout), 30_000);

  it('swaps the two jobs even when both workers return in the opposite order', () => {
    const result = waves(['ab'], 'ba', 2, 'fail', 32);
    assert.equal(result.completedBy, 'ba', result.trace.join(' '));
    assert.equal(result.stop, 'quiet');
    assert.equal(result.calls, 4);
  });

  it.each([
    ['checkpoint', 'aab', 1], ['alternate', 'bcc', 3],
  ] as const)('keeps rotating after %s returns', (mode, capable, capacity) => {
    const result = waves(['abc'], capable, capacity, mode);
    assert.equal(result.completedBy, capable, result.trace.join(' '));
    assert.equal(result.stop, 'quiet');
  });

  const matrix = process.env.SWARM_EXPLORE_EXTENDED === '1' ? modes : ['fail'] as const;
  it.each(matrix.flatMap(mode => [1, 2, 3].map(capacity => ({ mode, capacity }))))(
    'reaches the capable worker for every job with capacity $capacity ($mode)', ({ mode, capacity }) => {
      const orders = ['abc', 'bca', 'cab', 'acb', 'bac', 'cba'];
      // Each job has exactly one capable worker. One worker can be the only
      // possible owner of several jobs. The scheduler never sees this mapping.
      const workers = ['a', 'b', 'c'];
      const mappings = workers.flatMap(x => workers.flatMap(y => workers.map(z => x + y + z)));
      let scenarios = 0, maxCalls = 0;
      for (const first of orders) for (const second of orders) for (const capable of mappings) {
        const result = waves([first, second], capable, capacity, mode);
        const trace = [first, second, capable, ...result.trace].join(' ');
        assert.equal(result.completedBy, capable, trace);
        assert.equal(result.stop, 'quiet', trace);
        assert(!result.active, trace);
        maxCalls = Math.max(maxCalls, result.calls);
        scenarios++;
      }
      assert.equal(scenarios, 972);
      if (process.env.SWARM_EXPLORE_REPORT === '1') console.log({ mode, capacity, scenarios, maxCalls });
    }, 60_000);

  it('keeps every item pending when nobody can do the work', () => {
    const result = waves(['abc', 'bca'], '---', 3);
    assert.equal(result.failure, 'budget');
    assert.equal(result.active, false);
    assert.deepEqual(result.items, ['pending', 'pending', 'pending']);
    for (const job of 'xyz') assert(result.trace.some(grant => grant.endsWith(job)));
  });
});

it.each(['idle', 'holding work'])('preserves the retry turn of a worker handling mail while %s', status => {
  const h = harness([swarm('s', ['a', 'b'].map(name => member(name, { queue: 'q' })))],
    ['x', 'y'].map(key => item(key, { queue: 'q' })), 2);
  try {
    h.pump();
    const [a, b] = h.queued();
    h.start(a!);
    h.start(b!);
    h.complete(a!, h.claim(a!));
    const grant = h.claim(b!);
    h.finish(a!);
    h.tx(() => sendMessage(h.state, 'a', 'notice', 1000));
    h.pump();
    const mail = h.queued()[0]!;
    assert(mail.consumerMessageTurn);
    h.start(mail);
    if (status === 'holding work') h.tx(() => enqueueWork(h.state, { key: 'z', title: 'z', queue: 'q' }, 1000));
    const extra = status === 'holding work' ? h.claim(mail) : undefined;
    h.tx(() => mutateWork(h.state, b!, b!.attempts.at(-1)!.attemptId, 'release_claim', {
      operationId: 'back', claimId: grant.claimId, generation: grant.generation, reason: 'retry',
    }, 1000));
    assert.equal(h.take(b!), null);
    if (extra) h.complete(mail, extra);
    assert.equal(h.claim(mail).item.key, grant.item.key);
  } finally {
    h.close();
  }
});

it.each(['mail', 'other job'])('can retry a handoff after an ignored pickup and a turn for %s', reason => {
  const h = harness([swarm('s', ['a', 'b'].map(name => member(name, { queue: 'q' })))], [item('x', { queue: 'q' })], 2);
  h.pump();
  const first = h.queued()[0]!;
  h.start(first);
  const grant = h.claim(first);
  h.tx(() => mutateWork(h.state, first, first.attempts[0]!.attemptId, 'fail_work', {
    operationId: 'fail', claimId: grant.claimId, generation: grant.generation, error: 'transient',
  }, 1000));
  h.finish(first);
  if (reason === 'other job') h.tx(() => enqueueWork(h.state, { key: 'y', title: 'y', queue: 'q' }, 1000));
  h.pump();
  const peer = h.queued().find(t => t.agentId !== first.agentId)!;
  if (reason === 'mail') h.tx(() => sendMessage(h.state, 'a', 'notice', 1000));
  h.pump();
  const other = h.queued().find(t => t.agentId === first.agentId)!;
  assert.equal(Boolean(other.consumerMessageTurn), reason === 'mail');
  h.start(other);
  h.finish(other);
  h.start(peer);
  h.finish(peer);
  h.tx(() => closeWorkQueue(h.state, 1000, 'q'));
  h.pump();
  const retry = h.queued().find(t => t.agentId === first.agentId);
  assert(retry, h.state.swarms![0]!.reason);
  h.start(retry);
  const returned = h.claim(retry);
  assert.equal(returned.item.key, 'x');
  h.complete(retry, returned);
  if (reason === 'other job') h.complete(retry, h.claim(retry));
  h.finish(retry);
  h.pump();
  assert.equal(h.state.swarms![0]!.stop, 'quiet');
});

it.each(['ready', 'preparing', 'out of calls'])('protects a returned job after one urgent grant when the peer is %s', status => {
  const h = harness([swarm('s', [member('giver', { queue: 'q' }), member('peer', { queue: 'q', workspace: 'tree' })])],
    [item('old', { queue: 'q', assignee: 'giver', priority: -100 })], 1);
  const { state } = h;
  h.pump();
  let task = h.queued()[0]!;
  h.start(task);
  const { claimId, generation } = h.claim(task);
  const attempt = task.attempts.at(-1)!.attemptId;
  h.tx(() => {
    mutateWork(state, task, attempt, 'checkpoint_work', { claimId, generation, operationId: 'save',
      expectedProgressVersion: 0, state: { step: 1 } }, 1000);
    mutateWork(state, task, attempt, 'release_claim', { claimId, generation, operationId: 'back', reason: 'partial' }, 1000);
  });
  h.replay(task);
  h.pump();
  task = h.queued()[0]!;
  h.start(task);
  h.pump();
  assert.equal(h.take(task), null);
  assert(!state.todos?.open.some(t => t.kind === 'spin'));
  assert.equal(state.workQueue!.items[0]!.failures ?? 0, 0);
  h.finish(task);

  // The second urgent arrival must yield even across a replay.
  for (let i = 0; i <= 1; i++) {
    h.tx(() => enqueueWork(state, { key: 'fresh' + i, title: 'Fresh', priority: 100, queue: 'q', assignee: 'giver' }, 1000));
    h.pump(status === 'preparing' ? ['tree'] : [], status === 'out of calls' && i > 0 ? 0 : Infinity);
    if (!i) {
      task = h.queued()[0]!;
      h.start(task);
    }
    if (i < 1) {
      const fresh = h.claim(task);
      assert.equal(fresh.item.key, 'fresh' + i);
      h.complete(task, fresh);
    }
  }
  if (status === 'ready') {
    assert.equal(h.take(task), null);
    h.finish(task);
    assert.equal(h.pump().turns.at(-1), 'peer');
    task = h.queued()[0]!;
    h.start(task);
  }
  const grant = h.claim(task);
  assert.equal(grant.item.key, 'old');
  assert.deepEqual(grant.item.progress.state, { step: 1 });
  h.complete(task, grant);
  assert.equal(state.workQueue!.items[0]!.doneBy, status === 'ready' ? 'peer' : 'giver');
});
