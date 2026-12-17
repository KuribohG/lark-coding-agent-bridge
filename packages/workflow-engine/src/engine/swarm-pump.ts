import { openAsksOf } from './asks';
import { boardNews } from './board';
import { checkpoint, receiveMessages, scheduleMemberTurn } from './durable-agents';
import { callCount, readArtifact, taskById } from './kernel-state';
import { emit, readText } from './kernel-store';
import { openingPrompt, turnBrief, type BriefFacts } from './swarm-brief';
import { MEMBER_BUSY as BUSY, plansQueue, queueLead, takesTurns, turnCount, type MemberView, type SwarmView } from './swarm';
import { canResume, coordinates } from './swarm-member';
import { idleOutcome, keptClaim, planTurns, reserve, running, survey, wantedWorktrees, type Survey, type Turn } from './swarm-schedule';
import { situations } from './swarm-situations';
import { clearTodos, deferredOf, reconcileTodos, type Situation, todosOf } from './todos';
import { answersShown } from './turn-mail';
import { workFlow, workItem } from './work-queue';
import type { NativeIdKind, WorkflowView, WorktreeStanding } from './types';

/** Failed turns the engine retries in the member's own session before the member stops and someone has to revive it. */
const AUTO_REVIVES = 1;
/** The results one turn of a lead is handed; what is left over waits for its next turn, which it also wakes. */
const RESULTS_PER_TURN = 48;

/**
 * The members that cannot take a turn yet because the files of their worktree are still being written. A member is
 * added as soon as its worktree is recorded, so a swarm starts with the worktrees that are ready instead of waiting
 * for the last one. A member whose worktree could not be written stops as failed, like one whose turn failed; reviving
 * it has the worktree written again.
 */
function unready(state: WorkflowView, swarm: SwarmView, worktree: (workspaceId: string) => WorktreeStanding): Set<string> {
  const waiting = new Set<string>();
  for (const member of swarm.members) {
    const task = taskById(state, member.taskId);
    if (member.stopped || !member.workspace || task && BUSY.has(task.status)) continue;
    const standing = worktree(member.workspace);
    if (standing === 'preparing') waiting.add(member.name);
    else if (standing !== 'ready') emit(state, { type: 'swarm_member_stopped', swarmId: swarm.id, member: member.name, reason: 'failed', detail: ('its worktree could not be prepared: ' + standing.failed).slice(0, 500) });
  }
  return waiting;
}

/** Schedules the turns of every running swarm, keeps the to-dos in step and settles the swarms with nothing left to do. Returns whether anything changed. */
export function pumpSwarms(state: WorkflowView, nativeIdKind: (agentKind: string) => NativeIdKind, now: number, additionalTurnsAllowed = Infinity,
  worktree?: (workspaceId: string) => WorktreeStanding, first?: (workspaceIds: string[]) => void): boolean {
  if (state.status !== 'active') return false;
  // A script that has ended leaves nothing for anyone to see to. One that is paused or about to run again keeps its
  // to-dos, with who was told of them and when.
  if (state.script?.status !== 'running') return state.script !== undefined && ['result_ready', 'failed'].includes(state.script.status) && clearTodos(state, now);
  let changed = false;
  const surveys: Survey[] = [];
  for (const swarm of running(state)) {
    try {
      const stopped = swarm.members.filter(member => member.stopped).length;
      const waiting = worktree ? unready(state, swarm, worktree) : undefined;
      changed = swarm.members.filter(member => member.stopped).length !== stopped || changed;
      changed = settleTurns(state, swarm) || changed;
      let found = survey(state, swarm, now, waiting);
      if (passUp(state, found, now)) { changed = true; found = survey(state, swarm, now, waiting); }
      surveys.push(found);
    } catch (error) {
      emit(state, { type: 'swarm_ended', swarmId: swarm.id, stop: 'failed', reason: error instanceof Error ? error.message : String(error) });
      changed = true;
    }
  }
  let holds = situations(state, surveys, now);
  // How each member stands for what is put in front of it: a to-do does not go up over a member that has not had a
  // turn with it, or is in one.
  const standing = new Map(surveys.flatMap(found => found.swarm.members.map(member => [member.name, { busy: found.busy(member), briefedAt: member.briefedAt ?? 0 }] as const)));
  if (reconcileTodos(state, [...holds.values()], now, who => takesTurns(state, who), who => standing.get(who))) {
    changed = true;
    // What a situation says depends on who holds its to-do, which has just changed: the turns scheduled below are
    // briefed with how it reads now.
    holds = situations(state, surveys, now);
  }
  const wanted: string[] = [];
  const budget = { turns: additionalTurnsAllowed };
  for (const found of surveys) changed = schedule(state, found, holds, nativeIdKind, now, budget, wanted) || changed;
  // Told on every pass, so the order follows the work as it is enqueued, claimed and finished.
  if (worktree && surveys.some(found => found.swarm.members.some(member => member.workspace))) first?.(wanted);
  return changed;
}

