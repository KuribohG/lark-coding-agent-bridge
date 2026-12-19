import { capabilities, membership } from './swarm-membership';
import { randomUUID } from 'node:crypto';
import { postToBoard, readBoard } from './board';
import { workflowDigest } from './digest';
import { boardTotal, BUSY as TASK_BUSY, readArtifact, taskById } from './kernel-state';
import { emit } from './kernel-store';
import { SWARM_DECLARED_MEMBERS, SWARM_MAX_LIVE_MEMBERS, SWARM_MAX_MEMBERS, SWARM_MAX_TURNS, WAKE_MAX_MINUTES } from './limits';
import { boundedInteger, parseScriptAgentCall, scriptText } from './script-contract';
import { consumerQueues, inspectSwarms, type Survey } from './swarm-demand';
import { rejoinSwarm } from './swarm-lifecycle';
import { coordinates, hasWakeups, inRunningSwarm, isStaffed, memberBusy, memberState } from './swarm-member';
import { openQueue, workFlow, workStatus, type WorkAuthority } from './work-queue';
import type { ItemView } from './work-selection';
import { MEMBER_NAME, queueName } from './work-routing';
import type { MemberView, SwarmView, WorkerExecution, WorkerExecutionPolicy, WorkflowSwarm, WorkflowView } from './types';

/**
 * A swarm: members that work on one task for as long as it takes. There are two parts to play. A lead turns the goal
 * into work items, judges what comes back and deals with what waits on it: the lead of the swarm for the whole, the
 * lead of a queue for the work of that queue. Everyone else does the work of one queue. Above a member stand the lead
 * of its queue, the leads that one answers to, the lead of the swarm and the main agent, in that order (`leadsAbove`):
 * a lead names the lead it answers to (`under`), so the leads form a tree of whatever depth the work needs.
 *
 * This file defines the roster and staffing operations. swarm-lifecycle.ts handles failures, retries and session
 * changes. swarm-demand.ts indexes queue demand and blockers across groups. swarm-schedule.ts decides
 * who is due a turn and whether capacity is available. swarm-situations.ts derives to-dos, swarm-pump.ts
 * applies decisions, and swarm-brief.ts renders the prompts.
 */

const RESERVED = ['all', 'main', 'script', 'system'];

/** Whether the member plans work for others: it is the lead of its swarm or leads queues in it. This does not change while the member lives. */
export function plansWork(state: WorkflowView, name: string | undefined): boolean {
  const swarm = ownerOf(state, name);
  return Boolean(swarm && coordinates(swarm, swarm.members.find(member => member.name === name)!));
}

/** The member a queue's own work is planned by, while that member runs. */
export const queueLead = (swarm: SwarmView, queue: string) => swarm.members.find(member => isStaffed(member) && member.leads?.includes(queue));

/** Who answers for a queue: its own lead while there is one, the swarm's lead otherwise. */
export const answersFor = (swarm: SwarmView, queue: string | undefined) => (queue ? queueLead(swarm, queue) : undefined) ?? swarm.members.find(member => member.name === swarm.lead);

export const quoted = (names: readonly string[]) => names.map(name => `"${name}"`).join(', ');

export function memberName(value: unknown): string {
  const name = scriptText(value, 'swarm member name', 100);
  if (!MEMBER_NAME.test(name) || RESERVED.includes(name)) throw new Error('Swarm member names use 1–40 letters, digits, _, . or -, and cannot be all, main, script or system');
  return name;
}

export function role(value: unknown): string | undefined {
  return value === undefined ? undefined : scriptText(value, 'swarm member role', 2000);
}

/** The queues a member is to lead, as `leads` names them: one queue or a list. */
export function ledQueues(value: unknown): string[] {
  const names = typeof value === 'string' ? [value] : value;
  if (!Array.isArray(names) || !names.length || names.length > 16 || names.some(name => typeof name !== 'string')) throw new Error('leads is a queue name or an array of 1–16 queue names');
  return [...new Set(names.map(name => queueName(name)))].sort();
}

interface SpecMember { capabilities?: string[]; name: string; role?: string; selection: ReturnType<typeof parseScriptAgentCall>['selection']; workflowTool?: true; workspace?: string; queue?: string; leads?: string[]; under?: string }

