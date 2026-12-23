import { availableMessages } from './durable-agents';
import { taskById } from './kernel-state';
import { canTakeTurn, coordinates, hasWakeups, isStaffed, memberBusy, memberState, type MemberState } from './swarm-member';
import { toldSince } from './todos';
import type { AgentView, MemberView, SwarmView, TaskView, WorkflowView } from './types';
import { urgent } from './queue-choice';
import { awaitingClaim, indexQueues, itemsByKey, mayRetry, offerDigest, waitsOn, type QueueStanding, type ItemView } from './work-selection';
/** The swarms of the current run that are running. */
export const running = (state: WorkflowView) => state.status === 'active' && state.script?.status === 'running'
  ? (state.swarms ?? []).filter(swarm => swarm.runId === state.script!.runId && swarm.status === 'running') : [];

interface Offer {
  /** Claimable before any consumer reservations, including work kept for one member. */
  readonly claimable: number;
  readonly claimed: number;
  /** Shared slots exclude assigned work. Unreserved includes assignments still available to their owners. */
  readonly slots: number;
  readonly unreserved: number;
  readonly kept: ReadonlyMap<string, ReadonlySet<ItemView>>;
  standing(): QueueStanding;
  sharedFor(member: MemberView): number;
  wake(member: MemberView): string;
  next(member: MemberView, task?: TaskView): ItemView | undefined;
  reserve(member: MemberView, task?: TaskView): void;
}

function firstOffer(pool: ReadonlySet<ItemView> | undefined, task?: TaskView): ItemView | undefined {
  if (!pool) return;
  for (const item of pool) {
    if (mayRetry(item, task)) return item;
  }
}

/** How one running swarm stands in this pass: who is in a turn, and what each queue has to offer. Reads only. */
export interface Survey {
  agents: ReadonlyMap<string, AgentView>;
  swarm: SwarmView;
  queues: string[];
  work: ReadonlyMap<string, Offer>;
  /** Members waiting for their worktrees cannot start yet. */
  waiting: ReadonlySet<string>;
  busy(member: MemberView): boolean;
  activity(member: MemberView): MemberState;
  unread(member: MemberView): boolean;
  turnsLeft(member: MemberView): boolean;
  hasWork(member: MemberView): boolean;
  /** Whether a member that does the work is at it, or can be woken for something. */
  stirring(member: MemberView): boolean;
}

/**
 * One dispatch pass, across all running swarms. A reservation only limits speculative starts.
 * claim_work still grants the actual item atomically and may return null. Never persist this index.
 */
function offers(state: WorkflowView, queues: readonly string[], waiting?: ReadonlySet<string>) {
  const work = new Map<string, Offer>();
  const reserved = new Set<string>();
  if (!queues.length) return { work, reserved };
  const { queue, global, owner, yieldsLock } = indexQueues(state, undefined, { waiting });
  // A queue waiting for the protected head can progress once it releases these locks.
  for (const key of global?.resources ?? []) reserved.add(key);
  const conflicts = new Map<string, Array<{ pool: Set<ItemView>; item: ItemView }>>();
  for (const name of new Set(queues)) {
    const { items, available, standing, head } = queue(name);
    // A retry owned by a particular peer must be pulled before the next
    // retry becomes available. Repeatedly starting that second peer can
    // use up its entire budget before the first peer has polled.
    const first = available[0];
    const sequential = first && owner(first) && first.handedBack && (first === head || !state.workQueue?.owed && urgent(first));
    const hints = available.filter(job => !yieldsLock(job) && (!sequential || job === first || !job.handedBack));
    const kept = new Map<string, Set<ItemView>>();
    const shared = new Set<ItemView>();
    const order = new Map(available.map((item, index) => [item, index]));
    const holders = hints.map(item => {
      const to = owner(item);
      const pool = to ? kept.get(to) ?? new Set<ItemView>() : shared;
      if (to) kept.set(to, pool);
      pool.add(item);
      // Each resource appears at most once per queue in this snapshot.
      for (const resource of item.resources) {
        let entries = conflicts.get(resource);
        if (!entries) conflicts.set(resource, entries = []);
        entries.push({ pool, item });
      }
      return to;
    });
    // Wakes describe the claimable snapshot, independent of speculative reservations.
    const digests = new Map<string, string>();
    work.set(name, {
      claimable: available.length, kept, standing,
      get claimed() { return items.filter(item => item.status === 'claimed').length; },
      get slots() { return shared.size; },
      sharedFor() { return shared.size; },
      get unreserved() {
        let count = shared.size;
        for (const pool of kept.values()) count += pool.size;
        return count;
      },
      next(member, task) {
        const own = firstOffer(kept.get(member.name), task);
        const first = firstOffer(shared, task);
        if (!own || !first) return own ?? first;
        return order.get(first)! < order.get(own)! ? first : own;
      },
      reserve(member, task) {
        const chosen = this.next(member, task);
        if (!chosen) return;
        if (!shared.delete(chosen)) kept.get(member.name)!.delete(chosen);
        for (const resource of chosen.resources) {
          reserved.add(resource);
          for (const other of conflicts.get(resource)!) other.pool.delete(other.item);
        }
      },
      wake(member) {
        const own = kept.has(member.name) ? member.name : '';
        const cached = digests.get(own);
        if (cached) return cached;
        const digest = offerDigest(hints.filter((_, index) => !holders[index] || holders[index] === own));
        digests.set(own, digest);
        return digest;
      },
    });
  }
  const awaiting = awaitingClaim(state);
  for (const other of state.swarms ?? []) for (const member of other.members) {
    const offer = member.queue && work.get(member.queue);
    // A stopped worker may still occupy a process slot or hold a real
    // claim, but can never act on an outstanding hint.
    if (!offer || !isStaffed(member)) continue;
    const task = taskById(state, member.taskId);
    if (awaiting(task)) offer.reserve(member, task);
  }
  return { work, reserved };
}

