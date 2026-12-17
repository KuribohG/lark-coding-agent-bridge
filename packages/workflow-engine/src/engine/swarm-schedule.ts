import type { Survey } from './swarm-demand';
import { taskById } from './kernel-state';
import { chainAbove, plannedBy } from './swarm';
import { callAdmission, canTakeTurn, coordinates, isStaffed, MEMBER_BUSY } from './swarm-member';
import { toldSince } from './todos';
import type { AgentView, MemberView, SwarmOutcome, SwarmView, TaskView, WorkflowView } from './types';
import { submittedWork, unfinishedWork, workItem, type ItemView } from './work-queue';
import { queueControl } from './work-routing';

/**
 * Scheduling reads the live workflow without writing events. Queue demand is shared across a pass. A successful
 * dispatch changes both demand and the live tasks, so decide one turn at a time in the order chosen for this pass.
 */

/**
 * While other members are working, the results a lead is owed are gathered and it is woken for them at most once per
 * this gap after its last turn: half a minute per member, ten minutes at most. A lead is otherwise woken per result,
 * and in a large swarm that is one turn of the most expensive member for every item.
 */
const LEAD_GAP_PER_MEMBER_MS = 30_000;
const LEAD_GAP_MAX_MS = 10 * 60_000;

/** The claim that waits for a member's next turn: the one of the turn that failed in the session the engine replaced, or that a restart cut short. */
export const keptClaim = (state: WorkflowView, agentId: string | undefined) => agentId === undefined ? undefined
  : state.workQueue?.claims.find(claim => claim.status === 'active' && claim.heldUntil !== undefined && claim.agentId === agentId);

/** Only called when nobody is busy or due a turn. An open queue, a timer or a landing can still make progress. */
export function idleOutcome(state: WorkflowView, { swarm, queues, work, turnsLeft, unread }: Survey, moving: ReadonlySet<string>): SwarmOutcome | undefined {
  const lead = swarm.members.find(member => member.name === swarm.lead);
  if (lead?.stopped === 'failed') return { stop: 'failed', failure: 'lead', reason: 'The lead failed: ' + (lead.detail ?? '') };
  if (swarm.finish) return { stop: 'finished' };
  // A lead gives the verdict. Until then, an idle swarm has a to-do, even if every queue is closed.
  if (lead || swarm.members.some(member => isStaffed(member) && member.wakeAt !== undefined && turnsLeft(member))
    || submittedWork(state, queues) || queues.some(name => moving.has(name) && unfinishedWork(state, name))) return;
  if (queues.some(name => work.get(name)!.claimable)) {
    return { stop: 'failed', failure: 'stalled', reason: 'No member can take the available work: its consumers have stopped or used their wake-ups; inspect member failures and explicitly replay' };
  }
  if (queues.some(name => queueControl(state, name)?.closedAt === undefined)) return;
  if (queues.some(name => unfinishedWork(state, name) || state.workQueue?.items.some(item => (item.queue ?? 'default') === name && item.status === 'failed'))) {
    return { stop: 'failed', failure: 'stalled', reason: 'Swarm went idle with failed or unclaimable work items; inspect /workflow work, retry them, then explicitly replay' };
  }
  const failed = swarm.members.find(member => member.stopped === 'failed');
  if (failed) return { stop: 'failed', failure: 'member', reason: `Member ${failed.name} failed. Inspect its last turn before replaying.` };
  const abandoned = swarm.members.find(m => m.queue && !queues.includes(m.queue) && !moving.has(m.queue) && unfinishedWork(state, m.queue));
  if (abandoned) return { stop: 'failed', failure: 'stalled', reason: 'No member left to consume queue ' + abandoned.queue };
  return { stop: swarm.members.some(member => isStaffed(member) && !turnsLeft(member) && unread(member)) ? 'max_turns' : 'quiet' };
}

type Outcome = { item: ItemView; worker: string };

/** Route each settled item once, to whoever plans it now. Report failed attempts while their items await handoff. */
function routeResults(state: WorkflowView, swarm: SwarmView) {
  const owed = new Map<string, Outcome[]>();
  const dropped: string[] = [];
  const planners = new Map<string, MemberView | undefined>();
  const seen = new Set<string>();
  for (const { item: id, worker } of swarm.results ?? []) {
    if (seen.has(id)) continue;
    seen.add(id);
    const item = workItem(state, id);
    if (!item || (item.status !== 'completed' && item.status !== 'failed' && !(item.status === 'pending' && item.handedBack?.failed))) { dropped.push(id); continue; }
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

/** One shared capacity ledger for the whole pass. Only successful dispatches take a slot. */
export function admission(state: WorkflowView, newTurns: number) {
  const busy = state.tasks.filter(task => MEMBER_BUSY.has(task.status));
  const occupied = new Set(busy.map(task => task.workspaceId));
  let slots = state.definition.maxConcurrentWorkers - busy.length;
  return {
    full: () => slots <= 0,
    check({ member, retry }: Turn, waiting: ReadonlySet<string>) {
      if (!retry && newTurns <= 0) return 'exhausted';
      const call = callAdmission(state, retry);
      if (call === 'exhausted') return call;
      if (slots <= 0 || waiting.has(member.name) || member.workspace && occupied.has(member.workspace)) return 'wait';
      return call;
    },
    take({ member, retry }: Turn) {
      if (member.workspace) occupied.add(member.workspace);
      if (!retry) newTurns--;
      slots--;
    },
  };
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
    // Resuming a held claim takes no new queue demand.
    const carried = Boolean((member.takeover || retry) && keptClaim(state, agent?.agentId));
    const starts = opening && (coordinates(swarm, member) || !member.queue || carried);
    const due = retry || starts || timed || receive || hasWork(member)
      || toldSince(state, member.name, member.briefedAt ?? 0, now) || !fresh && gathered(member);
    if (!due) return;
    const queue = member.queue ? found.work.get(member.queue) : undefined;
    const own = queue?.kept.get(member.name)?.size ?? 0;
    return { member, agent, retry, opening, timed, receive, carried, own,
      ...(queue && !carried ? { wake: () => queue.wake(member) } : {}),
      claimable: own + (queue?.slots ?? 0), results: owed.get(member.name) ?? [] };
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