export function parseSwarm(input: Record<string, unknown>, state: WorkflowView, policy?: WorkerExecutionPolicy) {
  if (Object.keys(input).some(key => !['key', 'task', 'lead', 'members', 'maxTurns'].includes(key))) throw new Error('swarm supports key, lead, members and maxTurns only');
  const key = scriptText(input.key, 'swarm key', 80);
  if (key.trim() !== key || key.startsWith('@')) throw new Error('swarm key must not contain surrounding whitespace or start with @');
  const task = scriptText(input.task, 'swarm task', 16_000);
  if (!task.trim()) throw new Error('swarm needs a task');
  const maxTurns = boundedInteger(input.maxTurns, 6, 1, SWARM_MAX_TURNS);
  if (!Array.isArray(input.members) || !input.members.length) throw new Error('swarm needs members');
  const listed = [...(input.lead === undefined ? [] : [input.lead]), ...input.members];
  if (listed.length > SWARM_DECLARED_MEMBERS) throw new Error(`swarm needs 1–${SWARM_DECLARED_MEMBERS} members, the lead included`);
  const members = listed.map((value: unknown): SpecMember => {
    if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('Invalid swarm member');
    const { name, role: description, capabilities: skills, ...options } = value as Record<string, unknown>;
    if (Object.keys(options).some(option => !['harness', 'model', 'reasoningEffort', 'workflowTool', 'workspace', 'queue', 'leads', 'under'].includes(option))) throw new Error('Unsupported swarm member option');
    const { queue, leads, under, ...execution } = options;
    const call = parseScriptAgentCall({ ...execution, key, member: memberName(name), prompt: task }, state.script!.defaults, state.root, policy);
    return { name: call.member!, ...(skills !== undefined ? { capabilities: capabilities(skills) } : {}), role: role(description), selection: call.selection, ...(call.workflowTool ? { workflowTool: true } : {}), ...(call.workspace ? { workspace: call.workspace } : {}), ...(queue !== undefined ? { queue: queueName(queue) } : {}),
      ...(leads !== undefined ? { leads: ledQueues(leads) } : {}), ...(under !== undefined ? { under: memberName(under) } : {}) };
  });
  if (new Set(members.map(member => member.name)).size !== members.length) throw new Error('Swarm member names must be unique');
  const lead = input.lead === undefined ? undefined : members[0]!;
  if (lead?.queue) throw new Error('The lead plans the work and judges what comes back; it does not consume a queue');
  // A lead hands out work as items of a queue and in no other way, so every member it plans for consumes one. Without
  // a lead, a member that names no queue works on the task itself, side by side with the others.
  if (lead) for (const member of members) if (member !== lead && !member.leads && !member.queue) member.queue = 'default';
  const led = members.flatMap(member => member.leads ?? []);
  if (led.length) {
    // A queue's lead plans one part of the work; whether the whole is done stays one member's call.
    if (input.lead === undefined) throw new Error('Members that lead queues need a swarm lead, which they report to and which decides when the swarm is done');
    if (members[0]!.leads) throw new Error('The swarm lead answers for every queue without its own lead; leads is for other members');
    if (members.some(member => member.leads && member.queue)) throw new Error('A member that leads queues plans their work and does not consume a queue');
    if (new Set(led).size !== led.length) throw new Error('A queue has one lead');
  }
  for (const member of members) {
    if (member.under === undefined) continue;
    // Leads form a tree under the swarm's lead: each names the lead it answers to, and nobody answers to itself.
    if (!member.leads) throw new Error('under names the lead a lead answers to; a member that consumes a queue answers to the lead of that queue');
    const seen = new Set<string>();
    for (let at: SpecMember | undefined = member; at?.under !== undefined; at = members.find(other => other.name === at!.under)) {
      if (seen.has(at.name)) throw new Error(`Leads cannot answer to each other in a circle: ${[...seen].join(', ')}`);
      seen.add(at.name);
      const above = members.find(other => other.name === at!.under);
      if (!above?.leads || above === lead) throw new Error(`under names another member that leads queues; "${at.under}" is not one (a lead answers to the swarm lead when it names none)`);
    }
  }
  return { key, task, maxTurns, members, ...(input.lead === undefined ? {} : { lead: members[0]!.name }) };
}