export function consumerQueues(swarm: SwarmView): string[] {
  return [...new Set(swarm.members.flatMap(m => m.queue && isStaffed(m) ? [m.queue] : []))];
}

/** One view for dispatch, to-dos and status. Paused groups still have queues to display. */
export function inspectSwarms(state: WorkflowView, now: number, waiting?: ReadonlyMap<SwarmView, ReadonlySet<string>>) {
  const queues = (state.swarms ?? []).filter(s => s.status === 'running').flatMap(consumerQueues);
  const { work, reserved } = offers(state, queues, waiting && new Set([...waiting.values()].flatMap(names => [...names])));
  const agents = new Map((state.agents ?? []).map(agent => [agent.key, agent]));
  const surveys = running(state).map(swarm => survey(state, swarm, now, work, agents, waiting?.get(swarm) ?? new Set()));
  return { work, surveys, progressing: () => progressingQueues(state, surveys, reserved) };
}

function survey(state: WorkflowView, swarm: SwarmView, now: number, work: Survey['work'], agents: Survey['agents'], waiting: ReadonlySet<string>): Survey {
  const busy = (member: MemberView) => memberBusy(state, member);
  const activity = (member: MemberView) => memberState(swarm, member, taskById(state, member.taskId));
  const unread = (member: MemberView) => {
    const agent = agents.get(member.name);
    if (!agent) return false;
    const wait = agent.wait;
    return Boolean(wait?.kind === 'message' && state.mailbox?.receipts.some(r => r.id === wait.receiptId && r.status === 'ready' && !r.turnId))
      || availableMessages(state, agent.agentId).length > 0;
  };
  const turnsLeft = (member: MemberView) => hasWakeups(swarm, member);
  const queues = consumerQueues(swarm);
  const hasWork = (member: MemberView) => {
    const found = member.queue ? work.get(member.queue) : undefined;
    return Boolean(found && found.next(member) && (!member.lastWake || member.lastWake !== found.wake(member)));
  };
  const stirring = (member: MemberView) => {
    const current = activity(member);
    if (!canTakeTurn(current)) return false;
    return current.kind === 'busy' || current.kind === 'retry' || member.wakeAt !== undefined || unread(member) || hasWork(member)
      || toldSince(state, member.name, member.briefedAt ?? 0, now);
  };
  return { swarm, queues, work, waiting, agents, busy, activity, unread, turnsLeft, hasWork, stirring };
}

// Mail and planning turns can occupy every slot without a single pull.
const MAX_NON_WORK_TURNS = 4;