/**
 * A turn that ended without a result during this run is a failure; turns cut short by a pause are retried instead. A
 * failed turn runs once more in the member's session, as staff_swarm's revive would have it, before the member stops:
 * nobody watches a large swarm closely enough to revive each member that hit a passing fault. That a member has
 * stopped is a situation (`member`), which whoever can replace it answers for. A turn that failed because its session
 * could not go on does not come here: its member was put in a new session when the turn ended (`sessionRenewal`).
 */
function settleTurns(state: WorkflowView, swarm: SwarmView): boolean {
  let changed = false;
  for (const member of swarm.members) {
    const task = taskById(state, member.taskId);
    if (member.stopped || member.retryPending || !task || BUSY.has(task.status) || task.status === 'result_ready') continue;
    changed = true;
    if (task.status === 'failed' && !swarm.finish && (member.autoRevived ?? 0) < AUTO_REVIVES) {
      emit(state, { type: 'task_requeued', taskId: task.taskId, runId: state.script!.runId });
      emit(state, { type: 'swarm_member_revived', swarmId: swarm.id, member: member.name, auto: true });
      continue;
    }
    emit(state, { type: 'swarm_member_stopped', swarmId: swarm.id, member: member.name, reason: 'failed', detail: (task.error ?? `turn is ${task.status}`).slice(0, 500) });
  }
  return changed;
}

/**
 * A member that was woken for an item kept for it and ended that turn without taking it has passed it up: the item
 * returns to the whole queue instead of waiting for a member that will not be woken for the same work twice.
 */
function passUp(state: WorkflowView, { swarm, work, busy }: Survey, now: number): boolean {
  const passed = swarm.members.flatMap(member => {
    const found = member.queue && !busy(member) && !member.retryPending && member.lastWake !== undefined ? work.get(member.queue) : undefined;
    return found?.kept.has(member.name) && member.lastWake === found.wake(member) ? found.kept.get(member.name)! : [];
  });
  for (const item of passed) emit(state, { type: 'work_updated', itemId: item.id, assignee: null, at: now });
  return passed.length > 0;
}

/**
 * What the session a member had left for the one that takes over: the note its last finished turn ended with, whether
 * it saved a checkpoint, and the item it was at work on when its claim was kept for the new session.
 */
function leftBehind(state: WorkflowView, agent: NonNullable<WorkflowView['agents']>[number]): NonNullable<BriefFacts['left']> {
  const saved = checkpoint(state, agent);
  let note: string | undefined;
  // The result may have left the state with the turn it belongs to; the new session then starts without it.
  try { note = saved?.resultRef ? readArtifact(state, saved.resultRef).text.trim() || undefined : undefined; } catch { note = undefined; }
  const kept = keptClaim(state, agent.agentId);
  const item = kept && workItem(state, kept.itemId);
  return { ...(note ? { note } : {}), checkpoint: saved?.state !== null && saved?.state !== undefined, ...(item ? { item: item.key } : {}) };
}

/** How the queues a lead answers for stand: what can be claimed against the members with nothing to do. */
function standing(state: WorkflowView, { swarm, queues, work, waiting, busy }: Survey, member: MemberView, now: number): string | undefined {
  if (!coordinates(swarm, member)) return;
  return queues.filter(name => plansQueue(swarm, member, name)).map(name => {
    const consumers = swarm.members.filter(other => other.queue === name && !other.stopped);
    const idle = consumers.filter(other => !busy(other));
    const capped = idle.filter(other => !canResume(swarm, other)).length;
    const lead = queueLead(swarm, name);
    const own = lead === member ? undefined : lead;
    const { slots, kept, standing } = work.get(name)!;
    const held = [...kept.values()].reduce((total, items) => total + items.length, 0);
    const { heldReady, stuck, gates } = standing();
    const preparing = consumers.filter(other => waiting.has(other.name)).length;
    return `"${name}" ${Math.max(0, slots) + held} claimable${held ? ` (${held} kept for ${held > 1 ? 'their assignees' : 'its assignee'})` : ''}, `
      + (heldReady ? `${heldReady} set aside with nothing else in the way, ` : '') + (stuck ? `${stuck} waiting on a cancelled or failed item, ` : '') + (gates ? `${gates} gates open, ` : '')
      + `${idle.length} of ${consumers.length} members idle, ` + (capped ? `${capped} at maxTurns, ` : '')
      + (preparing ? `${preparing} of them until the files of their worktree are written, ` : '')
      + `${workFlow(state, name, now)?.completed.at(-1) ?? 0} items completed in the last hour` + (own ? ` (lead ${own.name})` : '');
  }).join('; ') || undefined;
}

function facts(state: WorkflowView, found: Survey, holds: ReadonlyMap<string, Situation>, turn: Turn, now: number): BriefFacts {
  const { member, agent, timed, claimable, own, results } = turn;
  return {
    now, timed, todos: todosOf(state, member.name, holds, now), deferred: deferredOf(state, member.name, now),
    asked: agent ? openAsksOf(state, agent.agentId, now) : [], answered: answersShown(state, member.taskId),
    ...(member.takeover && agent ? { left: leftBehind(state, agent) } : {}),
    claimable, own, results: results.slice(0, RESULTS_PER_TURN), moreResults: Math.max(0, results.length - RESULTS_PER_TURN),
    queues: standing(state, found, member, now), ...boardNews(state, agent?.boardSeq ?? 0, coordinates(found.swarm, member)),
  };
}

