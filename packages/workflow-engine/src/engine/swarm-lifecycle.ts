import { memberCursor } from './durable-agents';
import { callCount, scriptKeyRecorded, taskById } from './kernel-state';
import { emit } from './kernel-store';
import { callAdmission, canRevive, cleanedMessage, hasWakeups, inRunningSwarm, isStaffed, MEMBER_BUSY, memberBusy, memberState, revivalError } from './swarm-member';
import type { AgentView, MemberView, SwarmView, TaskView, WorkflowView, WorktreeStanding } from './types';
import { queueControl } from './work-routing';

/**
 * A retry keeps the task, session and wake-up. Replacement keeps the member but starts another session, spending
 * a wake-up when its first turn starts. Retirement fences an in-flight claim until its owner stops. Cleanup is permanent.
 * The journal records the decisions, so replaying old events never has to re-evaluate today's eligibility rules.
 */
const AUTO_REVIVES = 1;
const SESSION_RENEWALS = 1;

export function failMember(state: WorkflowView, swarm: SwarmView, member: MemberView, detail: string): void {
  emit(state, { type: 'swarm_member_stopped', swarmId: swarm.id, member: member.name, reason: 'failed', detail: detail.slice(0, 500) });
}

/** Revival records intent. Only the scheduler can put an attempt on a worker or consume a call. */
function revive(state: WorkflowView, swarm: SwarmView, member: MemberView, source: 'auto' | 'staff' | 'replay', record = emit): void {
  const task = taskById(state, member.taskId);
  const error = revivalError(member, task);
  if (error) throw new Error(error);
  if (task && MEMBER_BUSY.has(task.status)) throw new Error(`Member ${member.name} is still stopping; try again shortly`);
  const retry = Boolean(task && task.status !== 'result_ready');
  if (source === 'staff' && retry && callAdmission(state, task) === 'exhausted') throw new Error('Script agent call limit reached');
  record(state, { type: 'swarm_member_revived', swarmId: swarm.id, member: member.name, retry, ...(source === 'auto' ? { auto: true } : {}) });
}

/** Worktree failures precede turn failures in the journal. A failed worktree must not requeue its last turn. */
export function settleMembers(state: WorkflowView, swarm: SwarmView, worktree?: (workspaceId: string) => WorktreeStanding) {
  let changed = false;
  const waiting = new Set<string>();
  if (worktree) for (const member of swarm.members) {
    if (!isStaffed(member) || !member.workspace || memberBusy(state, member)) continue;
    const standing = worktree(member.workspace);
    if (standing === 'preparing') waiting.add(member.name);
    else if (standing !== 'ready') {
      failMember(state, swarm, member, 'its worktree could not be prepared: ' + standing.failed);
      changed = true;
    }
  }
  for (const member of swarm.members) {
    if (member.stopped) continue;
    const task = taskById(state, member.taskId);
    const current = memberState(swarm, member, task);
    // A stale replay can describe an impossible turn. Repair it once, without rewriting the old events.
    if (current.kind === 'stopped' && current.detail) {
      failMember(state, swarm, member, current.detail);
      changed = true;
      continue;
    }
    if (current.kind === 'retry' || current.kind === 'busy') continue;
    if (!task || task.status === 'result_ready') continue;
    if (task.status === 'failed' && !swarm.finish && (member.autoRevived ?? 0) < AUTO_REVIVES) revive(state, swarm, member, 'auto');
    else failMember(state, swarm, member, task.error ?? `turn is ${task.status}`);
    changed = true;
  }
  return { waiting, changed };
}

/** Rebuild completed history before rejoining the script. A failed swarm can reopen, a finished one keeps its verdict. */
export function rejoinSwarm(state: WorkflowView, swarm: SwarmView, cleaning?: ReadonlySet<string>): void {
  const script = state.script!;
  const completed = swarm.turns.filter(turn => taskById(state, turn.taskId)?.status === 'result_ready');
  const archivedCalls = swarm.archivedTurns ?? 0;
  if (callCount(state) + completed.length + archivedCalls > script.maxCalls) throw new Error('Script agent call limit reached');
  for (const turn of completed) emit(state, { type: 'script_call_recorded', call: { key: turn.key, taskId: turn.taskId, cached: true } });

  const reopened = swarm.status === 'done' && swarm.stop === 'failed' && !swarm.finish;
  if (reopened) {
    for (const member of swarm.members) {
      if (canRevive(state, member) && !(member.workspace && cleaning?.has(member.workspace))) revive(state, swarm, member, 'replay');
    }
    for (const name of new Set(swarm.members.flatMap(member => member.queue ? [member.queue] : []))) {
      // The producer may already have closed this queue in the new run, before awaiting swarm().
      const control = queueControl(state, name);
      if (control?.closedAt !== undefined && !(control.closeKey && scriptKeyRecorded(state, 'workCalls', control.closeKey))) {
        emit(state, { type: 'work_queue_reopened', name });
      }
    }
  }
  const retryPending = swarm.members.filter(member => isStaffed(member) && member.taskId
    && taskById(state, member.taskId)?.status !== 'result_ready').map(member => member.name);
  emit(state, { type: 'swarm_rebound', swarmId: swarm.id, runId: script.runId, retryPending,
    ...(archivedCalls ? { archivedCalls } : {}), ...(reopened ? { reopened: true } : {}) });
}

