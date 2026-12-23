import { choose, disjoint, retryTurn, urgent } from './queue-choice';
import { workflowDigest } from './digest';
import { archivedRecord, taskById, workItemByKey } from './kernel-state';
import { admission, canTakeTurn, inRunningSwarm, MEMBER_BUSY, memberState } from './swarm-member';
import type { Immutable, TaskView, WorkflowView, WorkflowWorkItem, WorktreeStanding } from './types';
import { consumes } from './work-routing';

export type ItemView = Immutable<WorkflowWorkItem>;

export interface ClaimContext {
  worktree?: (id: string) => WorktreeStanding;
  remaining?: () => number;
  waiting?: ReadonlySet<string>;
}

/**
 * Looks items up by key, for a pass over many items: the ones in the state through one index instead of a search
 * each, the archived ones as they are asked for.
 */
export function itemsByKey(state: WorkflowView): (key: string) => ItemView | undefined {
  const index = new Map((state.workQueue?.items ?? []).map(item => [item.key, item]));
  return key => index.get(key) ?? archivedRecord<WorkflowWorkItem>(state, 'workItem', { key });
}

/** Old snapshots can still name a predecessor. A broken or cyclic chain cannot satisfy a dependency. */
export function workDependency(state: WorkflowView, key: string, find: (key: string) => ItemView | undefined = key => workItemByKey(state, key)): ItemView | undefined {
  let item = find(key);
  if (item?.supersededBy === undefined) return item;
  const seen = new Set<string>();
  while (item?.supersededBy !== undefined) {
    if (seen.has(item.key)) return undefined;
    seen.add(item.key);
    item = find(item.supersededBy);
  }
  return item;
}