function ownerOf(state: WorkflowView, name: string | undefined): SwarmView | undefined {
  return state.swarms?.find(swarm => swarm.members.some(member => member.name === name));
}

/** The swarm a member belongs to; its turns are scheduled by the kernel, not by script calls. */
export const memberSwarm = ownerOf;

/**
 * The lead a lead answers to: the one it names (`under`) while that one runs, else the one that one answers to, and
 * in the end the lead of the swarm. Undefined for the lead of the swarm, which answers to the main agent.
 */
export function superior(swarm: SwarmView, member: MemberView): MemberView | undefined {
  if (member.name === swarm.lead) return undefined;
  const seen = new Set([member.name]);
  for (let name = member.under; name !== undefined && !seen.has(name);) {
    seen.add(name);
    const found = swarm.members.find(item => item.name === name);
    if (!found) break;
    if (isStaffed(found)) return found;
    name = found.under;
  }
  const head = swarm.members.find(item => item.name === swarm.lead && isStaffed(item));
  return head && head !== member ? head : undefined;
}

/** The leads above a member, the nearest first: the lead of its queue, then each lead's own, up to the lead of the swarm. */
export function chainAbove(swarm: SwarmView, member: MemberView): MemberView[] {
  const above: MemberView[] = [];
  let next = member.queue ? answersFor(swarm, member.queue) : coordinates(swarm, member) ? superior(swarm, member) : undefined;
  while (next && next !== member && isStaffed(next) && !above.includes(next)) { above.push(next); next = superior(swarm, next); }
  return above;
}

/**
 * The members that stand above a member while its swarm runs, the nearest first. Empty for the lead of a swarm, in a
 * swarm without one, and for a member of no swarm: above those there is only the main agent.
 */
export function leadsAbove(state: WorkflowView, name: string): string[] {
  const swarm = ownerOf(state, name);
  if (!swarm || swarm.status !== 'running' || swarm.finish) return [];
  return chainAbove(swarm, swarm.members.find(member => member.name === name)!).map(member => member.name);
}

/** Whether a member plans the work of a queue: it leads the swarm or the queue, or the queue's lead answers to it. */
export function plansQueue(swarm: SwarmView, member: MemberView, queue: string): boolean {
  if (member.name === swarm.lead || member.leads?.includes(queue)) return true;
  const own = queueLead(swarm, queue);
  return Boolean(own && member.leads?.length && chainAbove(swarm, own).includes(member));
}

interface Availability {
  status: 'busy' | 'idle' | 'max_turns';
  hasInbox: boolean;
  hasWakeups: boolean;
}

/**
 * The last turn can still take input. A retry reuses that turn, but mail left for a fresh turn needs a wake-up.
 * The main agent can also leave mail for a paused or interrupted run.
 */
function availability(state: WorkflowView, name: string, later: boolean): Availability | undefined {
  const script = state.script;
  if (!script) return undefined;
  const live = later ? ['active', 'paused', 'interrupted'].includes(state.status) && script.status !== 'result_ready'
    : state.status === 'active' && script.status === 'running';
  if (!live) return undefined;
  const agent = state.agents?.find(item => item.key === name);
  const swarm = ownerOf(state, name);
  if (!swarm) {
    // The script itself decides when its persistent agents take another turn.
    if (!agent) return undefined;
    const task = taskById(state, agent.activeTurnId);
    return { status: task && TASK_BUSY.has(task.status) ? 'busy' : 'idle', hasWakeups: true, hasInbox: true };
  }
  const member = swarm.members.find(item => item.name === name)!;
  if (!inRunningSwarm(swarm, member, script.runId)) return undefined;
  const { kind } = memberState(swarm, member, taskById(state, member.taskId));
  if (kind === 'stopped') return undefined;
  return { status: kind === 'busy' || kind === 'max_turns' ? kind : 'idle',
    hasWakeups: hasWakeups(swarm, member), hasInbox: Boolean(agent) };
}

