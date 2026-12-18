import { workflowDigest } from './digest';
import { archivedRecord, taskById, workItemByKey } from './kernel-state';
import { admission, canTakeTurn, inRunningSwarm, MEMBER_BUSY, memberState } from './swarm-member';
import type { Immutable, TaskView, WorkflowView, WorkflowWorkItem, WorktreeStanding } from './types';
import { consumes } from './work-routing';

export type ItemView = Immutable<WorkflowWorkItem>;

export interface ClaimContext {
  worktree?: (id: string) => WorktreeStanding;
  remaining?: () => number;
}

/**
 * Looks items up by key, for a pass over many items: the ones in the state through one index instead of a search
 * each, the archived ones as they are asked for.
 */
export function itemsByKey(state: WorkflowView): (key: string) => ItemView | undefined {
  const index = new Map((state.workQueue?.items ?? []).map(item => [item.key, item]));
  return key => index.get(key) ?? archivedRecord<WorkflowWorkItem>(state, 'workItem', { key });
}

/** The dependencies an item still waits on, each with how it stands. */
export function waitsOn(state: WorkflowView, item: ItemView, find: (key: string) => ItemView | undefined = key => workItemByKey(state, key)): Array<{ key: string; status: string }> {
  return (item.dependsOn ?? []).flatMap(key => { const status = find(key)?.status ?? 'missing'; return status === 'completed' ? [] : [{ key, status }]; });
}

/**
 * The dependency that, as things stand, will never be completed: one that was cancelled, or that failed and has no
 * attempt left. What waits on it is never handed out until someone who plans it replaces the dependency, retries it
 * or changes what the item waits on.
 */
export const deadDependency = (waits: ReadonlyArray<{ key: string; status: string }>) => waits.find(entry => entry.status !== 'pending' && entry.status !== 'claimed');

/**
 * How the pending items of a queue (of every queue, without a name) stand: `blocked` are the items of work nobody can
 * claim now, of which `onHold` were set aside (`heldReady` of them with nothing else in their way) and `stuck` wait on
 * a dependency that will never be completed; `gates` are the conditions nobody has declared met.
 */
export interface QueueStanding {
  claimable: number; blocked: number; onHold: number; heldReady: number; stuck: number; gates: number;
}

function queueStanding(state: WorkflowView, items: readonly ItemView[], find: ReturnType<typeof itemsByKey>, claimable: number): QueueStanding {
  const standing = { claimable, blocked: 0, onHold: 0, heldReady: 0, stuck: 0, gates: 0 };
  for (const item of items) {
    if (item.status !== 'pending') continue;
    const waits = item.dependsOn?.length ? waitsOn(state, item, find) : [];
    if (deadDependency(waits)) standing.stuck++;
    if (item.gate) { standing.gates++; continue; }
    standing.blocked++;
    if (item.hold) { standing.onHold++; if (!waits.length) standing.heldReady++; }
  }
  standing.blocked -= standing.claimable;
  return standing;
}

/** The member an item is kept for: its assignee, while that member can still take work from the item's queue. */
export function keptFor(state: WorkflowView, item: ItemView): string | undefined {
  return item.assignee && consumes(state, item.assignee, item.queue ?? 'default') ? item.assignee : undefined;
}

/** A dispatched consumer still on its way to claim work can use a resource before the next pass. */
export function awaitingClaim(state: WorkflowView) {
  const claiming = new Set((state.workQueue?.claims ?? []).flatMap(claim => claim.status === 'active' && !claim.landing ? [claim.taskId] : []));
  return (task: TaskView | undefined) => Boolean(task && MEMBER_BUSY.has(task.status) && !task.consumerMessageTurn && !claiming.has(task.taskId));
}

export const AGE_AFTER = 4;

export function needsHandoff(item: ItemView): boolean {
  return Boolean(item.handedBack && item.handoffOrder?.length);
}

/** Untried consumers first, then the least recent to hand this particular job back. */
export function handoffRank(item: ItemView, member: string): number {
  return (item.handoffOrder?.indexOf(member) ?? -1) + 1;
}

/**
 * Dispatch order alone cannot control the order of claim requests. Yield to a
 * better placed peer only while it has a live consumer turn. A lone worker can retry.
 */
