import { describe, expect, it } from 'vitest';
import { runtimeHarness as harness } from './helpers/swarm-runtime';

describe('replaying a script whose swarm lost members', () => {
  it('keeps mail sent while paused without spending another wake-up on replay', async () => {
    const h = await harness({}, { boss: 'idle' });
    await h.call('run_script', { goal: 'Drain a queue', plan: 'A lead and one consumer.', maxAgents: 32,
      script: 'await enqueueWork({key:"item-0", title:"First", input:0});'
        + 'return await swarm("Drain", {key:"crew", lead:{name:"boss"}, maxTurns:1, members:[{name:"w0"}]});' });
    const ended = () => h.expectTurnEnded('w0');
    await h.until(ended);
    await h.call('enqueue_work', { key: 'item-1', title: 'Second', input: 1 });
    await h.until(() => { expect(h.member('w0').turns).toBe(1); ended(); });
    const run = h.swarm().runId;
    await h.call('pause');
    expect(await h.call('tell_worker', { target: 'w0', text: 'Check the output' })).toMatchObject({ status: 'left', hint: expect.stringContaining('maxTurns') });
    await h.call('ask', { to: 'w0', text: 'Is the output correct?' });
    await h.call('replay_script');
    await h.until(() => { expect(h.swarm().runId).not.toBe(run); expect(h.swarm().runId).toBe(h.state().script!.runId); });
    const holders = () => h.state().todos?.open.find(todo => todo.kind === 'ask')?.told.map(told => told.who);
    await h.until(() => expect(holders()).toBeDefined());
    expect(holders()).toEqual(['boss']);
    const saved = () => h.state().mailbox!.messages.filter(message => message.text === 'Check the output');
    expect(saved()).toHaveLength(1);
    expect(saved()[0]?.consumedByTurnId).toBeUndefined();
    expect(h.turns.filter(turn => turn.startsWith('w0'))).toHaveLength(2);
    await h.call('staff_swarm', { maxTurns: 2 });
    await h.until(() => { expect(h.member('w0').turns).toBe(2); ended(); });
    expect(saved()).toMatchObject([{ consumedByTurnId: h.member('w0').taskId }]);
  }, 30_000);

  it('runs a failed swarm again: its failed members retry and its closed queues take work', async () => {
    const h = await harness({ w0: ['fail-after-claim', 'fail-after-claim'] });
    await h.call('run_script', { goal: 'Drain a queue', plan: 'One member consumes the queue.', maxAgents: 32, maxConcurrent: 4,
      script: 'const s = swarm("Claim and finish the queued work", {key:"crew", maxTurns:8, members:[{name:"w0",queue:"default"}]});'
        + 'await enqueueWork({key:"item-0", title:"Item 0", input:0});'
        + 'const result = await s; await closeWorkQueue({key:"closed"}); return result;' });
    // The only consumer stops at its second failure, so the swarm fails and the script closes the queue behind it.
    await h.until(() => expect(h.state().script?.status).toBe('failed'));
    expect(h.state().script!.error).toContain('unfinished work items');
    expect(h.swarm()).toMatchObject({ status: 'done', stop: 'failed' });
    expect(h.member('w0').stopped).toBe('failed');
    expect(h.state().workQueue!.closedAt).toBeDefined();
    await expect(h.call('enqueue_work', { key: 'late', title: 'Late', input: 0 })).rejects.toThrow();

    await h.call('replay_script');
    // A worker keeps claiming items until the queue is empty. Wait for it to leave
    // the drain loop before adding the work that should wake it again.
    await h.until(() => {
      expect(h.item('item-0')?.status ?? 'archived').not.toBe('pending');
      h.expectTurnEnded('w0');
    });
    expect(h.swarm()).toMatchObject({ status: 'running' });
    expect(h.swarm().stop).toBeUndefined();
    expect(h.member('w0').stopped).toBeUndefined();
    expect(h.state().workQueue!.closedAt).toBeUndefined();
    // The retried turn ran in the member's session, and the member is woken for work added afterwards.
    await h.call('enqueue_work', { key: 'item-1', title: 'Item 1', input: 1 });
    await h.until(() => expect(h.item('item-1')?.status).toBe('completed'));
    expect(h.turns).toEqual(['w0:fail-after-claim', 'w0:fail-after-claim', 'w0:drain', 'w0:drain']);

    await h.call('close_work_queue');
    await h.until(() => expect(h.state().script?.status).toBe('result_ready'));
    expect(h.swarm()).toMatchObject({ status: 'done', stop: 'quiet' });
    expect(h.state().script?.error).toBeUndefined();
    expect(h.state().workQueue!.closedAt).toBeDefined();
  }, 30_000);

  it('keeps waking a member that was revived after a replay', async () => {
    const h = await harness({ w0: ['fail-after-claim', 'fail-after-claim'] }, { boss: 'idle' });
    await h.call('run_script', { goal: 'Drain a queue', plan: 'A lead and one consumer.', maxAgents: 64, maxConcurrent: 4,
      script: 'const s = swarm("Claim and finish the queued work", {key:"crew", lead:{name:"boss"}, maxTurns:8, members:[{name:"w0",queue:"default"}]});'
        + 'await enqueueWork({key:"item-0", title:"Item 0", input:0}); return await s;' });
    await h.until(() => expect(h.member('w0').stopped).toBe('failed'));
    const failedTurn = h.member('w0').taskId;
    const firstRun = h.state().script!.runId;

    // The swarm is still running when the script is replayed, so the member that failed before stays stopped.
    await h.call('pause');
    await h.call('replay_script');
    await h.until(() => { expect(h.state().script!.runId).not.toBe(firstRun); expect(h.swarm().runId).toBe(h.state().script!.runId); });
    expect(h.member('w0').stopped).toBe('failed');

    expect(await h.call('staff_swarm', { revive: 'failed' })).toMatchObject({ revived: ['w0'] });
    await h.until(() => {
      expect(h.item('item-0')?.status).toBe('completed');
      h.expectTurnEnded('w0');
    });
    // The turn it finished belongs to this run's calls, so the member's history is whole.
    expect(h.member('w0').taskId).toBe(failedTurn);
    expect(h.state().script!.calls.filter(entry => entry.taskId === failedTurn)).toHaveLength(1);

    await h.call('enqueue_work', { key: 'item-1', title: 'Item 1', input: 1 });
    await h.until(() => expect(h.item('item-1')?.status).toBe('completed'));
    expect(h.swarm()).toMatchObject({ status: 'running' });
    expect(h.member('w0').stopped).toBeUndefined();
    expect(h.turns.filter(turn => turn.startsWith('w0'))).toEqual(['w0:fail-after-claim', 'w0:fail-after-claim', 'w0:drain', 'w0:drain']);
    expect(h.state().events.filter(event => event.summary?.includes('无法被唤醒'))).toHaveLength(0);
  }, 30_000);
});

