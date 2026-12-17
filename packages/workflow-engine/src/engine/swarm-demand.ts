import { availableMessages } from './durable-agents';
import { taskById } from './kernel-state';
import { canTakeTurn, coordinates, hasWakeups, isStaffed, memberBusy, memberState, type MemberState } from './swarm-member';
import { toldSince } from './todos';
import type { AgentView, MemberView, SwarmView, TaskView, WorkflowView } from './types';
import { AGE_AFTER, awaitingClaim, deferHandoff, handoffRank, indexQueues, itemsByKey, keptFor, needsHandoff, offerDigest, waitingAge, type QueueStanding, type ItemView } from './work-selection';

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

function firstOffer(state: WorkflowView, member: MemberView, pool: ReadonlySet<ItemView> | undefined, task?: TaskView): ItemView | undefined {
  if (!pool) return;
  for (const item of pool) {
    if (!task?.workAttempt?.handedOff.includes(item.id) && !deferHandoff(state, item, member.name)) return item;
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
function offers(state: WorkflowView, queues: readonly string[]) {
  const work = new Map<string, Offer>();
  const reserved = new Set<string>();
  if (!queues.length) return { work, reserved };
  const { queue, draining } = indexQueues(state);
  // These resources become available when live claims in other queues finish.
  for (const key of draining.keys()) reserved.add(key);
  const conflicts = new Map<string, Array<{ pool: Set<ItemView>; item: ItemView }>>();
  for (const name of new Set(queues)) {
    const { items, available, standing } = queue(name);
    const kept = new Map<string, Set<ItemView>>();
    const shared = new Set<ItemView>();
    const returned = new Map<string, ItemView[]>();
    const holders = available.map(item => {
      const to = keptFor(state, item);
      const pool = to ? kept.get(to) ?? new Set<ItemView>() : shared;
      if (to) kept.set(to, pool);
      pool.add(item);
      if (needsHandoff(item)) for (const name of item.handoffOrder ?? []) {
        const list = returned.get(name);
        if (list) list.push(item); else returned.set(name, [item]);
      }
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
      sharedFor(member) {
        let count = shared.size;
        for (const item of returned.get(member.name) ?? []) {
          if (shared.has(item) && deferHandoff(state, item, member.name)) count--;
        }
        return count;
      },
      get unreserved() {
        let count = shared.size;
        for (const pool of kept.values()) count += pool.size;
        return count;
      },
      next(member, task) {
        const own = firstOffer(state, member, kept.get(member.name), task);
        const first = firstOffer(state, member, shared, task);
        if (!own || !first) return own ?? first;
        return waitingAge(state, first) > waitingAge(state, own) ? first : own;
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
        // Handoffs change eligibility as peers enter or leave a turn, even
        // when the queue itself is unchanged. Only stable offers share a digest.
        const stable = !returned.has(member.name);
        const cached = stable && digests.get(own);
        if (cached) return cached;
        const offered = available.filter((item, index) => (!holders[index] || holders[index] === own)
          && (stable || !deferHandoff(state, item, member.name)));
        const digest = offerDigest(offered);
        if (stable) digests.set(own, digest);
        return digest;
      },
    });
  }
  const awaiting = awaitingClaim(state);
  for (const other of state.swarms ?? []) for (const member of other.members) {
    const offer = member.queue && work.get(member.queue);
    if (!offer) continue;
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
  const { work, reserved } = offers(state, queues);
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

/**
 * Age has to win before reserving a worker slot or a resource, not only inside claim_work.
 * A failed attempt also gives peers a chance. Keep roster order on ties. This orders
 * candidates only: each turn is still checked against live demand at dispatch.
 */
export function dispatchOrder(state: WorkflowView, surveys: readonly Survey[]) {
  // Mail and planning can monopolize the last slot without ever advancing the grant clock.
  const due = (state.workQueue?.turnsWithoutClaim ?? 0) >= AGE_AFTER;
  // Rotate per item first. Use the most recent actual grant to break ties
  // among peers that have not yet tried this item, even across swarms.
  type Rank = { age: number; due: boolean; rank: number; returned: number; lastGrant: number };
  const compare = (a?: Rank, b?: Rank) => (b?.age ?? 0) - (a?.age ?? 0)
    || Number(Boolean(b?.due)) - Number(Boolean(a?.due)) || (b?.rank ?? 0) - (a?.rank ?? 0)
    || (a?.returned ?? 0) - (b?.returned ?? 0) || (a?.lastGrant ?? 0) - (b?.lastGrant ?? 0);
  const ranked = surveys.map(found => {
    const members = found.swarm.members.map(member => {
      const item = member.queue ? found.work.get(member.queue)?.next(member) : undefined;
      const age = item ? waitingAge(state, item) : 0;
      const handoff = item && needsHandoff(item) && item.handedBack?.by !== member.name;
      if (item && (age || handoff || due) && !found.waiting.has(member.name)
        && !found.busy(member) && canTakeTurn(found.activity(member)) && found.hasWork(member)) {
        return { member, age, due, rank: handoff ? 1 : 0, returned: handoff ? handoffRank(item, member.name) : 0,
          lastGrant: handoff ? found.agents.get(member.name)?.lastGrant ?? 0 : 0 };
      }
      // A handoff must not repeatedly take the last slot from its planner.
      const review = found.swarm.results?.length && coordinates(found.swarm, member);
      return { member, age: 0, due: false, rank: review ? 2 : 0, returned: 0, lastGrant: 0 };
    });
    members.sort(compare);
    return { found, members: members.map(entry => entry.member), first: members[0] };
  });
  return ranked.sort((a, b) => compare(a.first, b.first));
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
    const needs = item.dependsOn?.filter(key => find(key)?.status !== 'completed');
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