/** A to-do may wait on a member before its first turn, but not after its last. */
export function takesTurns(state: WorkflowView, name: string): boolean {
  const member = availability(state, name, false);
  return member !== undefined && member.status !== 'max_turns';
}

/** Only members that have started have an inbox. Mail can wait there for an increase of maxTurns. */
export function memberInbox(state: WorkflowView, name: string, later = false) {
  const member = availability(state, name, later);
  return member?.hasInbox ? member : undefined;
}

export function nameTaken(state: WorkflowView, name: string): boolean {
  return Boolean(state.agents?.some(agent => agent.key === name) || ownerOf(state, name));
}

/**
 * Refuses members a swarm cannot take. The live count is what the run can actually staff, so retired and failed
 * members do not block replacements; the lifetime count keeps the member records in the state bounded.
 */
export function assertRoomFor(swarm: Pick<SwarmView, 'members'>, names: readonly string[]): void {
  const live = swarm.members.filter(isStaffed).length;
  if (live + names.length > SWARM_MAX_LIVE_MEMBERS) {
    throw new Error(`A swarm runs at most ${SWARM_MAX_LIVE_MEMBERS} live members; retire members, clean their worktrees, or revive fewer before adding more`);
  }
  if (swarm.members.length + names.length > SWARM_MAX_MEMBERS) {
    throw new Error(`A swarm holds at most ${SWARM_MAX_MEMBERS} members over its life, retired and failed ones included`);
  }
}

/** Called after resolving every member's authorized execution binding. Creates the swarm, or rejoins it on replay. */
export function bindSwarm(state: WorkflowView, spec: ReturnType<typeof parseSwarm>, executions: WorkerExecution[], now: number, cleaning?: ReadonlySet<string>): void {
  const digest = workflowDigest({ spec, executions });
  const runId = state.script!.runId;
  const swarm = state.swarms?.find(item => item.key === spec.key);
  if (swarm) {
    if (swarm.digest !== digest) throw new Error('Swarm definition changed; its key, task and member bindings are immutable across replay');
    if (swarm.runId === runId) throw new Error('Duplicate swarm call');
    return rejoinSwarm(state, swarm, cleaning);
  }
  if ((state.swarms?.length ?? 0) >= 8) throw new Error('Swarm limit reached');
  if (spec.members.some(member => nameTaken(state, member.name))) throw new Error('Swarm requires dedicated member names not already used in this workflow');
  for (const member of spec.members) for (const name of [...(member.queue ? [member.queue] : []), ...member.leads ?? []]) openQueue(state, name);
  const brief = postToBoard(state, { author: 'script' }, { text: `Swarm "${spec.key}" task:\n` + (spec.task.length > 3800 ? spec.task.slice(0, 3800) + '…[truncated]' : spec.task) }, now);
  const created: WorkflowSwarm = { id: randomUUID(), key: spec.key, digest, runId, promptVersion: 2, task: spec.task, maxTurns: spec.maxTurns, status: 'running',
    firstPost: brief.seq, turns: [], ...(spec.lead ? { lead: spec.lead } : {}),
    members: spec.members.map((member, index) => ({ name: member.name, execution: executions[index]!, turns: 0,
      ...(member.capabilities ? { capabilities: member.capabilities } : {}),
      ...(member.role !== undefined ? { role: member.role } : {}), ...(member.workflowTool ? { workflowTool: true } : {}), ...(member.workspace ? { workspace: member.workspace } : {}), ...(member.queue ? { queue: member.queue } : {}),
      ...(member.leads ? { leads: member.leads } : {}), ...(member.under ? { under: member.under } : {}) })) };
  emit(state, { type: 'swarm_created', swarm: created });
}

/** Turns the swarm has scheduled, archived ones included. */
export function turnCount(swarm: SwarmView): number {
  return swarm.turns.length + (swarm.archivedTurns ?? 0);
}

/** The lead of a running swarm, for the management operations only it may call. */
export function leadSwarm(state: WorkflowView, caller: string): SwarmView {
  const swarm = ownerOf(state, caller);
  if (!swarm || swarm.lead !== caller) throw new Error('Only the lead of a swarm can manage it');
  if (swarm.status !== 'running' || swarm.runId !== state.script?.runId) throw new Error('Swarm is no longer running');
  if (swarm.finish) throw new Error('Swarm is already finishing');
  return swarm;
}

