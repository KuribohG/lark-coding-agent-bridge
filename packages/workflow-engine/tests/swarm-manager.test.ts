import { describe, expect, it } from 'vitest';
import { emit } from '../src/engine/kernel-store';
import { swarmSummary } from '../src/engine/swarm';
import { membership } from '../src/engine/swarm-membership';
import { staffSwarm } from '../src/engine/swarm-staffing';
import { enqueueWork, mutateWork, recoverSwarmClaims, releaseWorkClaims, updateWork } from '../src/engine/work-queue';
import { item, member, swarm } from './helpers/swarm';
import { harness } from './helpers/swarm-turns';

const worker = (name: string) => member(name, { queue: 'q', capabilities: ['index'] });
const confirm = (member: string) => ({ confirmFailure: { member, evidence: 'host decommissioned' } });
const job = (name: string) => item(name, { queue: 'q', resources: ['tree'] });

describe('swarm manager', () => {
  it('checks the current turn and attempt before issuing a new grant', () => {
    const h = harness([swarm('s', [worker('a')])], [job('x')]);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    expect(() => h.tx(() => mutateWork(h.state, task, 'previous', 'claim_work',
      { operationId: 'old' }, 1000))).toThrow(/stale/i);
    expect(h.state.workQueue!.claims).toHaveLength(0);
    h.complete(task, h.claim(task));
    h.finish(task);
    h.tx(() => enqueueWork(h.state, { key: 'next', title: 'next', queue: 'q' }, 1000));
    expect(() => h.take(task)).toThrow(/stale/i);
    h.pump();
    const next = h.queued()[0]!;
    h.start(next);
    expect(() => h.take(task)).toThrow(/stale/i);
    expect(h.claim(next)).toMatchObject({ generation: 1, item: { key: 'next' } });
  });

  it('lets the successor claim an unconsumed offer while the failed process is stopping', () => {
    const h = harness([swarm('s', [worker('a')])], [job('x')], 2);
    h.pump();
    const old = h.queued()[0]!;
    h.start(old);
    h.staff(confirm('a'));
    h.tx(() => emit(h.state, { type: 'task_cancelled', taskId: old.taskId, pending: true }));
    h.staff({ add: ['b'], predecessor: 'a' });
    h.pump();
    expect(h.queued()).toHaveLength(1);
    const successor = h.queued()[0]!;
    h.start(successor);
    expect(h.claim(successor)).toMatchObject({ generation: 1, item: { key: 'x' } });
    expect(old.status).toBe('cancelling');
    expect(() => h.take(old)).toThrow(/stopped/i);
  });

  it('fills a vacancy before the old worker stops, then rejects its replay against the successor', () => {
    const h = harness([swarm('s', [worker('a')])], [job('x'), job('y')], 2);
    const group = h.state.swarms![0]!;
    h.pump();
    const old = h.queued()[0]!;
    h.start(old);
    const grant = h.claim(old);
    h.staff(confirm('a'));
    const failure = group.members[0]!.failure;
    expect(failure).toMatchObject({ member: 'a', job: 'x', needsStaff: true });
    expect(swarmSummary(h.state, group)).toMatchObject({ tickets: ['a'], needsStaff: true });
    expect(h.state.workQueue!.claims[0]).toMatchObject({ status: 'active', frozen: true });
    expect(() => h.take(old)).toThrow(/stopped/i);
    expect(() => h.tx(() => mutateWork(h.state, old, old.attempts[0]!.attemptId, 'checkpoint_work',
      { operationId: 'stale', claimId: grant.claimId, generation: 1, expectedProgressVersion: 0, state: 'bad' }, 1000))).toThrow(/stale/);
    h.staff(confirm('a'));
    h.staff({ add: ['b'], predecessor: 'a' });
    const revision = h.state.workQueue!.teamRevisions!.q;
    h.staff(confirm('a'));
    expect(h.state.workQueue!.teamRevisions!.q).toBe(revision);
    expect(membership(group)).toMatchObject({ team: [{ name: 'b' }], tickets: [], needsStaff: false });
    expect(() => h.staff({ add: ['c'], predecessor: 'a' })).toThrow(/vacancy/);
    expect(() => h.staff({ revive: ['a'] })).toThrow(/permanently/);
    expect(() => h.staff({ replace: ['a'] })).toThrow(/permanently/);
    h.pump();
    expect(h.queued()).toHaveLength(0);
    h.tx(() => enqueueWork(h.state, { key: 'z', title: 'independent', queue: 'q' }, 1000));
    h.pump();
    const successor = h.queued()[0]!;
    h.start(successor);
    const spare = h.claim(successor);
    expect(spare.item.key).toBe('z');
    h.complete(successor, spare);
    expect(h.take(successor)).toBeNull();
    expect(h.complete(old, grant)).toMatchObject({ revoked: true, status: 'pending' });
    h.finish(old);
    const y = h.claim(successor);
    expect(y.item.key).toBe('y');
    h.complete(successor, y);
    const next = h.claim(successor);
    expect(next).toMatchObject({ item: { key: 'x' }, generation: 2 });
    expect(() => h.complete(old, grant)).toThrow(/stale/);
    expect(h.state.workQueue!.items[0]).toMatchObject({ claimId: next.claimId, status: 'claimed' });
    h.complete(successor, next);
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', doneBy: 'b' });
    expect(group.members[0]!.failure).toEqual(failure);
  });

  it('distinguishes temporary absence, failure confirmation and a capability gap across replay', () => {
    const h = harness([swarm('s', [worker('a'), member('b', { queue: 'q' })])]);
    const group = h.state.swarms![0]!;
    h.tx(() => enqueueWork(h.state, { key: 'x', title: 'index', queue: 'q', requiresCapability: 'index', dependsOn: [] }, 1000));
    h.staff({ retire: ['a'] });
    expect(membership(group).tickets).toHaveLength(0);
    h.staff(confirm('a'));
    expect(group.members[0]!.failure).toMatchObject({ job: null, needsStaff: false });
    h.pump();
    const first = h.state.workQueue!.items[0]!.gap!;
    expect(first.team).toEqual(['b']);
    expect(h.state.todos!.open.filter(t => t.kind === 'capability')).toHaveLength(1);
    h.replay(h.queued()[0]);
    h.pump();
    expect(h.state.workQueue!.items[0]!.gap).toBe(first);
    expect(membership(group).tickets.map(m => m.name)).toEqual(['a']);
    h.staff({ add: ['c'], predecessor: 'a', capabilities: [] });
    h.pump();
    expect(h.state.workQueue!.items[0]!.gap).toEqual({ revision: first.revision + 1, team: ['b', 'c'] });
    h.staff(confirm('c'));
    h.staff({ add: ['d'], predecessor: 'c', capabilities: ['index'] });
    h.pump();
    expect(h.state.todos!.open.filter(t => t.kind === 'capability')).toHaveLength(0);
    expect(membership(group).tickets).toHaveLength(0);
  });

  it('keeps committed success and requires a main-agent decision with evidence', () => {
    const h = harness([swarm('s', [worker('a'), member('other')], { lead: 'other' })], [job('x')]);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    const grant = h.claim(task);
    h.complete(task, grant);
    h.finish(task);
    const group = h.state.swarms![0]!;
    expect(() => h.tx(() => staffSwarm(h.state, { input: confirm('a') }, 'other', 1000))).toThrow(/main agent/);
    expect(() => h.staff({ confirmFailure: { member: 'a', evidence: '' } })).toThrow(/evidence/);
    h.staff(confirm('a'));
    expect(group.members[0]!.failure).toMatchObject({ job: null, needsStaff: true });
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'completed', doneBy: 'a' });
  });

  it.each(['cancel', 'replace'])('fences an executing predecessor on %s without unlocking it', mode => {
    const h = harness([swarm('s', [worker('a'), worker('b')])], [job('x'), job('y'), item('child', { queue: 'q', dependsOn: ['x'] })]);
    h.pump();
    const old = h.queued()[0]!;
    h.start(old);
    const grant = h.claim(old);
    h.tx(() => mode === 'cancel' ? updateWork(h.state, { key: 'x', cancel: true }, 1000)
      : enqueueWork(h.state, { key: 'new', title: 'new', supersedes: ['x'], queue: 'q', resources: ['tree'] }, 1000));
    expect(h.state.workQueue!.items[2]!.dependsOn).toEqual([mode === 'cancel' ? 'x' : 'new']);
    expect(() => h.take(old)).toThrow(/withdrawn/);
    h.pump();
    expect(h.queued()).toHaveLength(0);
    expect(h.complete(old, grant)).toMatchObject({ status: 'cancelled', revoked: true });
    expect(h.state.workQueue!.items[0]!.result).toBeUndefined();
    expect(h.claim(old).item.key).toBe('y');
  });

  it('retains hosted locks across restart until the host acknowledges termination', () => {
    const h = harness([swarm('s', [worker('a'), worker('b')])], [job('x'), job('y')]);
    h.pump();
    const old = h.queued()[0]!;
    h.start(old);
    h.claim(old);
    expect(h.tx(() => recoverSwarmClaims(h.state, 1000, new Set([old.taskId])))).toEqual([old.taskId]);
    h.tx(() => releaseWorkClaims(h.state, 1001, 'late reply', old.taskId, 'wrong'));
    expect(h.state.workQueue!.claims[0]).toMatchObject({ frozen: true, status: 'active' });
    h.tx(() => recoverSwarmClaims(h.state, 1002, new Set()));
    expect(h.state.workQueue!.items[0]).toMatchObject({ status: 'pending', generation: 1, handedBack: { by: 'a' } });
  });
});