/** The dependencies an item still waits on, each with how it stands. */
export function waitsOn(state: WorkflowView, item: ItemView, find: (key: string) => ItemView | undefined = key => workItemByKey(state, key)): Array<{ key: string; status: string }> {
  return (item.dependsOn ?? []).flatMap(key => {
    const dependency = workDependency(state, key, find);
    return dependency?.status === 'completed' ? [] : [{ key: dependency?.key ?? key, status: dependency?.status ?? 'missing' }];
  });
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


export function offerDigest(offered: readonly ItemView[]): string {
  return workflowDigest(offered.map(item => ({ id: item.id, generation: item.generation, revision: item.revision ?? 0 })));
}

/** One snapshot per pull or dispatch pass. A hint reserves neither a job nor a retry turn. */
export function indexQueues(state: WorkflowView, caller?: TaskView, context?: ClaimContext) {
  const all = state.workQueue?.items ?? [];
  const find = itemsByKey(state);
  const occupied = new Set<string>();
  const queues = new Map<string, ItemView[]>();
  const positions = new Map<ItemView, number>();
  for (const [index, item] of all.entries()) {
    positions.set(item, item.position ?? index);
    if (item.status === 'claimed') for (const resource of item.resources) occupied.add(resource);
    const name = item.queue ?? 'default';
    const group = queues.get(name);
    if (group) group.push(item); else queues.set(name, [item]);
  }
  const busy = new Set((state.workQueue?.claims ?? []).flatMap(c => c.status === 'active' && !c.landing ? [c.agentId] : []));
  const rings = new Map<string, string[]>();
  const responsive = new Set<string>();
  const contending = new Set<string>();
  const holders = new Set<string>();
  const staffed = new Set<string>();
  const yielding = new Set<string>();
  const full = caller && state.tasks.filter(t => MEMBER_BUSY.has(t.status)).length >= state.definition.maxConcurrentWorkers;
  const capacity = caller && admission(state, context?.remaining?.() ?? Infinity, caller);
  for (const swarm of state.swarms ?? []) for (const peer of swarm.members) {
    if (!peer.queue) continue;
    const ring = rings.get(peer.queue) ?? [];
    ring.push(peer.name);
    rings.set(peer.queue, ring);
    if (!inRunningSwarm(swarm, peer, state.script?.runId)) continue;
    const task = taskById(state, peer.taskId);
    const current = memberState(swarm, peer, task);
    if (!canTakeTurn(current)) continue;
    if (task?.agentId && busy.has(task.agentId)) holders.add(peer.name);
    if (current.kind === 'busy') {
      // Mail does not reserve an offer, but the worker can still poll and
      // can even hold a grant. Its dispatch reason cannot erase its turn.
      if (task !== caller && (task?.status === 'cancelling' || task?.status === 'waiting_workflow')) continue;
    } else {
      if (context?.waiting?.has(peer.name) || peer.lastWake && current.kind !== 'retry') continue;
      if (capacity) {
        const waiting = Boolean(peer.workspace && context?.worktree && context.worktree(peer.workspace) !== 'ready');
        const action = capacity.check({ member: peer, retry: current.kind === 'retry' ? current.task : undefined }, waiting);
        if (waiting || action === 'exhausted') continue;
        // A ready worker waiting for someone else's slot or workspace
        // still competes for the global head. Otherwise that other caller
        // can clear protection every time it refills its own queue.
        if (action === 'wait') {
          staffed.add(peer.queue);
          contending.add(peer.name);
          continue;
        }
        if (full || peer.workspace && peer.workspace === caller?.workspaceId) yielding.add(peer.queue);
      }
    }
    staffed.add(peer.queue);
    // A hint may wake a cold peer, but only the calling worker has just
    // established contact. Join and restart alone confer no retry turn.
    if (!caller || !peer.needsPoll || task === caller) responsive.add(peer.name);
  }
  const owners = new Map<ItemView, string | undefined>();
  function owner(item: ItemView) {
    if (!owners.has(item)) {
      const last = item.handedBack?.by;
      const ring = rings.get(item.queue ?? 'default');
      const turn = last && ring && retryTurn(ring, last, name => responsive.has(name));
      owners.set(item, turn || keptFor(state, item));
    }
    return owners.get(item);
  }
  const ready = all.filter(item => item.status === 'pending' && !item.gate && !item.hold
    && !item.dependsOn?.some(key => workDependency(state, key, find)?.status !== 'completed')).sort((a, b) => positions.get(a)! - positions.get(b)!);
  const unlocked = (item: ItemView) => !item.resources.some(key => occupied.has(key));
  const pool = (item: ItemView) => unlocked(item) && !holders.has(owner(item) ?? '');
  const owed = Boolean(state.workQueue?.owed);
  const global = ready.find(item => {
    if (!staffed.has(item.queue ?? 'default')) return false;
    const worker = owner(item);
    return !worker || responsive.has(worker) || contending.has(worker);
  });
  // Named queues share locks. Drain the oldest staffed request even when it needs several locks at once.
  const draining = new Set<string>();
  if (global && !pool(global)) for (const key of global.resources) draining.add(key);
  function queue(name?: string) {
    const items = name === undefined ? all : queues.get(name) ?? [];
    const line = name === undefined ? ready : ready.filter(item => (item.queue ?? 'default') === name);
    const foreign = global && name !== undefined && (global.queue ?? 'default') !== name;
    const free = (item: ItemView) => pool(item) && (!foreign || !item.resources.some(key => draining.has(key))
      || !owed && urgent(item));
    const pick = (mine: (item: ItemView) => boolean) => choose(line, owed, free, mine);
    // Estimate parallel starts after the first choice. These speculative locks never affect a pull.
    const first = pick(() => true);
    const available: ItemView[] = [];
    if (first) {
      available.push(first);
      const reserved = new Set(first.resources);
      if (line[0] && !free(line[0])) for (const key of line[0].resources) reserved.add(key);
      for (const item of line) if (item !== first && free(item) && !item.resources.some(key => reserved.has(key))) {
        available.push(item);
        for (const key of item.resources) reserved.add(key);
      }
    }
    let counts: QueueStanding | undefined;
    return { items, available, pick, head: line[0], standing: () => counts ??= queueStanding(state, items, find, available.length) };
  }
  // An in-flight hint for a younger queue cannot reserve a lock that
  // its next pull would have to yield to an older queue.
  const yieldsLock = (job: ItemView) => global && (global.queue ?? 'default') !== (job.queue ?? 'default')
    && positions.get(global)! < positions.get(job)! && (owed || !urgent(job)) && !disjoint(job, global);
  return { queue, owner, global, yielding, positions, yieldsLock, available: (item: ItemView) => ready.includes(item) && unlocked(item) };
}

export function availableWork(state: WorkflowView, name?: string): ItemView[] {
  return indexQueues(state).queue(name).available;
}

// maxAttempts and fail_work(retry: false) require a fresh attempt when
// the ring would otherwise return immediately to the same execution.
export function mayRetry(item: ItemView, task?: TaskView) {
  return !item.handedBack?.failed || item.handedBack.attempt !== task?.attempts.at(-1)?.attemptId;
}

export function nextWork(state: WorkflowView, caller: TaskView, name: string, member: string | undefined, context?: ClaimContext) {
  const { queue, owner, global, yielding, positions, yieldsLock } = indexQueues(state, caller, context);
  const { pick, head } = queue(name);
  const item = pick(job => (!owner(job) || owner(job) === member) && mayRetry(job, caller));
  if (!item || yieldsLock(item)) return;
  // A long turn must release the last slot or a shared workspace for older work in another queue.
  if (global && positions.get(global)! < positions.get(item)! && (global.queue ?? 'default') !== name
    && (state.workQueue?.owed || !urgent(item)) && queue(global.queue ?? 'default').available.includes(global)
    && caller.tookWork && yielding.has(global.queue ?? 'default')) return;
  return { item, bypass: item !== (global ?? head) };
}
