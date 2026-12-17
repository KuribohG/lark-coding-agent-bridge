import { openAsksOf } from './asks';
import { boardNews } from './board';
import { checkpoint, receiveMessages, scheduleMemberTurn } from './durable-agents';
import { readArtifact } from './kernel-state';
import { emit, readText } from './kernel-store';
import { openingPrompt, turnBrief, type BriefFacts } from './swarm-brief';
import { plansQueue, queueLead, takesTurns, turnCount } from './swarm';
import { failMember, settleMembers } from './swarm-lifecycle';
import { admission, coordinates, isStaffed } from './swarm-member';
import { idleOutcome, keptClaim, offers, planTurns, progressingQueues, running, survey, type Survey, type Turn } from './swarm-schedule';
import { situations } from './swarm-situations';
import { clearTodos, deferredOf, reconcileTodos, type Situation, todosOf } from './todos';
import { answersShown } from './turn-mail';
import { workFlow, workItem } from './work-queue';
import type { MemberView, NativeIdKind, WorkflowView, WorktreeStanding } from './types';

/** The results one turn of a lead is handed; what is left over waits for its next turn, which it also wakes. */
const RESULTS_PER_TURN = 48;

/** Schedules the turns of every running swarm, keeps the to-dos in step and settles the swarms with nothing left to do. Returns whether anything changed. */
export function pumpSwarms(state: WorkflowView, nativeIdKind: (agentKind: string) => NativeIdKind, now: number, additionalTurnsAllowed = Infinity,
  worktree?: (workspaceId: string) => WorktreeStanding, first?: (workspaceIds: string[]) => void): boolean {
  if (state.status !== 'active') return false;
  // A script that has ended leaves nothing for anyone to see to. One that is paused or about to run again keeps its
  // to-dos, with who was told of them and when.
  if (state.script?.status !== 'running') return state.script !== undefined && ['result_ready', 'failed'].includes(state.script.status) && clearTodos(state, now);
  let changed = false;
  const ready = new Map<Survey['swarm'], ReadonlySet<string>>();
  for (const swarm of running(state)) {
    try {
      const { waiting, changed: settled } = settleMembers(state, swarm, worktree);
      changed = settled || changed;
      ready.set(swarm, waiting);
    } catch (error) {
      emit(state, { type: 'swarm_ended', swarmId: swarm.id, stop: 'failed', reason: error instanceof Error ? error.message : String(error) });
      changed = true;
    }
  }
  const queues = [...ready.keys()].flatMap(s => s.members.flatMap(m => m.queue && isStaffed(m) ? [m.queue] : []));
  let demand = offers(state, queues);
  const inspect = () => [...ready].map(([swarm, waiting]) => survey(state, swarm, now, waiting, demand.work));
  let surveys = inspect();
  // Clearing an assignment changes who can claim the item. Rebuild once, only on that path.
  let passed = false;
  for (const found of surveys) passed = passUp(state, found, now) || passed;
  if (passed) {
    changed = true;
    demand = offers(state, queues);
    surveys = inspect();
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
  const pass: DispatchPass = { capacity: admission(state), turns: additionalTurnsAllowed, idle: [], prepare: [] };
  for (const found of surveys) changed = schedule(state, found, holds, nativeIdKind, now, pass) || changed;
  const { idle, prepare } = pass;
  // Observe every dispatch before deciding that another swarm has no way to make progress.
  if (idle.length) {
    const moving = progressingQueues(state, surveys, demand.reserved);
    for (const found of idle) {
      const outcome = idleOutcome(state, found, moving);
      if (!outcome) continue;
      emit(state, { type: 'swarm_ended', swarmId: found.swarm.id, ...outcome });
      changed = true;
    }
  }
  // Preparing a worktree must never take the last item from a ready member of a later swarm.
  const wanted: string[] = [];
  for (const { swarm, select } of prepare) {
    try { wanted.push(...select()); }
    catch (error) {
      emit(state, { type: 'swarm_ended', swarmId: swarm.id, stop: 'failed', reason: error instanceof Error ? error.message : String(error) });
      changed = true;
    }
  }
  // Told on every pass, so the order follows the work as it is enqueued, claimed and finished.
  if (worktree && surveys.some(found => found.swarm.members.some(member => member.workspace))) first?.(wanted);
  return changed;
}

/**
 * A member that was woken for an item kept for it and ended that turn without taking it has passed it up: the item
 * returns to the whole queue instead of waiting for a member that will not be woken for the same work twice.
 */
function passUp(state: WorkflowView, { swarm, work, busy }: Survey, now: number): boolean {
  const passed = swarm.members.flatMap(member => {
    const found = member.queue && !busy(member) && !member.retryPending && member.lastWake !== undefined ? work.get(member.queue) : undefined;
    const own = found?.kept.get(member.name);
    return found && own?.size && member.lastWake === found.wake(member) ? [...own] : [];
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
function standing(state: WorkflowView, { swarm, queues, work, waiting, busy, activity }: Survey, member: MemberView, now: number): string | undefined {
  if (!coordinates(swarm, member)) return;
  return queues.filter(name => plansQueue(swarm, member, name)).map(name => {
    const consumers = swarm.members.filter(other => other.queue === name && isStaffed(other));
    const idle = consumers.filter(other => !busy(other));
    const capped = idle.filter(other => activity(other).kind === 'max_turns').length;
    const lead = queueLead(swarm, name);
    const own = lead === member ? undefined : lead;
    const { slots, kept, standing } = work.get(name)!;
    const held = [...kept.values()].reduce((total, items) => total + items.size, 0);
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
  accepted: (turn: Turn) => boolean, recorded: boolean, nativeIdKind: (agentKind: string) => NativeIdKind, now: number): boolean {
  const { swarm } = found;
  const { member, retry, opening, timed, receive, wake } = turn;
  const key = retry ? retry.scriptKey! : `@swarm/${swarm.id}/${turnCount(swarm)}`;
  const shown = retry ? undefined : facts(state, found, holds, turn, now);
  const prompt = retry ? readText(state, retry.objective) : (opening ? openingPrompt : turnBrief)(state, swarm, member, shown!);
  // A move changes future turns. The unfinished turn's digest includes its original role, even if absent.
  const role = retry ? retry.roleLabel : member.role;
  const call = { key, member: member.name, prompt,
    ...(role ? { role } : {}),
    ...(state.script?.readOnly ? { readOnly: true } : {}),
    ...(member.workflowTool ? { workflowTool: true } : {}), ...(member.workspace ? { workspace: member.workspace } : {}),
    output: 'text' as const, selection: { agentKind: member.execution.agentKind, ...member.execution.modelSettings } };
  let task;
  try {
    // A failed dispatch can leave a ready receipt without advancing turnCount. The next member
    // must not reuse its key. scheduleMemberTurn attaches the original receipt on revival.
    if (receive && !turn.agent?.wait) receiveMessages(state, member.name, key + '/inbox/' + member.name);
    if (recorded && retry) {
      // Same-run revival was deferred by admission. Its original call is still the member cursor.
      emit(state, { type: 'task_requeued', taskId: retry.taskId, runId: state.script!.runId });
      task = retry;
    } else ({ task } = scheduleMemberTurn(state, call, member.execution, nativeIdKind(member.execution.agentKind)));
  } catch (error) {
    failMember(state, swarm, member, 'cannot be scheduled: ' + (error instanceof Error ? error.message : String(error)));
    return false;
  }
  if (shown?.results.length) emit(state, { type: 'swarm_results_seen', swarmId: swarm.id, items: shown.results.map(entry => entry.item.id) });
  if (accepted(turn) && !task.consumerMessageTurn) emit(state, { type: 'task_message_turn_marked', taskId: task.taskId });
  emit(state, { type: 'swarm_turn_scheduled', swarmId: swarm.id, member: member.name, key, taskId: task.taskId, retry: Boolean(retry), opening, at: now,
    ...(wake ? { wake: wake() } : {}), ...(timed ? { timer: true } : {}) });
  if (!recorded) emit(state, { type: 'script_call_recorded', call: { key, taskId: task.taskId, cached: false } });
  return true;
}

interface DispatchPass {
  capacity: ReturnType<typeof admission>;
  turns: number;
  idle: Survey[];
  prepare: Array<{ swarm: Survey['swarm']; select: () => string[] }>;
}

/** Apply one swarm's decisions in order. A blocked turn keeps the swarm alive even when no slot is free. */
function schedule(state: WorkflowView, found: Survey, holds: ReadonlyMap<string, Situation>, nativeIdKind: (agentKind: string) => NativeIdKind,
  now: number, pass: DispatchPass): boolean {
  const { swarm, busy, waiting } = found;
  if (swarm.status !== 'running') return false;
  let changed = false;
  try {
    const selection = planTurns(state, found, now);
    const { dropped } = selection;
    if (dropped.length) {
      emit(state, { type: 'swarm_results_seen', swarmId: swarm.id, items: dropped });
      changed = true;
    }
    const { capacity } = pass;
    let exhausted = false, deferred = false;
    const woken = new Set<string>();
    let active = swarm.members.some(busy);
    for (const member of swarm.members) {
      if (capacity.full() && active) break;
      const turn = selection.next(member);
      if (!turn) continue;
      active = true;
      if (capacity.full()) break;
      const recorded = capacity.recorded(turn.retry);
      if ((!recorded && capacity.atLimit()) || (!turn.retry && pass.turns <= 0)) {
        exhausted = true;
        continue; // A later retry may already own the call or need no new tree task.
      }
      if (waiting.has(member.name) || capacity.occupied(member)) {
        deferred = true;
        continue;
      }
      changed = true;
      if (!dispatch(state, found, holds, turn, selection.accepted, recorded, nativeIdKind, now)) continue;
      woken.add(member.name);
      capacity.take(member);
      if (!turn.retry) pass.turns--;
    }
    if (exhausted && !deferred && !swarm.members.some(busy)) {
      emit(state, { type: 'swarm_ended', swarmId: swarm.id, stop: 'failed',
        reason: "Swarm ran out of the workflow's agent call budget; raise maxAgents or reduce members and maxTurns" });
      return true;
    }
    if (!active) pass.idle.push(found);
    else if (waiting.size) pass.prepare.push({ swarm, select: () => selection.wanted(woken) });
    return changed;
  } catch (error) {
    emit(state, { type: 'swarm_ended', swarmId: swarm.id, stop: 'failed', reason: error instanceof Error ? error.message : String(error) });
    return true;
  }
}
