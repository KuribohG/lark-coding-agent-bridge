import { emit } from '../../src/engine/kernel-store';
import { rejoinSwarm } from '../../src/engine/swarm-lifecycle';
import { staffSwarm } from '../../src/engine/swarm-staffing';
import type { TaskView, WorkflowSwarm, WorkflowWorkItem } from '../../src/engine/types';
import { mutateWork } from '../../src/engine/work-queue';
import { setup } from './swarm';

type Grant = { claimId: string; generation: number; item: Pick<WorkflowWorkItem, 'key' | 'progress'> };

/** Control worker turns while the real scheduler and claim operations share the same host readiness. */
export function harness(groups: WorkflowSwarm[], items: WorkflowWorkItem[] = [], capacity = 8, maxCalls = 32) {
  const { store, state, close, pump: dispatch } = setup(groups, items, capacity, maxCalls);
  let waiting: string[] = [], budget = Infinity, operation = 0;
  const pump = (...args: Parameters<typeof dispatch>) => {
    [waiting = [], budget = Infinity] = args;
    return dispatch(...args);
  };
  const tx = <T>(run: () => T) => store.transact(run);
  const staff = (input: Record<string, unknown>) => tx(() => { staffSwarm(state, { input }, undefined, 1000); });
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
  const take = (task: TaskView) => tx(() => mutateWork(state, task, task.attempts.at(-1)!.attemptId,
    'claim_work', { operationId: 'take' + ++operation }, 1000, {
      worktree: (id: string) => waiting.includes(id) ? 'preparing' : 'ready', remaining: () => budget,
    })) as Grant | null;
  const claim = (task: TaskView) => {
    const grant = take(task);
    if (!grant) throw new Error('Expected a claim');
    return grant;
  };
  const complete = (task: TaskView, grant: Grant) => tx(() =>
    mutateWork(state, task, task.attempts.at(-1)!.attemptId, 'complete_work',
      { operationId: 'done' + ++operation, claimId: grant.claimId, generation: grant.generation, result: 'ok' }, 1000));
  const replay = (task?: TaskView) => tx(() => {
    emit(state, { type: 'workflow_paused' });
    if (task) emit(state, { type: 'task_interrupted', taskId: task.taskId, error: 'pause' });
    emit(state, { type: 'script_replayed', runId: 'again', counted: false });
    emit(state, { type: 'script_started' });
    for (const group of state.swarms!) rejoinSwarm(state, group);
  });
  return { state, close, pump, queued, start, finish, take, claim, complete, replay, staff, tx };
}