it('keeps a confirmed vacancy through script replay and accepts one fresh worker for it', async () => {
  const h = await harness({});
  await h.call('run_script', { goal: 'Fill a vacancy', plan: 'Wait for work and replace a failed worker.', maxAgents: 8,
    script: 'return await swarm("Queue", {key:"crew", members:[{name:"first", queue:"q", capabilities:["build"]}]});' });
  await h.until(() => expect(h.member('first').queue).toBe('q'));
  const confirmFailure = { member: 'first', evidence: 'worker instance permanently removed' };
  expect(await h.call('staff_swarm', { confirmFailure })).toMatchObject({ failure: { member: 'first', job: null, needsStaff: true } });
  const revision = h.state().workQueue!.teamRevisions!.q;
  await h.call('pause');
  await h.call('replay_script');
  await h.until(() => expect(h.swarm().runId).toBe(h.state().script!.runId));
  await h.call('staff_swarm', { confirmFailure });
  expect(h.state().workQueue!.teamRevisions!.q).toBe(revision);
  await h.call('enqueue_work', { key: 'x', title: 'build', queue: 'q', requiresCapability: 'build' });
  await h.call('staff_swarm', { predecessor: 'first', add: ['second'] });
  await h.until(() => expect(h.item('x')).toMatchObject({ status: 'completed', doneBy: 'second' }));
  expect(h.member('second')).toMatchObject({ capabilities: ['build'], predecessor: 'first' });
  await expect(h.call('staff_swarm', { predecessor: 'first', add: ['third'] })).rejects.toThrow(/vacancy/);
  expect(h.turns).toEqual(['second:drain']);
});
