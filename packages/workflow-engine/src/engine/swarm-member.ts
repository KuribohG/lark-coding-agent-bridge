import type { Immutable, SwarmMember, SwarmRole, WorkflowSwarm } from './types';

type Swarm = Immutable<WorkflowSwarm>;
type Member = Immutable<SwarmMember>;

export function inRunningSwarm(swarm: Swarm, member: Member, runId: string | undefined): boolean {
  return swarm.status === 'running' && swarm.runId === runId && !swarm.finish && !member.stopped && !member.cleaned;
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

/** Retrying an interrupted turn reuses its wake-up, including the last one. */
export function canResume(swarm: Swarm, member: Member): boolean {
  return Boolean(member.retryPending) || hasWakeups(swarm, member);
}

// Both bulk revival and replay may restore a failed member only while its workspace still belongs to it.
export function canRevive(member: Member): boolean {
  return member.stopped === 'failed' && !member.cleaned;
}

/** Which kind of turn could start once the prior one has settled and there is demand. A retry reuses its original turn. */
export function nextTurnKind(swarm: Swarm, member: Member): 'first' | 'takeover' | 'retry' | 'continue' | undefined {
  if (swarm.finish || member.stopped || member.cleaned) return;
  if (member.retryPending) return 'retry';
  if (!member.taskId && !member.takeover) return 'first';
  if (hasWakeups(swarm, member)) return member.taskId ? 'continue' : 'takeover';
}
