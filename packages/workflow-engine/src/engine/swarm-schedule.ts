import { workflowDigest } from './digest';
import { availableMessages } from './durable-agents';
import { taskById } from './kernel-state';
import { chainAbove, plannedBy, type ItemView } from './swarm';
import { canTakeTurn, coordinates, hasWakeups, isStaffed, MEMBER_BUSY, memberBusy, memberState, type MemberState } from './swarm-member';
import { toldSince } from './todos';
import type { AgentView, MemberView, SwarmView, TaskView, WorkflowSwarm, WorkflowView } from './types';
import { indexQueues, itemsByKey, keptFor, type QueueStanding, submittedWork, unfinishedWork, workItem } from './work-queue';
import { queueControl } from './work-routing';

/**
 * Scheduling reads the live workflow without writing events. Queue demand is shared across a pass. A successful
 * dispatch changes both demand and the live tasks, so decide one turn at a time, in roster order.
 */

/**
 * While other members are working, the results a lead is owed are gathered and it is woken for them at most once per
 * this gap after its last turn: half a minute per member, ten minutes at most. A lead is otherwise woken per result,
 * and in a large swarm that is one turn of the most expensive member for every item.
 */
const LEAD_GAP_PER_MEMBER_MS = 30_000;
const LEAD_GAP_MAX_MS = 10 * 60_000;

/** The swarms of the current run that are running. */
export const running = (state: WorkflowView) => state.status === 'active' && state.script?.status === 'running'
  ? (state.swarms ?? []).filter(swarm => swarm.runId === state.script!.runId && swarm.status === 'running') : [];

interface Offer {
  /** Claimable before any consumer reservations, including work kept for one member. */
  readonly claimable: number;
  readonly slots: number;
  readonly kept: ReadonlyMap<string, ReadonlySet<ItemView>>;
  standing(): QueueStanding;
  wake(member: MemberView): string;
  reserve(member: MemberView): void;
}