/** A failed dispatch stops only this member. Its work, results and slot remain available. */
function dispatch(state: WorkflowView, found: Survey, holds: ReadonlyMap<string, Situation>, turn: Turn,
  nativeIdKind: (agentKind: string) => NativeIdKind, now: number): boolean {
  const { swarm } = found;
  const { member, retry, opening, timed, receive, queue, carried, claimable } = turn;
  const key = retry ? retry.scriptKey! : `@swarm/${swarm.id}/${turnCount(swarm)}`;
  const shown = retry ? undefined : facts(state, found, holds, turn, now);
  const prompt = retry ? readText(state, retry.objective) : (opening ? openingPrompt : turnBrief)(state, swarm, member, shown!);
  const call = { key, member: member.name, prompt,
    ...(member.role ? { role: member.role } : {}),
    ...(state.script?.readOnly ? { readOnly: true } : {}),
    ...(member.workflowTool ? { workflowTool: true } : {}), ...(member.workspace ? { workspace: member.workspace } : {}),
    output: 'text' as const, selection: { agentKind: member.execution.agentKind, ...member.execution.modelSettings } };
  let task;
  try {
    if (receive) receiveMessages(state, member.name, key + '/inbox');
    ({ task } = scheduleMemberTurn(state, call, member.execution, nativeIdKind(member.execution.agentKind)));
  } catch (error) {
    emit(state, { type: 'swarm_member_stopped', swarmId: swarm.id, member: member.name, reason: 'failed',
      detail: ('cannot be scheduled: ' + (error instanceof Error ? error.message : String(error))).slice(0, 500) });
    return false;
  }
  if (shown?.results.length) emit(state, { type: 'swarm_results_seen', swarmId: swarm.id, items: shown.results.map(entry => entry.item.id) });
  // A carried claim or a message-only turn does not take a new item from the queue.
  if (claimable && !carried) reserve(turn);
  else if (!retry && queue && !task.consumerMessageTurn) emit(state, { type: 'task_message_turn_marked', taskId: task.taskId });
  emit(state, { type: 'swarm_turn_scheduled', swarmId: swarm.id, member: member.name, key, taskId: task.taskId, retry: Boolean(retry), opening, at: now,
    ...(queue && !carried ? { wake: queue.wake(member) } : {}), ...(timed ? { timer: true } : {}) });
  emit(state, { type: 'script_call_recorded', call: { key, taskId: task.taskId, cached: false } });
  return true;
}

/** Apply one swarm's decisions in order. A blocked turn keeps the swarm alive even when no slot is free. */
function schedule(state: WorkflowView, found: Survey, holds: ReadonlyMap<string, Situation>, nativeIdKind: (agentKind: string) => NativeIdKind,
  now: number, budget: { turns: number }, wanted: string[]): boolean {
  const { swarm, busy, waiting } = found;
  if (swarm.status !== 'running') return false;
  let changed = false;
  try {
    const { dropped, next } = planTurns(state, found, now);
    if (dropped.length) {
      emit(state, { type: 'swarm_results_seen', swarmId: swarm.id, items: dropped });
      changed = true;
    }
    const occupied = state.tasks.filter(task => BUSY.has(task.status));
    const workspaces = new Set(occupied.map(task => task.workspaceId));
    let slots = state.definition.maxConcurrentWorkers - occupied.length;
    const woken = new Set<string>();
    let active = swarm.members.some(busy);
    for (const member of swarm.members) {
      if (slots <= 0 && active) break;
      const turn = next(member);
      if (!turn) continue;
      active = true;
      if (slots <= 0) break;
      if (waiting.has(member.name) || member.workspace && workspaces.has(member.workspace)) continue;
      if (callCount(state) >= state.script!.maxCalls || !turn.retry && budget.turns <= 0) {
        if (!swarm.members.some(busy)) {
          emit(state, { type: 'swarm_ended', swarmId: swarm.id, stop: 'failed',
            reason: "Swarm ran out of the workflow's agent call budget; raise maxAgents or reduce members and maxTurns" });
          changed = true;
        }
        break;
      }
      changed = true;
      if (!dispatch(state, found, holds, turn, nativeIdKind, now)) continue;
      woken.add(member.name);
      if (member.workspace) workspaces.add(member.workspace);
      if (!turn.retry) budget.turns--;
      slots--;
    }
    if (!active) {
      const outcome = idleOutcome(state, found);
      if (!outcome) return changed;
      emit(state, { type: 'swarm_ended', swarmId: swarm.id, ...outcome });
      return true;
    }
    wanted.push(...wantedWorktrees(found, next, woken));
    return changed;
  } catch (error) {
    emit(state, { type: 'swarm_ended', swarmId: swarm.id, stop: 'failed', reason: error instanceof Error ? error.message : String(error) });
    return true;
  }
}