export function dispatchOrder(state: WorkflowView, surveys: readonly Survey[]) {
  const due = (state.workQueue?.turnsWithoutClaim ?? 0) >= MAX_NON_WORK_TURNS;
  const order = new Map((state.workQueue?.items ?? []).map((item, i) => [item, item.position ?? i]));
  type Rank = { rank: number; position?: number; turns: number };
  function prioritize<T extends Rank>(entries: T[]) {
    // Within each rank keep planning and mail in their original slots.
    // Sorting only the pulls also keeps the comparison transitive.
    entries.sort((a, b) => b.rank - a.rank);
    const pulls = entries.filter(entry => entry.position !== undefined)
      .sort((a, b) => b.rank - a.rank || a.position! - b.position! || a.turns - b.turns);
    let next = 0;
    return entries.map(entry => entry.position === undefined ? entry : pulls[next++]!);
  }
  const ranked = surveys.map(found => {
    const members = prioritize(found.swarm.members.map(member => {
      const item = member.queue && found.hasWork(member) && !found.waiting.has(member.name)
        && !found.busy(member) && canTakeTurn(found.activity(member)) ? found.work.get(member.queue)?.next(member) : undefined;
      const review = found.swarm.results?.length && coordinates(found.swarm, member);
      const rank = item && due ? 4 : review ? 3 : item && !state.workQueue?.owed && urgent(item) ? 2
        : item && state.workQueue?.owed ? 1 : 0;
      // One fresh job per pass should still give every responsive peer a
      // chance to poll. This affects hints only, never the grant.
      return { member, rank, position: item ? order.get(item) : undefined, turns: member.turns + Number(Boolean(member.taskId)) };
    }));
    const first = members.find(entry => entry.rank || entry.position !== undefined);
    return { found, members: members.map(entry => entry.member), rank: first?.rank ?? 0, position: first?.position, turns: first?.turns ?? 0 };
  });
  return prioritize(ranked);
}

/**
 * Closing a producer does not stop another swarm from satisfying a dependency or
 * releasing a resource. Propagate only from live work or gates through staffed queues.
 * A cycle with no live source, a failed prerequisite or an absent consumer cannot keep us alive.
 */
function progressingQueues(state: WorkflowView, surveys: readonly Survey[], reserved: ReadonlySet<string>): Set<string> {
  const moving = new Set<string>();
  const staffed = new Set<string>();
  for (const found of surveys) {
    if (found.swarm.status !== 'running') continue;
    for (const member of found.swarm.members) {
      if (!member.queue || !canTakeTurn(found.activity(member))) continue;
      staffed.add(member.queue);
      if (found.stirring(member)) moving.add(member.queue);
    }
  }
  const items = state.workQueue?.items ?? [];
  if (!items.length) return moving;
  const find = itemsByKey(state);
  const occupied = new Set(reserved);
  for (const item of items) if (item.status === 'claimed') {
    moving.add(item.queue ?? 'default');
    for (const resource of item.resources) occupied.add(resource);
  }
  // Walk dependency edges once. A gate or an unrelated active item cannot unblock
  // a job which also needs a failed, held or unstaffed prerequisite.
  const ready: ItemView[] = [];
  const independent: ItemView[] = [];
  const waiting = new Map<string, ItemView[]>();
  const remaining = new Map<ItemView, number>();
  for (const item of items) {
    const name = item.queue ?? 'default';
    if (item.status === 'claimed' || item.status === 'pending' && item.gate) { ready.push(item); continue; }
    if (item.status !== 'pending' || item.hold || !staffed.has(name)) continue;
    const needs = item.dependsOn && waitsOn(state, item, find).map(entry => entry.key);
    if (!needs?.length) {
      independent.push(item);
      if (item.resources.some(key => occupied.has(key))) moving.add(name);
      continue;
    }
    remaining.set(item, needs.length);
    for (const key of needs) {
      const list = waiting.get(key);
      if (list) list.push(item); else waiting.set(key, [item]);
    }
  }
  // Reservation of X can displace an X+Y offer which already excluded a Y-only
  // item in its own queue. Resolve that queue before propagating dependencies.
  for (const item of independent) if (moving.has(item.queue ?? 'default')) ready.push(item);
  for (const item of ready) {
    moving.add(item.queue ?? 'default');
    for (const next of waiting.get(item.key) ?? []) {
      const left = remaining.get(next)! - 1;
      if (!left) ready.push(next); else remaining.set(next, left);
    }
  }
  return moving;
}
