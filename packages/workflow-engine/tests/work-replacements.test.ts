import { describe, expect, it } from 'vitest';
import { archiveRecords } from '../src/engine/archive';
import { workItemByKey } from '../src/engine/kernel-state';
import { enqueueWork, mutateWork, settleWork, updateWork } from '../src/engine/work-queue';
import { availableWork, waitsOn } from '../src/engine/work-selection';
import { item, member, setup, swarm } from './helpers/swarm';
import { harness } from './helpers/swarm-turns';

describe('work replacements', () => {
  it.each(['v1', 'v2'])('ignores a release waiting for itself under the key %s', key => {
    const h = harness([swarm('s', [member('w', { queue: 'q' })])], [item('v1', { queue: 'q' })]);
    h.tx(() => enqueueWork(h.state, { key: 'v2', title: 'v2', queue: 'q', supersedes: ['v1'] }, 1000));
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    const { claimId, generation } = h.claim(task);
    h.tx(() => mutateWork(h.state, task, task.attempts[0]!.attemptId, 'release_claim',
      { operationId: 'release', claimId, generation, reason: 'replan', waitFor: [key] }, 1000));
    expect(workItemByKey(h.state, 'v2')!.dependsOn).toBeUndefined();
    expect(h.claim(task).item.key).toBe('v2');
  });

  it('retains other prerequisites and rejects indirect cycles when releasing under old keys', () => {
    const h = harness([swarm('s', [member('w', { queue: 'q' })])], [item('v1', { queue: 'q' }), item('gate', { gate: true })]);
    h.tx(() => {
      enqueueWork(h.state, { key: 'v2', title: 'v2', queue: 'q', supersedes: ['v1'] }, 1000);
      enqueueWork(h.state, { key: 'check', title: 'check', gate: true, supersedes: ['gate'] }, 1000);
      enqueueWork(h.state, { key: 'child', title: 'child', dependsOn: ['v1'] }, 1000);
    });
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    const { claimId, generation } = h.claim(task);
    const release = (waitFor: string[]) => h.tx(() => mutateWork(h.state, task, task.attempts[0]!.attemptId, 'release_claim',
      { operationId: 'release', claimId, generation, reason: 'replan', waitFor }, 1000));
    expect(() => release(['v1', 'child'])).toThrow('waits on this item');
    expect(release(['v1', 'check', 'gate'])).toMatchObject({ waitsOn: [{ key: 'check', status: 'pending' }] });
    expect(h.take(task)).toBeNull();
    h.tx(() => settleWork(h.state, { key: 'check', result: 'ok' }, 1000));
    expect(h.claim(task).item.key).toBe('v2');
  });

  it.each([16, 17])('follows %i replacements to completion, including archived links', count => {
    const { state, store } = setup([], [item('k0')]);
    store.transact(() => {
      for (let i = 1; i <= count; i++) enqueueWork(state, { key: 'k' + i, title: 'new', supersedes: ['k' + (i - 1)] }, 1000);
      settleWork(state, { key: 'k' + count, result: 'ok' }, 1000);
      enqueueWork(state, { key: 'before', title: 'before', dependsOn: ['k0'] }, 1000);
    });
    expect(workItemByKey(state, 'before')!.dependsOn).toEqual(['k' + count]);
    store.transact(() => archiveRecords(state, 2000, 0, 1));
    store.transact(() => enqueueWork(state, { key: 'after', title: 'after', dependsOn: ['k0', 'k1'] }, 2000));
    expect(workItemByKey(state, 'after')!.dependsOn).toEqual(['k' + count]);
    expect(availableWork(state).map(entry => entry.key)).toEqual(['before', 'after']);
  });

  it('follows older saved dependencies when selecting work and checking for cycles', () => {
    const { state, store } = setup([], [
      item('v1', { status: 'cancelled', supersededBy: 'v2' }), item('v2'), item('child', { dependsOn: ['v1'] }),
    ]);
    expect(waitsOn(state, workItemByKey(state, 'child')!)).toEqual([{ key: 'v2', status: 'pending' }]);
    expect(() => store.transact(() => updateWork(state, { key: 'v2', dependsOn: ['v1'] }, 1000))).toThrow('cannot wait on itself');
    expect(() => store.transact(() => updateWork(state, { key: 'v2', dependsOn: ['child'] }, 1000))).toThrow('waits on this item');
    store.transact(() => settleWork(state, { key: 'v2', result: 'ok' }, 1000));
    expect(availableWork(state).map(entry => entry.key)).toEqual(['child']);
  });

  it('rejects a replacement pointing back through a withdrawn but still executing item', () => {
    const h = harness([swarm('s', [member('w', { queue: 'q' })])], [item('v1', { queue: 'q' })]);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    h.claim(task);
    h.tx(() => enqueueWork(h.state, { key: 'v2', title: 'v2', queue: 'q', supersedes: ['v1'] }, 1000));
    expect(() => h.tx(() => updateWork(h.state, { key: 'v2', supersededBy: 'v1' }, 1000))).toThrow('cannot replace itself');
    expect(workItemByKey(h.state, 'v2')!.status).toBe('pending');
  });

  it('refuses to add a dependency through a replacement cycle in old state', () => {
    const { state, store } = setup([], [
      item('a', { status: 'cancelled', supersededBy: 'b' }), item('b', { status: 'cancelled', supersededBy: 'a' }),
    ]);
    expect(() => store.transact(() => enqueueWork(state, { key: 'c', title: 'c', dependsOn: ['a'] }, 1000))).toThrow(/cyclic|cycle/i);
  });

  it.each(['replaced', 'withdrawn'])('handles a %s target that still holds a claim', action => {
    const h = harness([swarm('s', [member('w', { queue: 'q' })])], [
      item('target', { queue: 'q' }), item('old'), item('child', { dependsOn: ['old'] }), item('new'),
    ]);
    h.pump();
    const task = h.queued()[0]!;
    h.start(task);
    const { claimId, generation } = h.claim(task);
    const replace = () => h.tx(() => updateWork(h.state, { key: 'old', supersededBy: 'target' }, 1000));
    if (action === 'replaced') {
      h.tx(() => updateWork(h.state, { key: 'target', supersededBy: 'new' }, 1000));
      expect(replace()).toMatchObject({ supersededBy: 'new', nowWaitOnIt: ['child'] });
    } else {
      h.tx(() => updateWork(h.state, { key: 'target', cancel: true }, 1000));
      expect(() => replace()).toThrow(/withdrawn/);
      expect(workItemByKey(h.state, 'old')!.status).toBe('pending');
    }
    const effective = action === 'replaced' ? 'new' : 'old';
    expect(workItemByKey(h.state, 'child')!.dependsOn).toEqual([effective]);
    h.tx(() => mutateWork(h.state, task, task.attempts[0]!.attemptId, 'release_claim',
      { operationId: 'stop', claimId, generation, reason: 'withdrawn' }, 1000));
    expect(workItemByKey(h.state, 'target')!.status).toBe('cancelled');
    h.tx(() => settleWork(h.state, { key: effective, result: 'ok' }, 1000));
    expect(availableWork(h.state).map(entry => entry.key)).toContain('child');
  });
});