/** How one running swarm stands in this pass: who is in a turn, and what each queue has to offer. Reads only. */
export interface Survey {
  agents: ReadonlyMap<string, AgentView>;
  swarm: SwarmView;
  queues: string[];
  work: ReadonlyMap<string, Offer>;
  /** The members whose worktree is still being written (see `unready`); none of them is woken. */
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
export function offers(state: WorkflowView, queues: readonly string[]) {
  const work = new Map<string, Offer>();
  const reserved = new Set<string>();
  if (!queues.length) return { work, reserved };
  const queue = indexQueues(state);
  const conflicts = new Map<string, Array<{ pool: Set<ItemView>; item: ItemView }>>();
  for (const name of new Set(queues)) {
    const { available, standing } = queue(name);
    const kept = new Map<string, Set<ItemView>>();
    const shared = new Set<ItemView>();
    const holders = available.map(item => {
      const to = keptFor(state, item);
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
    const owners = new Set(holders);
    const digests = new Map<string, string>();
    work.set(name, { claimable: available.length, get slots() { return shared.size; }, kept, standing,
      reserve(member) {
        const own = kept.get(member.name);
        const pool = own?.size ? own : shared;
        const chosen = pool.values().next().value;
        if (!chosen) return;
        pool.delete(chosen);
        for (const resource of chosen.resources) {
          reserved.add(resource);
          for (const other of conflicts.get(resource)!) other.pool.delete(other.item);
        }
      },
      wake(member) {
        const own = owners.has(member.name) ? member.name : '';
        let digest = digests.get(own);
        if (digest === undefined) {
          const offered = available.filter((_, index) => !holders[index] || holders[index] === own);
          digest = workflowDigest(offered.map(item => ({ id: item.id, generation: item.generation, revision: item.revision ?? 0 })));
          digests.set(own, digest);
        }
        return digest;
      } });
  }
  const claiming = new Set((state.workQueue?.claims ?? []).flatMap(claim => claim.status === 'active' && !claim.landing ? [claim.taskId] : []));
  for (const other of state.swarms ?? []) for (const member of other.members) {
    const offer = member.queue && work.get(member.queue);
    if (!offer) continue;
    const task = taskById(state, member.taskId);
    if (task && MEMBER_BUSY.has(task.status) && !task.consumerMessageTurn && !claiming.has(task.taskId)) offer.reserve(member);
  }
  return { work, reserved };
}

export function survey(state: WorkflowView, swarm: SwarmView, now: number, waiting: ReadonlySet<string> = new Set(), shared?: Survey['work']): Survey {
  const busy = (member: MemberView) => memberBusy(state, member);
  const activity = (member: MemberView) => memberState(swarm, member, taskById(state, member.taskId));
  // Looked up for every member on every pass, so indexed once rather than searched.
  const agents = new Map((state.agents ?? []).map(agent => [agent.key, agent]));
  const unread = (member: MemberView) => {
    const agent = agents.get(member.name);
    if (!agent) return false;
    const wait = agent.wait;
    return Boolean(wait?.kind === 'message' && state.mailbox?.receipts.some(r => r.id === wait.receiptId && r.status === 'ready' && !r.turnId))
      || availableMessages(state, agent.agentId).length > 0;
  };
  const turnsLeft = (member: MemberView) => hasWakeups(swarm, member);
  const queues = [...new Set(swarm.members.flatMap(member => member.queue && isStaffed(member) ? [member.queue] : []))];
  const work = shared ?? offers(state, queues).work;
  const hasWork = (member: MemberView) => {
    const found = member.queue ? work.get(member.queue) : undefined;
    return Boolean(found && (found.slots > 0 || found.kept.get(member.name)?.size) && member.lastWake !== found.wake(member));
  };
  const stirring = (member: MemberView) => {
    const current = activity(member);
    if (!canTakeTurn(current)) return false;
    return current.kind === 'busy' || current.kind === 'retry' || member.wakeAt !== undefined || unread(member) || hasWork(member)
      || toldSince(state, member.name, member.briefedAt ?? 0, now);
  };
  return { swarm, queues, work, waiting, agents, busy, activity, unread, turnsLeft, hasWork, stirring };
}

/** The claim that waits for a member's next turn: the one of the turn that failed in the session the engine replaced, or that a restart cut short. */
export const keptClaim = (state: WorkflowView, agentId: string | undefined) => agentId === undefined ? undefined
  : state.workQueue?.claims.find(claim => claim.status === 'active' && claim.heldUntil !== undefined && claim.agentId === agentId);

/**
 * Closing a producer does not stop another swarm from satisfying a dependency or
 * releasing a resource. Propagate only from live work or gates through staffed queues.
 * A cycle with no live source, a failed prerequisite or an absent consumer cannot keep us alive.
 */
export function progressingQueues(state: WorkflowView, surveys: readonly Survey[], reserved: ReadonlySet<string>): Set<string> {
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
  const waiting = new Map<string, ItemView[]>();
  const remaining = new Map<ItemView, number>();
  for (const item of items) {
    const name = item.queue ?? 'default';
    if (item.status === 'claimed' || item.status === 'pending' && item.gate) { ready.push(item); continue; }
    if (item.status !== 'pending' || item.hold || !staffed.has(name) || (item.failures ?? 0) >= item.maxAttempts) continue;
    const needs = item.dependsOn?.filter(key => find(key)?.status !== 'completed');
    if (!needs?.length) {
      if (moving.has(name) || item.resources.some(key => occupied.has(key))) ready.push(item);
      continue;
    }
    remaining.set(item, needs.length);
    for (const key of needs) {
      const list = waiting.get(key);
      if (list) list.push(item); else waiting.set(key, [item]);
    }
  }
  for (const item of ready) {
    moving.add(item.queue ?? 'default');
    for (const next of waiting.get(item.key) ?? []) {
      const left = remaining.get(next)! - 1;
      if (!left) ready.push(next); else remaining.set(next, left);
    }
  }
  return moving;
}

/** Only called when nobody is busy or due a turn. An open queue, a timer or a landing can still make progress. */
export function idleOutcome(state: WorkflowView, { swarm, queues, work, turnsLeft, unread }: Survey, moving: ReadonlySet<string>):
  { stop: NonNullable<WorkflowSwarm['stop']>; reason?: string } | undefined {
  const lead = swarm.members.find(member => member.name === swarm.lead);
  if (lead?.stopped === 'failed') return { stop: 'failed', reason: 'The lead failed: ' + (lead.detail ?? '') };
  if (swarm.finish) return { stop: 'finished' };
  // A lead gives the verdict. Until then, an idle swarm has a to-do, even if every queue is closed.
  if (lead || swarm.members.some(member => isStaffed(member) && member.wakeAt !== undefined && turnsLeft(member))
    || submittedWork(state, queues) || queues.some(name => moving.has(name) && unfinishedWork(state, name))) return;
  if (queues.some(name => work.get(name)!.claimable)) {
    return { stop: 'failed', reason: 'No member can take the available work: its consumers have stopped or used their wake-ups; inspect member failures and explicitly replay' };
  }
  if (queues.some(name => queueControl(state, name)?.closedAt === undefined)) return;
  if (queues.some(name => unfinishedWork(state, name) || state.workQueue?.items.some(item => (item.queue ?? 'default') === name && item.status === 'failed'))) {
    return { stop: 'failed', reason: 'Swarm went idle with failed or unclaimable work items; inspect /workflow work, retry them, then explicitly replay' };
  }
  // A top-level reason makes swarmResult throw. Ordinary failures return member errors and queue counts.
  if (swarm.members.some(member => member.stopped === 'failed')) return { stop: 'failed' };
  const abandoned = swarm.members.find(m => m.queue && !queues.includes(m.queue) && !moving.has(m.queue) && unfinishedWork(state, m.queue));
  if (abandoned) return { stop: 'failed', reason: 'No member left to consume queue ' + abandoned.queue };
  return { stop: swarm.members.some(member => isStaffed(member) && !turnsLeft(member) && unread(member)) ? 'max_turns' : 'quiet' };
}

type Outcome = { item: ItemView; worker: string };

/** Route each settled item once, to whoever plans it now. Retried items still in the queue have no result to send. */
function routeResults(state: WorkflowView, swarm: SwarmView) {
  const owed = new Map<string, Outcome[]>();
  const dropped: string[] = [];
  const planners = new Map<string, MemberView | undefined>();
  const seen = new Set<string>();
  for (const { item: id, worker } of swarm.results ?? []) {
    if (seen.has(id)) continue;
    seen.add(id);
    const item = workItem(state, id);
    if (!item || (item.status !== 'completed' && item.status !== 'failed')) { dropped.push(id); continue; }
    const key = `${item.by ?? ''}\n${item.queue ?? 'default'}`;
    if (!planners.has(key)) planners.set(key, plannedBy(swarm, item));
    const to = planners.get(key);
    if (!to || !isStaffed(to) || to.name === worker) { dropped.push(id); continue; }
    const list = owed.get(to.name);
    if (list) list.push({ item, worker }); else owed.set(to.name, [{ item, worker }]);
  }
  return { owed, dropped };
}

export interface Turn {
  readonly member: MemberView;
  readonly agent?: AgentView;
  readonly retry?: TaskView;
  readonly opening: boolean;
  readonly timed: boolean;
  readonly receive: boolean;
  readonly carried: boolean;
  readonly own: number;
  readonly claimable: number;
  readonly results: readonly Outcome[];
  /** Read at the turn event, after dispatch has applied its earlier events. */
  readonly wake?: () => string;
}

/** A timer or mail can coincide with work and results. Deliver all of them together, except on an exact retry. */
export function planTurns(state: WorkflowView, found: Survey, now: number) {
  const { swarm, agents, busy, unread, hasWork } = found;
  const { owed, dropped } = routeResults(state, swarm);
  const live = swarm.members.filter(isStaffed);
  function gathered(member: MemberView): boolean {
    if (!owed.has(member.name)) return false;
    const count = member.name === swarm.lead ? live.length : Math.max(1, live.filter(other => chainAbove(swarm, other).includes(member)).length);
    const last = taskById(state, member.taskId)?.attempts.at(-1)?.endedAt ?? 0;
    return now - last >= Math.min(LEAD_GAP_MAX_MS, LEAD_GAP_PER_MEMBER_MS * count)
      || !swarm.members.some(other => other !== member && busy(other));
  }

  function next(member: MemberView): Turn | undefined {
    if (swarm.finish) return;
    const current = found.activity(member);
    if (!canTakeTurn(current) || current.kind === 'busy') return;
    const fresh = current.kind === 'first';
    const opening = fresh || current.kind === 'takeover';
    const retry = current.kind === 'retry' ? current.task : undefined;
    const agent = agents.get(member.name);
    const timed = !retry && !fresh && member.wakeAt !== undefined && member.wakeAt <= now;
    const receive = !retry && !fresh && unread(member);
    // A new session can resume a claim from the old session without consuming new queue demand.
    const carried = Boolean((member.takeover || retry) && keptClaim(state, agent?.agentId));
    const starts = opening && (coordinates(swarm, member) || !member.queue || carried);
    const due = retry || starts || timed || receive || hasWork(member)
      || toldSince(state, member.name, member.briefedAt ?? 0, now) || !fresh && gathered(member);
    if (!due) return;
    const queue = member.queue ? found.work.get(member.queue) : undefined;
    const own = queue?.kept.get(member.name)?.size ?? 0;
    return { member, agent, retry, opening, timed, receive, carried, own,
      ...(queue && !carried ? { wake: () => queue.wake(member) } : {}),
      claimable: own + Math.max(0, queue?.slots ?? 0), results: owed.get(member.name) ?? [] };
  }

  function reserve({ member }: Turn): void {
    if (member.queue) found.work.get(member.queue)?.reserve(member);
  }

  /** Called after scheduling and results_seen; returns whether this is a queue message turn. */
  function accepted(turn: Turn): boolean {
    // Having one's own item is still work, even though reserve does not reduce shared demand.
    if (turn.claimable && !turn.carried) { reserve(turn); return false; }
    return Boolean(!turn.retry && turn.member.queue && found.work.has(turn.member.queue));
  }

  /** Recheck after dispatch: ready members may have consumed demand or become busy. */
  function wanted(woken: ReadonlySet<string>): string[] {
    if (!found.waiting.size) return [];
    const leads: string[] = [], workers: string[] = [];
    for (const member of swarm.members) {
      if (woken.has(member.name)) continue;
      const turn = next(member);
      if (!turn) continue;
      if (found.waiting.has(member.name)) (coordinates(swarm, member) ? leads : workers).push(member.workspace!);
      // Preparation reserves even for non-waiting, carried and retry candidates, unlike accepted.
      reserve(turn);
    }
    return [...leads, ...workers];
  }
  return { dropped, next, accepted, wanted };
}