/** The member whose binding, role and queue new members take over: the first that does the work, unless one is named. */
export function likeMember(swarm: SwarmView, like: unknown): MemberView {
  const found = like === undefined ? swarm.members.find(member => !coordinates(swarm, member)) ?? swarm.members[0]! : swarm.members.find(member => member.name === like);
  if (!found) throw new Error('like must name an existing member of this swarm');
  return found;
}

/**
 * A member's request to be woken after a delay. Members otherwise run only when something waits on them or their
 * queue has work, so one that waits for a long job, or wants to look at something again later, had to hold its turn open.
 */
export function setMemberTimer(state: WorkflowView, caller: string, input: Record<string, unknown>, now: number): unknown {
  const swarm = ownerOf(state, caller);
  if (!swarm || swarm.status !== 'running' || swarm.runId !== state.script?.runId) throw new Error('wake_me is for the members of a running swarm');
  if (swarm.finish) throw new Error('Swarm is already finishing');
  const member = swarm.members.find(item => item.name === caller)!;
  if (input.afterMinutes === undefined) throw new Error('Give afterMinutes; 0 cancels the wake-up');
  const minutes = boundedInteger(input.afterMinutes, 0, 0, WAKE_MAX_MINUTES);
  if (!minutes) {
    if (member.wakeAt !== undefined) emit(state, { type: 'swarm_member_timer_set', swarmId: swarm.id, member: caller });
    return { wakeAt: null };
  }
  if (!isStaffed(member)) throw new Error(`Member ${caller} has stopped`);
  if (!hasWakeups(swarm, member)) throw new Error('You have no wake-ups left; say what remains in the result of your item, or in a note');
  const note = input.note === undefined ? undefined : scriptText(input.note, 'note', 500).trim() || undefined;
  const at = now + minutes * 60_000;
  emit(state, { type: 'swarm_member_timer_set', swarmId: swarm.id, member: caller, at, ...(note ? { note } : {}) });
  return { wakeAt: new Date(at).toISOString() };
}

/**
 * The lead that planned an item, which is who its outcome goes to: the lead that added it, else the lead of its queue,
 * else the swarm's lead. It is also who answers for what keeps the item from being handed out.
 */
export function plannedBy(swarm: SwarmView, item: ItemView): MemberView | undefined {
  const author = swarm.members.find(member => member.name === item.by && isStaffed(member));
  return (author && coordinates(swarm, author) ? author : undefined) ?? answersFor(swarm, item.queue ?? 'default');
}

/**
 * What a member may do to work items: the swarm's lead plans every queue, the lead of a queue its own, and any member
 * may withdraw an item it added.
 */
export function workAuthority(state: WorkflowView, caller: string): WorkAuthority {
  const swarm = ownerOf(state, caller);
  const member = swarm?.members.find(item => item.name === caller);
  const runs = Boolean(swarm && member && isStaffed(member) && swarm.status === 'running' && swarm.runId === state.script?.runId);
  return item => runs && plansQueue(swarm!, member!, item.queue ?? 'default') ? 'plans' : item.by === caller ? 'added' : undefined;
}

/**
 * The member a lead may speak to directly, and how the lead stands to it. The swarm's lead speaks to every member of
 * its swarm, another lead to the members that work under it; everyone else asks.
 */
export function tellTarget(state: WorkflowView, caller: string, target: unknown): { member: string; standing: 'swarm' | 'queue' } {
  const swarm = ownerOf(state, caller);
  const from = swarm?.members.find(item => item.name === caller);
  if (!swarm || !from || !isStaffed(from) || swarm.status !== 'running' || swarm.runId !== state.script?.runId || !coordinates(swarm, from)) {
    throw new Error('tell_worker is for the lead of a running swarm and the leads of its queues; ask the member with ask({to, text}) instead');
  }
  const name = scriptText(target, 'target', 200).replace(/^@/, '');
  const to = swarm.members.find(item => item.name === name);
  if (!to) throw new Error(`Unknown member of swarm "${swarm.key}": ${name.slice(0, 80)}`);
  if (to === from) throw new Error('tell_worker speaks to another member');
  const standing = swarm.lead === caller ? 'swarm' : 'queue';
  if (standing === 'queue' && !chainAbove(swarm, to).includes(from)) {
    throw new Error(`Member "${name}" does not work under you; ask it, or ask the lead (${swarm.lead})`);
  }
  return { member: name, standing };
}