/** Abandon only the unfinished turn. A staffing preview has no archive, and never commits the cursor it computes. */
function replaceSession(
  state: WorkflowView,
  swarm: SwarmView,
  agent: AgentView,
  reason: { failed: string } | { by?: string; brief?: string; workspace?: string },
  preview?: typeof emit,
) {
  const cursor = preview ? undefined : memberCursor(state, agent, agent.activeTurnId);
  const record = preview ?? emit;
  record(state, { type: 'swarm_member_replaced', swarmId: swarm.id, member: agent.key, ...reason, ...(cursor ? { cursor } : {}) });
}

/** Check eligibility before holding a claim. Apply the replacement only after the failed attempt is recorded. */
export function sessionRenewal(state: WorkflowView, taskId: string): ((failed: string) => void) | undefined {
  if (state.status !== 'active' || state.script?.status !== 'running') return;
  for (const swarm of state.swarms ?? []) {
    const member = swarm.members.find(item => item.taskId === taskId);
    if (!member || !inRunningSwarm(swarm, member, state.script.runId)) continue;
    // The first turn in a replacement session costs a wake-up. Do not renew a session that failed immediately again.
    if (!hasWakeups(swarm, member) || (member.renewed ?? 0) >= SESSION_RENEWALS) return;
    const agent = state.agents?.find(item => item.key === member.name);
    if (agent) return failed => replaceSession(state, swarm, agent, { failed });
  }
}

function checkReplaceable(name: string, turn: TaskView | undefined): void {
  if (turn && MEMBER_BUSY.has(turn.status)) throw new Error(`Member ${name} is in a turn; its session is replaced once the turn has ended`);
  // An unconfirmed process may still be writing to the member's worktree.
  if (turn?.status === 'unknown') throw new Error(`Whether the last turn of member ${name} has ended is not known; its session is replaced once that is settled`);
  if (turn?.status === 'waiting_input') throw new Error(`Member ${name} waits for the answer to a question it asked; answer it, or cancel the turn, before its session is replaced`);
}

type StaffChange = { kind: 'revive' } | { kind: 'retire' } | { kind: 'replace'; by?: string; brief?: string; workspace?: string };

/** Apply each requested transition against the result of preceding changes, both in preflight and at commit. */
export function changeMember(state: WorkflowView, swarm: SwarmView, name: string, change: StaffChange, preview?: typeof emit, cleaning?: ReadonlySet<string>): void {
  const member = swarm.members.find(item => item.name === name);
  if (!member) throw new Error('Unknown swarm member: ' + name);
  if (member.failure) throw new Error('A permanently failed member cannot rejoin. Add a fresh successor with predecessor');
  const record = preview ?? emit;
  if (change.kind !== 'retire' && member.workspace && cleaning?.has(member.workspace)) throw new Error(`Member ${name}'s worktree is being cleaned`);
  switch (change.kind) {
    case 'revive':
      if (member.stopped !== 'failed') throw new Error(`Member ${name} has not failed`);
      return revive(state, swarm, member, 'staff', record);
    case 'retire':
      if (name === swarm.lead) throw new Error('The lead cannot be retired; it ends the swarm with swarm_finish');
      if (member.stopped !== 'retired') {
        record(state, { type: 'swarm_member_stopped', swarmId: swarm.id, member: name, reason: 'retired' });
        const agent = state.agents?.find(entry => entry.key === name);
        for (const held of state.workQueue?.claims ?? []) {
          if (held.status !== 'active' || held.landing || held.frozen) continue;
          if (held.taskId === member.taskId || held.agentId === agent?.agentId)
            record(state, { type: 'claim_frozen', claimId: held.id, reason: 'Worker retired' });
        }
      }
      return;
    case 'replace': {
      if (member.cleaned) throw new Error(cleanedMessage(member));
      const agent = state.agents?.find(item => item.key === name);
      if (!agent) throw new Error(`Member ${name} has not had a turn yet, so it has no session to replace`);
      checkReplaceable(name, taskById(state, agent.activeTurnId));
      if (!hasWakeups(swarm, member)) throw new Error(`Member ${name} has no wake-ups left (maxTurns is ${swarm.maxTurns}), so a new session would never start; raise maxTurns in the same call`);
      return replaceSession(state, swarm, agent, {
        ...(change.by !== undefined ? { by: change.by } : {}), ...(change.brief !== undefined ? { brief: change.brief } : {}),
        ...(change.workspace !== undefined ? { workspace: change.workspace } : {}),
      }, preview);
    }
  }
}
