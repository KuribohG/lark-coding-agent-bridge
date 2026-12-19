import { callCount, scriptCall, taskById } from './kernel-state';
import type { MemberView as Member, SwarmRole, SwarmView as Swarm, TaskView, WorkflowTask, WorkflowView } from './types';

/** Occupancy outlives retirement: an in-flight turn still holds its worker slot and worktree. */
export const MEMBER_BUSY: ReadonlySet<WorkflowTask['status']> = new Set(['queued', 'starting', 'running', 'cancelling', 'waiting_workflow']);

/** Count logical calls once per run, even if their attempts restart. */
export function callAdmission(state: WorkflowView, retry?: TaskView): 'record' | 'reuse' | 'exhausted' {
  if (retry && scriptCall(state, { taskId: retry.taskId })) return 'reuse';
  return callCount(state) < state.script!.maxCalls ? 'record' : 'exhausted';
}

export function memberBusy(state: WorkflowView, member: Member): boolean {
  const task = taskById(state, member.taskId);
  return Boolean(task && MEMBER_BUSY.has(task.status));
}

type Candidate = { member: Member; retry?: TaskView };

/** One shared capacity ledger for the whole pass. Only successful dispatches take a slot. */
export function admission(state: WorkflowView, newTurns: number, leaving?: TaskView) {
  const busy = state.tasks.filter(task => task.taskId !== leaving?.taskId && MEMBER_BUSY.has(task.status));
  const occupied = new Set(busy.map(task => task.workspaceId));
  let slots = state.definition.maxConcurrentWorkers - busy.length;
  return {
    full: () => slots <= 0,
    check({ member, retry }: Candidate, waiting: boolean) {
      if (!retry && newTurns <= 0) return 'exhausted';
      const call = callAdmission(state, retry);
      if (call === 'exhausted') return call;
      if (slots <= 0 || waiting || member.workspace && occupied.has(member.workspace)) return 'wait';
      return call;
    },
    take({ member, retry }: Candidate) {
      if (member.workspace) occupied.add(member.workspace);
      if (!retry) newTurns--;
      slots--;
    },
  };
}

/** Older journals could revive a cleaned member. Exclude it even before the scheduler records its failure. */
export function isStaffed(member: Member): boolean {
  return !member.stopped && !member.cleaned;
}

export function inRunningSwarm(swarm: Swarm, member: Member, runId: string | undefined): boolean {
  return swarm.status === 'running' && swarm.runId === runId && !swarm.finish && isStaffed(member);
}

export function roleOf(swarm: Swarm, member: Member): SwarmRole {
  return member.name === swarm.lead ? 'lead' : member.leads?.length ? 'queueLead' : 'member';
}

/** Both kinds of lead coordinate for the lifetime of the swarm. */
export function coordinates(swarm: Swarm, member: Member): boolean {
  return roleOf(swarm, member) !== 'member';
}

/** Budget for a fresh wake-up, including a new assignment reserved for this member. */
export function hasWakeups(swarm: Swarm, member: Member): boolean {
  return coordinates(swarm, member) || member.turns < swarm.maxTurns;
}

/** A cleaned workspace or a lost retry target cannot be restored by reviving the same session. */
export function revivalError(member: Member, task: Pick<WorkflowTask, 'status'> | undefined): string | undefined {
  if (member.failure) return 'Permanently failed workers require a new member name';
  if (member.cleaned) return cleanedMessage(member);
  if ((member.taskId || member.retryPending) && !task) return 'The interrupted turn is missing. Replace the session or add a new member.';
}

export function canRevive(state: WorkflowView, member: Member): boolean {
  return member.stopped === 'failed' && !revivalError(member, taskById(state, member.taskId));
}

/** Derived from the journal on each read. A retry must carry the original task; it cannot spend a new wake-up. */
export type MemberState<T = TaskView> =
  | { kind: 'stopped'; reason: 'failed' | 'retired'; detail?: string }
  | { kind: 'busy' | 'first' | 'continue' | 'takeover' | 'max_turns' }
  | { kind: 'retry'; task: T };

export function memberState<T extends Pick<WorkflowTask, 'status'>>(swarm: Swarm, member: Member, task: T | undefined): MemberState<T> {
  if (member.stopped) return { kind: 'stopped', reason: member.stopped, detail: member.detail };
  const detail = revivalError(member, task);
  if (detail) return { kind: 'stopped', reason: 'failed', detail };
  if (task && MEMBER_BUSY.has(task.status)) return { kind: 'busy' };
  if (member.retryPending && task) return { kind: 'retry', task };
  if (!member.taskId && !member.takeover) return { kind: 'first' };
  if (!hasWakeups(swarm, member)) return { kind: 'max_turns' };
  return { kind: member.taskId ? 'continue' : 'takeover' };
}

/** Includes work a member can finish or retry even when it cannot start another turn. */
export function canTakeTurn(current: MemberState): boolean {
  return current.kind !== 'stopped' && current.kind !== 'max_turns';
}

export function cleanedMessage(member: Member): string {
  return `Member ${member.name}'s worktree was cleaned; add a replacement instead`;
}