export function finishSwarm(state: WorkflowView, caller: string, input: Record<string, unknown>): unknown {
  const swarm = leadSwarm(state, caller);
  if (Object.keys(input).some(key => !['operationId', 'result', 'sweep'].includes(key))) {
    throw new Error('Unsupported swarm_finish option');
  }
  const result = scriptText(input.result, 'swarm result', 16_000);
  const sweep = input.sweep === undefined
    ? undefined
    : Array.isArray(input.sweep) && input.sweep.length >= 1 && input.sweep.length <= 16
      ? input.sweep.map(entry => scriptText(entry, 'sweep entry', 800).trim())
      : undefined;
  if (input.sweep !== undefined && (!sweep || sweep.some(entry => !entry))) {
    throw new Error('sweep is an array of 1-16 non-empty, at most 800-character findings');
  }
  const worked = state.workQueue?.items.some(item => item.status === 'completed')
    || Object.values(state.workQueue?.archived ?? {}).some(counts => (counts.completed ?? 0) > 0);
  if (!sweep && worked) {
    throw new Error(
      'Queued work already ran. Reassess the goal against the latest landing tip before finishing: list the high-value '
      + 'areas and opportunities checked in sweep, and explain why no more valuable work remains. Then repeat swarm_finish.',
    );
  }
  emit(state, { type: 'swarm_finish_requested', swarmId: swarm.id, result, ...(sweep ? { sweep } : {}) });
  return { finishing: true, ...(sweep ? { sweep } : {}) };
}

function memberSummary(state: WorkflowView, swarm: SwarmView, member: MemberView) {
  const current = memberState(swarm, member, taskById(state, member.taskId));
  const status = current.kind === 'stopped' ? current.reason : current.kind === 'busy' ? 'running'
    : swarm.status === 'running' ? 'waiting' : !hasWakeups(swarm, member) ? 'max_turns' : 'idle';
  const usual = likeMember(swarm, undefined).execution;
  const model = member.execution.modelSettings.model;
  return { name: member.name, ...(member.capabilities ? { capabilities: member.capabilities } : {}),
    ...(member.failure ? { failure: member.failure } : {}), ...(member.predecessor ? { predecessor: member.predecessor } : {}),
    ...(member.name === swarm.lead ? { lead: true } : {}), ...(member.leads?.length ? { leads: member.leads } : {}), ...(member.queue ? { queue: member.queue } : {}), ...(member.added ? { added: true } : {}), ...(member.sessions ? { sessions: member.sessions } : {}), ...(member.cleaned ? { cleaned: true } : {}),
    // Only the members bound unlike the rest carry their binding, which keeps a large swarm's summary short.
    ...(member.execution.agentKind !== usual.agentKind ? { harness: member.execution.agentKind } : {}),
    ...(model && (model !== usual.modelSettings.model || member.execution.agentKind !== usual.agentKind) ? { model } : {}), turns: member.turns, status,
    ...(status === 'waiting' && current.kind === 'max_turns' ? { wakeBlocked: 'max_turns' } : {}),
    ...(member.itemsDone ? { itemsDone: member.itemsDone } : {}), ...(member.itemsFailed ? { itemsFailed: member.itemsFailed } : {}),
    ...(member.wakeAt !== undefined ? { wakeAt: member.wakeAt } : {}), ...(member.detail ? { error: member.detail } : {}) };
}

/**
 * Supply and demand of each queue the swarm consumes: how many of its pending items can be claimed now and how many
 * wait on something, against the members that are working and the ones with nothing to do. With the time, also how
 * the queue has moved: what entered and left it in each of the last hours (`flow`), and how often and for how long
 * its members sat idle with nothing to claim (`dry`).
 */