export function deferHandoff(state: WorkflowView, item: ItemView, member: string | undefined): boolean {
  if (!member || !needsHandoff(item)) return false;
  const rank = handoffRank(item, member);
  if (!rank) return false;
  for (const group of state.swarms ?? []) for (const peer of group.members) {
    if (peer.name === member || peer.queue !== (item.queue ?? 'default') || !inRunningSwarm(group, peer, state.script?.runId)) continue;
    const task = taskById(state, peer.taskId);
    if (task && (task.status === 'queued' || task.status === 'starting' || task.status === 'running')
      && !task.consumerMessageTurn && !task.workAttempt?.handedOff.includes(item.id)
      && handoffRank(item, peer.name) < rank) return true;
  }
  return false;
}

export function offerDigest(offered: readonly ItemView[]): string {
  return workflowDigest(offered.map(item => ({ id: item.id, generation: item.generation, revision: item.revision ?? 0 })));
}

/**
 * After four other grants, oldest waiting work wins over priority and assignment preference.
 * Compare logical grant counts, so the ordering survives a restart and simultaneous arrivals.
 */
export function waitingAge(state: WorkflowView, item: ItemView): number {
  const grants = (state.workQueue?.grants ?? 0) - (item.waitingSince ?? 0);
  return grants >= AGE_AFTER ? grants : 0;
}

function staffedQueues(state: WorkflowView): Set<string> {
  const staffed = new Set<string>();
  for (const swarm of state.swarms ?? []) for (const member of swarm.members) {
    if (member.queue && inRunningSwarm(swarm, member, state.script?.runId)
      && canTakeTurn(memberState(swarm, member, taskById(state, member.taskId)))) staffed.add(member.queue);
  }
  return staffed;
}

/**
 * Alternating grants of X and Y can starve an old request for both indefinitely.
 * Let real claims drain together. Only younger contenders yield, and only while
 * another resource is actually held. No partial locks survive the snapshot.
 */
function drainingResources(state: WorkflowView, occupied: ReadonlySet<string>, find: ReturnType<typeof itemsByKey>) {
  const draining = new Map<string, number>();
  if (!occupied.size || (state.workQueue?.grants ?? 0) < AGE_AFTER) return draining;
  let staffed: Set<string> | undefined;
  for (const item of state.workQueue?.items ?? []) {
    if (item.status !== 'pending' || item.resources.length < 2 || item.hold || item.gate) continue;
    const age = waitingAge(state, item);
    if (!age || !item.resources.some(key => occupied.has(key)) || item.dependsOn?.some(key => find(key)?.status !== 'completed')) continue;
    staffed ??= staffedQueues(state);
    if (!staffed.has(item.queue ?? 'default')) continue;
    for (const key of item.resources) if (!occupied.has(key)) draining.set(key, Math.max(age, draining.get(key) ?? 0));
  }
  return draining;
}

/**
 * One read of the queues, valid until work changes. Active claims and draining resources span all queues.
 * Speculative reservations are local to the selection (one queue, or all for an unfiltered work_status).
 */
export function indexQueues(state: WorkflowView) {
  const all = state.workQueue?.items ?? [];
  const find = itemsByKey(state);
  const occupied = new Set<string>();
  const queues = new Map<string, ItemView[]>();
  for (const item of all) {
    if (item.status === 'claimed') for (const resource of item.resources) occupied.add(resource);
    const name = item.queue ?? 'default';
    const group = queues.get(name);
    if (group) group.push(item); else queues.set(name, [item]);
  }
  const draining = drainingResources(state, occupied, find);
  function queue(name?: string, excluded?: ReadonlySet<string>) {
    const items = name === undefined ? all : queues.get(name) ?? [];
    const pending = items.filter(item => item.status === 'pending' && !item.gate && !item.hold);
    const reserved = new Set<string>();
    const available = pending.sort((a, b) => waitingAge(state, b) - waitingAge(state, a) || (b.priority ?? 0) - (a.priority ?? 0)).filter(item => {
      if (excluded?.has(item.id)) return false;
      if (item.dependsOn?.some(key => find(key)?.status !== 'completed')
        || item.resources.some(key => occupied.has(key) || reserved.has(key) || (draining.get(key) ?? 0) > waitingAge(state, item))) return false;
      for (const key of item.resources) reserved.add(key);
      return true;
    });
    let counts: QueueStanding | undefined;
    return { items, available, standing: () => counts ??= queueStanding(state, items, find, available.length) };
  }
  return { queue, draining };
}