describe('queue contract', () => {
  it('protects the head after demotion even if the urgent item is promoted again', () => {
    const h = harness([swarm('s', [worker('a')])], [job('head'), item('fast', { queue: 'q', priority: 1 })]);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    h.tx(() => {
      updateWork(h.state, { key: 'fast', priority: 0 }, 1000);
      updateWork(h.state, { key: 'fast', priority: 100 }, 1000);
    });
    expect(h.state.workQueue!.owed).toBe(true);
    expect(h.claim(task).item.key).toBe('head');
    expect(h.state.workQueue!.owed).toBeUndefined();
  });

  it('passes a pending position through a replacement chain without inheriting the retry owner', () => {
    const h = harness([swarm('s', [worker('a'), worker('b')])], [
      item('old', { queue: 'q', handedBack: { by: 'a', attempt: 'old' } }), job('younger'),
      item('child', { queue: 'q', dependsOn: ['old'] }),
    ]);
    h.tx(() => {
      enqueueWork(h.state, { key: 'v2', title: 'v2', queue: 'q', supersedes: 'old' }, 1000);
      enqueueWork(h.state, { key: 'v3', title: 'v3', queue: 'q', supersedes: 'v2' }, 1000);
    });
    expect(h.state.workQueue!.items[2]!.dependsOn).toEqual(['v3']);
    expect(h.state.workQueue!.items.at(-1)!.handedBack).toBeUndefined();
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    expect(h.claim(task).item.key).toBe('v3');
  });

  it('wakes every consumer across single-item arrivals on a shared queue', () => {
    const h = harness(['a', 'b', 'c'].map(name => swarm(name, [worker(name)])), [], 1);
    const seen: string[] = [];
    for (let i = 0; i < 6; i++) {
      h.tx(() => enqueueWork(h.state, { key: 'job' + i, title: 'work', queue: 'q' }, 1000));
      h.pump();
      const task = h.queued()[0]!;
      seen.push(h.state.agents!.find(agent => agent.agentId === task.agentId)!.key);
      h.start(task);
      h.complete(task, h.claim(task));
      h.finish(task);
    }
    expect(seen).toEqual(['a', 'b', 'c', 'a', 'b', 'c']);
  });
});