function queueSummary(state: WorkflowView, swarm: SwarmView, work: Survey['work'], now?: number): Record<string, unknown> | undefined {
  const names = consumerQueues(swarm);
  if (!names.length) return undefined;
  return Object.fromEntries(names.map(name => {
    const { claimed, unreserved, standing } = work.get(name)!;
    const { claimable, blocked, onHold, heldReady, stuck, gates } = standing();
    const members = swarm.members.filter(member => member.queue === name && isStaffed(member));
    const idle = members.filter(member => !memberBusy(state, member));
    const own = queueLead(swarm, name);
    const flow = now === undefined ? undefined : workFlow(state, name, now);
    const dry = swarm.dry?.[name];
    const minutes = (ms: number) => Math.round(ms / 6000) / 10;
    return [name, { ...(own ? { lead: own.name } : {}), claimable, blocked, ...(onHold ? { onHold } : {}), ...(heldReady ? { heldReady } : {}), ...(stuck ? { stuck } : {}), ...(gates ? { gates } : {}), claimed, unreserved,
      members: members.length, running: members.length - idle.length, idle: idle.length, idleWithBudget: idle.filter(member => hasWakeups(swarm, member)).length,
      ...(flow ? { flow } : {}), ...(dry ? { dry: { spells: dry.spells, minutes: minutes(dry.ms), longestMinutes: minutes(dry.longest) } } : {}) }];
  }));
}

export function swarmSummary(state: WorkflowView, swarm: SwarmView, now?: number, work: Survey['work'] = inspectSwarms(state, now ?? 0).work): unknown {
  const queues = swarm.status === 'running' ? queueSummary(state, swarm, work, now) : undefined;
  const { tickets, needsStaff } = membership(swarm);
  return { key: swarm.key, ...(tickets.length ? { tickets: tickets.map(worker => worker.name), needsStaff } : {}), status: swarm.status, stop: swarm.stop, failure: swarm.failure, reason: swarm.reason, lead: swarm.lead, maxTurns: swarm.maxTurns, turns: turnCount(swarm),
    posts: boardTotal(state) - swarm.firstPost + 1, ...(queues ? { queues } : {}), members: swarm.members.map(member => memberSummary(state, swarm, member)) };
}

/** What `swarm()` resolves to once the swarm has ended; undefined while it runs. */
export function swarmResult(state: WorkflowView, key: string): unknown | undefined {
  const swarm = state.swarms?.find(item => item.key === key);
  if (!swarm) throw new Error('Unknown swarm');
  if (swarm.status === 'running') return undefined;
  if (swarm.stop === 'failed' && swarm.failure !== 'member') throw new Error(swarm.reason ?? 'Swarm failed');
  const board = readBoard(state, { after: swarm.firstPost - 1, limit: 50, upTo: swarm.lastPost });
  const queues = [...new Set(swarm.members.flatMap(member => member.queue ? [member.queue] : []))];
  // The whole result must fit a script value, so a large swarm gets shorter notes.
  const noteChars = Math.min(2000, Math.floor(40_000 / swarm.members.length));
  return { stop: swarm.stop, ...(swarm.failure ? { failure: swarm.failure, reason: swarm.reason } : {}), ...(swarm.finish ? { result: swarm.finish.result, ...(swarm.finish.sweep ? { sweep: swarm.finish.sweep } : {}) } : {}), turns: turnCount(swarm),
    members: swarm.members.map(member => {
      const latest = [...swarm.turns].reverse().map(turn => taskById(state, turn.taskId)).find(task => task?.status === 'result_ready' && state.agents?.find(agent => agent.agentId === task.agentId)?.key === member.name);
      const ref = latest?.resultRefs.at(-1);
      return { ...memberSummary(state, swarm, member), note: ref ? readArtifact(state, ref).text.slice(0, noteChars) : null };
    }),
    ...(queues.length ? { queues: Object.fromEntries(queues.map(name => [name, workStatus(state, { queue: name })])) } : {}),
    posts: board.posts, lastSeq: board.lastSeq, hasMore: board.hasMore };
}