export function availableWork(state: WorkflowView, name?: string): ItemView[] {
  return indexQueues(state).queue(name).available;
}

/**
 * Select the oldest overdue item first. Otherwise prefer assignments, then priority,
 * leaving work voluntarily returned by this attempt until its other work is done.
 */
export function nextWork(state: WorkflowView, caller: TaskView, name: string, member: string | undefined, attemptId: string, context?: ClaimContext): ItemView | undefined {
  const { queue } = indexQueues(state);
  const excluded = caller.workAttempt?.handedOff;
  const open = queue(name, excluded?.length ? new Set(excluded) : undefined).available.filter(item => {
    const kept = keptFor(state, item);
    return (!kept || kept === member) && !deferHandoff(state, item, member);
  });
  if (!member || !open.length) return open[0];
  const rank = (item: ItemView) => (item.handedBack?.by === member && item.handedBack.attempt === attemptId ? 2 : 0) + (item.assignee === member ? 0 : 1);
  const next = open.sort((a, b) => waitingAge(state, b) - waitingAge(state, a) || rank(a) - rank(b))[0]!;
  // A consumer can make many claims in one turn. New arrivals can keep it
  // busy until a job it handed back ages to the front again. Give a better
  // placed peer a turn before this consumer resets that job's waiting age.
  if (!state.swarms?.length) return next;
  const first = !caller.workAttempt;
  if (first && !next.resources.length) return next;
  const returning = !first && needsHandoff(next) ? handoffRank(next, member) : 0;
  const age = waitingAge(state, next);
  if (!returning && ((state.workQueue?.grants ?? 0) < AGE_AFTER || age === state.workQueue?.grants)) return next;
  const workspace = caller.workspaceId;
  let capacity: ReturnType<typeof admission> | undefined;
  const full = state.tasks.filter(t => MEMBER_BUSY.has(t.status)).length >= state.definition.maxConcurrentWorkers;
  const checked = new Map<string, ItemView[]>();
  let awaiting: ReturnType<typeof awaitingClaim> | undefined;
  for (const group of state.swarms) for (const peer of group.members) {
    if (!peer.queue || peer.name === member || !inRunningSwarm(group, peer, state.script?.runId)) continue;
    const task = taskById(state, peer.taskId);
    const current = memberState(group, peer, task);
    if (!canTakeTurn(current) || (first && current.kind !== 'busy')) continue;
    const blocks = current.kind !== 'busy' && (full || (workspace && workspace === peer.workspace));
    const betterPeer = returning > 0 && current.kind !== 'busy' && peer.queue === name && handoffRank(next, peer.name) < returning;
    if (!betterPeer && !blocks && !next.resources.length) continue;
    let offered = checked.get(peer.queue);
    if (!offered) {
      offered = queue(peer.queue).available;
      checked.set(peer.queue, offered);
    }
    // Offers are sorted by age. The same queue may have hundreds of peers.
    if (!offered[0] || (!betterPeer && waitingAge(state, offered[0]) <= age)) continue;
    const eligible = (item: ItemView) => !task?.workAttempt?.handedOff.includes(item.id)
      && !deferHandoff(state, item, peer.name) && (item.assignee === peer.name || !keptFor(state, item));
    const handoff = betterPeer && offered.includes(next) && eligible(next);
    if (!handoff && !offered.some(item => waitingAge(state, item) > age && eligible(item)
      && (blocks || item.resources.some(key => next.resources.includes(key))))) continue;
    // A dispatched peer already owns its slot. Only a competing resource can delay its claim.
    if (current.kind === 'busy') {
      awaiting ??= awaitingClaim(state);
      if (task?.status !== 'cancelling' && task?.status !== 'waiting_workflow' && awaiting(task)) return;
      continue;
    }
    // Yield only for a peer that can start once this turn releases its slot and workspace.
    const retry = current.kind === 'retry' ? current.task : undefined;
    if (!retry && peer.lastWake && peer.lastWake === offerDigest(offered.filter(eligible))) continue;
    capacity ??= admission(state, context?.remaining?.() ?? Infinity, caller);
    const waiting = Boolean(peer.workspace && context?.worktree && context.worktree(peer.workspace) !== 'ready');
    const action = capacity.check({ member: peer, retry }, waiting);
    if (action === 'record' || action === 'reuse') return;
  }
  return next;
}
