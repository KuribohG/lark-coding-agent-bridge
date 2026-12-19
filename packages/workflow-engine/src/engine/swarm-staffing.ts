import { confirmFailure } from './swarm-manager';
import { capabilities, membership } from './swarm-membership';
import { postToBoard } from './board';
import { evolve } from './evolve';
import { inheritedWorkerExecution, workerSelection } from './execution';
import type { KernelContext } from './kernel-context';
import { requireState } from './kernel-state';
import { emit } from './kernel-store';
import { BOARD_ANNOUNCE_TOPIC, MAX_CONCURRENT_WORKERS, SWARM_MAX_TURNS } from './limits';
import { boundedInteger, scriptText } from './script-contract';
import { assertRoomFor, leadSwarm, ledQueues, likeMember, memberName, nameTaken, queueLead, quoted, role } from './swarm';
import { changeMember } from './swarm-lifecycle';
import { canRevive, coordinates, isStaffed } from './swarm-member';
import { applyCleanup, cleanWorkspaces, replacementWorkspaceRequests, selectCleanup, staffWorkspaces, workspaceOptions, type CleanupPlan } from './swarm-workspaces';
import type { SwarmView, WorkerExecution, WorkerExecutionPolicy, WorkerExecutionSelection, WorkflowData, WorkflowView } from './types';
import { openQueue, unfinishedWork } from './work-queue';
import { queueControl, queueName } from './work-routing';

function runningSwarm(state: WorkflowView, key: unknown): SwarmView {
  const running = (state.swarms ?? []).filter(swarm => swarm.status === 'running' && swarm.runId === state.script?.runId && !swarm.finish);
  const swarm = key === undefined ? (running.length === 1 ? running[0] : undefined) : running.find(item => item.key === scriptText(key, 'swarm key', 80));
  if (!swarm) throw new Error(key === undefined ? `Name the swarm: ${running.map(item => item.key).join(', ') || 'none is running'}` : 'No running swarm has this key');
  return swarm;
}

const EXECUTION_OPTIONS = ['harness', 'model', 'reasoningEffort'];

/**
 * The harness and model `staff_swarm` asks for when it does not bind its new members like an existing one; undefined
 * when it does. What is not named comes from the `like` member, except that another harness does not inherit a model.
 * The host resolves the selection to an execution binding before `staffSwarm` runs.
 */
function staffSelection(state: WorkflowView, swarm: SwarmView, input: Record<string, unknown>, policy?: WorkerExecutionPolicy): WorkerExecutionSelection | undefined {
  if (!EXECUTION_OPTIONS.some(option => input[option] !== undefined)) return undefined;
  if (input.add === undefined) throw new Error('harness, model and reasoningEffort bind the members that add names');
  const { execution } = likeMember(swarm, input.like ?? input.predecessor);
  const harness = input.harness ?? execution.agentKind;
  const { model, reasoningEffort } = harness === execution.agentKind ? execution.modelSettings : {} as WorkerExecution['modelSettings'];
  return workerSelection({ agentKind: harness, ...(model ? { model } : {}), ...(reasoningEffort ? { reasoningEffort } : {}),
    ...(input.model !== undefined ? { model: input.model } : {}), ...(input.reasoningEffort !== undefined ? { reasoningEffort: input.reasoningEffort } : {}) }, state.root, policy);
}

export interface Staffing extends CleanupPlan {
  input: Record<string, unknown>;
  execution?: WorkerExecution;
  target?: { swarmId: string; runId: string };
  workspaces?: Record<string, string>;
}

/**
 * Check mixed changes in commit order, using the same event reducer on an isolated copy. A change may
 * depend on an earlier part of the request, e.g. raising maxTurns before replacing a session. The draft
 * needs queue membership but none of the payloads, messages or results a workflow may have accumulated.
 */
function checkStaffing(live: WorkflowView, plan: Staffing, lead: string | undefined, now: number) {
  if (live.status !== 'active' || live.script?.status !== 'running') throw new Error('Workflow is inactive');
  if (now >= live.deadlineAt) throw new Error('Workflow deadline reached');
  const needsSessions = plan.input.replace !== undefined;
  const needsTasks = needsSessions || plan.input.revive !== undefined;
  const draft = structuredClone<WorkflowView>({
    ...live, events: [], artifacts: [], checkpoints: [], board: undefined, direct: [], todos: undefined,
    tasks: needsTasks ? live.tasks : [], sessions: needsSessions ? live.sessions : [], mailbox: undefined,
    swarms: live.swarms?.map(swarm => ({ ...swarm, turns: [], results: [] })),
    workQueue: live.workQueue && { ...live.workQueue, claims: [], operations: [],
      items: live.workQueue.items.map(item => ({ ...item, input: null, result: undefined, progress: { version: 0, state: null } })) },
    script: { ...live.script, args: null, logs: [], calls: needsTasks ? live.script.calls : [] },
  }) as WorkflowData;
  return staffSwarm(draft, plan, lead, now, (_view, event) => evolve(draft, event));
}

/** Bind the swarm and cleanup targets before yielding to the host. A later retirement must never widen a deletion. */
export async function prepareStaffing(ctx: KernelContext, state: WorkflowView,
  request: { input: Record<string, unknown>; key: string; digest: string }, lead?: string): Promise<Staffing> {
  const { input, key, digest } = request;
  const prior = ctx.store.cleanupSelection(state.workflowId, key);
  if (prior && prior.digest !== digest) throw new Error(lead === undefined ? 'operationId conflict: same ID with different content' : 'Mailbox operation ID conflict');
  const create = input.workspace !== undefined && input.workspace !== false;
  const workspaceChange = create || input.cleanup !== undefined;
  if (create && state.script?.readOnly) throw new Error('Workspace operations are disabled in read-only workflows');
  if (workspaceChange && !ctx.host.workspace) throw new Error(create ? 'Workspace creation is unavailable in this workflow' : 'Workspace cleanup is unavailable in this workflow');
  if (workspaceChange && state.parent) throw new Error('Workspace operations are unavailable in this workflow');

  const swarm = lead === undefined ? runningSwarm(state, input.swarm) : leadSwarm(state, lead);
  if (lead !== undefined && input.swarm !== undefined && runningSwarm(state, input.swarm) !== swarm) throw new Error('Only the lead of a swarm can manage it');
  const plan: Staffing = {
    input: { ...input, swarm: swarm.key }, target: { swarmId: swarm.id, runId: swarm.runId }, cleaning: ctx.cleaningWorkspaces,
  };
  if (input.cleanup !== undefined) plan.cleanup = selectCleanup(swarm, input.cleanup, prior);
  const selection = lead === undefined ? staffSelection(state, swarm, input, ctx.host) : undefined;
  if (selection) plan.execution = await (ctx.host.resolveWorker?.(state.root, selection) ?? inheritedWorkerExecution(state.root, selection));
  if (!workspaceChange) return plan;

  const current = () => requireState(ctx.store.state(state.root.scopeId, state.workflowId));
  const live = current();
  const checked = checkStaffing(live, plan, lead, ctx.now());
  const options = create ? workspaceOptions(input.workspace) : undefined;
  // Even an empty selection matters: creation can fail before the cleanup phase begins.
  if (plan.cleanup && !prior) ctx.store.pinCleanup(live.workflowId, key, { digest, swarmId: swarm.id, targets: plan.cleanup });
  if (options) {
    const currentSwarm = runningSwarm(live, swarm.key);
    if (input.replace !== undefined) {
      plan.workspaces = await staffWorkspaces(
        ctx,
        live,
        options,
        replacementWorkspaceRequests(currentSwarm, checked.replaced!, digest),
      );
    } else {
      const like = likeMember(currentSwarm, input.like ?? input.predecessor);
      plan.workspaces = await staffWorkspaces(
        ctx,
        live,
        options,
        checked.added!.map(name => ({ name, like, key: `staff/${currentSwarm.id}/${name}` })),
      );
    }
  }
  if (plan.cleanup?.length) {
    // Creating worktrees can yield to another staffing operation. Recheck before removing anything.
    const latest = create ? current() : live;
    if (create) checkStaffing(latest, plan, lead, ctx.now());
    await cleanWorkspaces(ctx, latest, swarm.id, plan.cleanup);
  }
  return plan;
}

interface StaffingResult {
  swarm: string;
  maxConcurrent?: number;
  maxTurns?: number;
  failure?: ReturnType<typeof confirmFailure>;
  revived?: string[];
  replaced?: string[];
  retired?: string[];
  moved?: string[];
  unconsumed?: string[];
  cleaned?: string[];
  added?: string[];
  leads?: string[];
  workspaces?: Array<{ name: string; workspace: string }>;
  execution?: WorkerExecutionSelection;
}

type StaffingChange = ReturnType<typeof staffingChange>;

function staffingChange(state: WorkflowView, plan: Staffing, lead: string | undefined, now: number, preview?: typeof emit) {
  const { input, execution } = plan;
  if (Object.keys(input).some(key => !['swarm', 'add', 'confirmFailure', 'predecessor', 'capabilities', 'like', 'workspace', 'queue', 'leads', 'under', 'role', 'brief', 'move', 'revive', 'replace', 'retire', 'cleanup', 'maxTurns', 'maxConcurrent', ...EXECUTION_OPTIONS].includes(key))) throw new Error('staff_swarm supports swarm, add, confirmFailure, predecessor, capabilities, like, workspace, harness, model, reasoningEffort, queue, leads, under, role, brief, move, revive, replace, retire, cleanup, maxTurns and maxConcurrent');
  const workspaceWanted = input.workspace !== undefined && input.workspace !== false;
  if (workspaceWanted && state.script?.readOnly) throw new Error('Workspace operations are disabled in read-only workflows');
  if (workspaceWanted && input.add === undefined && input.replace === undefined) throw new Error('workspace binds members named by add or replace');
  if (workspaceWanted && input.add !== undefined && input.replace !== undefined) throw new Error('workspace cannot add and replace members in the same call; make the two changes one after the other');
  if (input.leads !== undefined && lead !== undefined) throw new Error('Only the main agent can give a queue a lead of its own');
  if (input.leads !== undefined && input.add === undefined) throw new Error('leads binds the member that add names');
  if (input.under !== undefined && input.leads === undefined) throw new Error('under names the lead a new lead answers to; give it with leads');
  const chosen = EXECUTION_OPTIONS.some(option => input[option] !== undefined);
  if (chosen && lead !== undefined) throw new Error('Only the main agent can choose the harness or model of new members; a lead adds members like an existing one');
  if (chosen && !execution) throw new Error('The harness and model of the new members were not resolved');
  const swarm = lead === undefined ? runningSwarm(state, input.swarm) : leadSwarm(state, lead);
  if (plan.target && (swarm.id !== plan.target.swarmId || swarm.runId !== plan.target.runId)) throw new Error('Swarm changed during staffing');
  if (input.confirmFailure !== undefined && lead !== undefined) throw new Error('Only the main agent can confirm permanent failure');
  if (input.add === undefined && (input.predecessor !== undefined || input.capabilities !== undefined)) throw new Error('predecessor and capabilities require add');
  if (input.confirmFailure === undefined && input.add === undefined && input.move === undefined && input.revive === undefined && input.replace === undefined && input.retire === undefined && input.cleanup === undefined && input.maxTurns === undefined && input.maxConcurrent === undefined) throw new Error('staff_swarm needs add, move, revive, replace, retire, cleanup, maxTurns or maxConcurrent, or confirmFailure');
  const result: StaffingResult = { swarm: swarm.key };
  return { state, swarm, plan, lead, now, preview, record: preview ?? emit, result, chosen, workspaceWanted };
}

/**
 * Changes to the staff of a running swarm, by the main agent or by the swarm's lead, so that staffing can follow
 * the work without a replay: more members, more wake-ups, failed members put back to work, members retired.
 * A new member runs with the execution binding of an existing one, or with `execution`: the binding the host resolved
 * for the harness and model the main agent named (see `staffSelection`), and in a worktree the host made for it
 * (see `staffWorkspaces`), so code written in parallel stays isolated. A lead cannot name harnesses or models, so a
 * member never reaches those beyond what the script and the main agent chose. Whether a queue gets a lead of its own
 * is likewise the main agent's decision: `leads` makes the one member it adds the lead of those queues.
 */
export function staffSwarm(state: WorkflowView, plan: Staffing, lead: string | undefined, now: number, preview?: typeof emit) {
  const change = staffingChange(state, plan, lead, now, preview);
  const { swarm, result } = change;
  const { input } = plan;
  // Preflight and commit follow the same order. Each step sees what earlier events have changed.
  if (input.confirmFailure !== undefined) result.failure = confirmFailure(state, swarm, input.confirmFailure, now, change.record);
  adjustLimits(change);
  changeMembers(change);
  if (input.move !== undefined) moveMembers(change);
  if (input.cleanup !== undefined) result.cleaned = applyCleanup(state, swarm, input.cleanup, plan, preview);
  if (input.add !== undefined) addMembers(change);
  return result;
}

function adjustLimits({ state, swarm, lead, plan: { input }, record, result }: StaffingChange): void {
  if (input.maxConcurrent !== undefined) {
    // How many workers run at once is the budget the main agent started the workflow with, so only it changes it.
    if (lead !== undefined) throw new Error('Only the main agent can change maxConcurrent');
    if (state.parent) throw new Error('A child workflow runs within its root\'s concurrency; change the root workflow');
    const maxConcurrent = boundedInteger(input.maxConcurrent, state.definition.maxConcurrentWorkers, 1, MAX_CONCURRENT_WORKERS);
    if (maxConcurrent !== state.definition.maxConcurrentWorkers) record(state, { type: 'concurrency_changed', maxConcurrentWorkers: maxConcurrent });
    result.maxConcurrent = maxConcurrent;
  }
  if (input.maxTurns !== undefined) {
    const maxTurns = boundedInteger(input.maxTurns, swarm.maxTurns, 1, SWARM_MAX_TURNS);
    if (maxTurns < swarm.maxTurns) throw new Error(`maxTurns can only be raised; it is ${swarm.maxTurns}`);
    if (maxTurns > swarm.maxTurns) record(state, { type: 'swarm_turns_extended', swarmId: swarm.id, maxTurns });
    result.maxTurns = maxTurns;
  }
}

function changeMembers({ state, swarm, lead, plan, preview, result }: StaffingChange): void {
  const { input } = plan;
  if (input.revive !== undefined) {
    const names = input.revive === 'failed' ? swarm.members.filter(member => canRevive(state, member)).map(member => member.name)
      : Array.isArray(input.revive) ? input.revive.map(name => scriptText(name, 'member name', 100)) : undefined;
    if (!names) throw new Error('revive is "failed" or an array of member names');
    for (const name of names) changeMember(state, swarm, name, { kind: 'revive' }, preview, plan.cleaning);
    result.revived = names;
  }
  if (input.replace !== undefined) {
    // The member goes on under its name in a new session, for when the session is what is wrong (it fails on every
    // request, or it is full): what is addressed to the name stays with it, which a new member would not inherit.
    if (!Array.isArray(input.replace) || !input.replace.length) throw new Error('replace is an array of member names');
    if (input.add !== undefined) throw new Error('brief would go to the members that add names and to the sessions that replace starts; make the two changes one after the other');
    const names = input.replace.map(name => scriptText(name, 'member name', 100));
    if (new Set(names).size !== names.length) throw new Error('Member names must be unique');
    const brief = input.brief === undefined ? undefined : scriptText(input.brief, 'member brief', 4000);
    const workspaceWanted = input.workspace !== undefined && input.workspace !== false;
    if (!preview && workspaceWanted && names.some(name => !plan.workspaces?.[name])) {
      throw new Error('The replacement worktrees were not resolved');
    }
    for (const name of names) {
      changeMember(state, swarm, name, {
        kind: 'replace', by: lead, brief,
        ...(workspaceWanted && !preview ? { workspace: plan.workspaces![name]! } : {}),
      }, preview, plan.cleaning);
    }
    result.replaced = names;
    if (!preview && workspaceWanted) {
      result.workspaces = names.map(name => ({ name, workspace: plan.workspaces![name]! }));
    }
  }
  if (input.retire !== undefined) {
    if (!Array.isArray(input.retire) || !input.retire.length) throw new Error('retire is an array of member names');
    const names = input.retire.map(name => scriptText(name, 'member name', 100));
    for (const name of names) changeMember(state, swarm, name, { kind: 'retire' }, preview);
    result.retired = names;
  }
}

function moveMembers({ state, swarm, plan: { input }, record, result }: StaffingChange): void {
  // Members follow the work: where one queue has more than its members can do and another has members without
  // work, moving them is the alternative to making up work for the idle ones or retiring them.
  if (!Array.isArray(input.move) || !input.move.length || input.move.length > 256) throw new Error('move is an array of 1–256 member names; queue names the work queue they go to');
  if (input.queue === undefined) throw new Error('move needs queue, the work queue the members go to');
  const to = queueName(input.queue);
  if (queueControl(state, to)?.closedAt !== undefined) throw new Error(`Work queue "${to}" is closed and takes no more work`);
  const described = role(input.role);
  const moving = new Map<string, string>();
  for (const name of input.move.map(name => scriptText(name, 'member name', 100))) {
    const member = swarm.members.find(item => item.name === name);
    if (!member) throw new Error('Unknown swarm member: ' + name);
    if (!isStaffed(member)) throw new Error(`Member ${name} has stopped`);
    if (!member.queue || coordinates(swarm, member)) throw new Error(`Member ${name} does not consume a work queue; move takes the members of one queue to the work of another`);
    if (member.queue !== to) moving.set(name, member.queue);
  }
  if (moving.size) openQueue(state, to, record);
  // The item a member holds stays its own to finish; what was kept for it in the queue it leaves opens to that queue.
  for (const name of moving.keys()) record(state, { type: 'swarm_member_moved', swarmId: swarm.id, member: name, queue: to, ...(described === undefined ? {} : { role: described }) });
  result.moved = [...moving.keys()];
  // A queue that lost its last member keeps its unfinished items, which nobody will take until one is moved back.
  const unconsumed = [...new Set(moving.values())].filter(name => !swarm.members.some(member => member.queue === name && isStaffed(member)) && unfinishedWork(state, name));
  if (unconsumed.length) result.unconsumed = unconsumed;
}

function addMembers(change: StaffingChange): void {
  const { state, swarm, now, chosen, workspaceWanted, preview, record, result } = change;
  const { input, execution, workspaces } = change.plan;
  if (!Array.isArray(input.add) || !input.add.length || input.add.length > 256) throw new Error('add is an array of 1–256 new member names');
  const names = input.add.map(memberName);
  if (new Set(names).size !== names.length) throw new Error('Member names must be unique');
  assertRoomFor(swarm, names);
  const predecessor = input.predecessor === undefined ? undefined : memberName(input.predecessor);
  const ticket = membership(swarm).tickets.find(entry => entry.name === predecessor);
  if (predecessor && (!ticket || names.length !== 1 || input.leads !== undefined)) throw new Error('A predecessor requires one fresh worker for an open vacancy');
  const like = likeMember(swarm, input.like ?? predecessor);
  const skills = input.capabilities === undefined ? like.capabilities : capabilities(input.capabilities);
  const binding = chosen ? execution! : like.execution as WorkerExecution;
  const led = input.leads === undefined ? undefined : ledQueues(input.leads);
  if (led) {
    if (!swarm.lead) throw new Error('The lead of a queue reports to the swarm lead, and this swarm has none');
    if (names.length !== 1) throw new Error('leads makes one member the lead of its queues; add that member alone');
    if (input.queue !== undefined) throw new Error('A member that leads queues plans their work and does not consume a queue');
    const taken = led.find(name => queueLead(swarm, name));
    if (taken) throw new Error(`Queue "${taken}" already has a lead: ${queueLead(swarm, taken)!.name}`);
    for (const name of led) openQueue(state, name, record);
  }
  // The lead the new lead answers to, when that is not the lead of the swarm.
  const under = input.under === undefined ? undefined : scriptText(input.under, 'under', 100).replace(/^@/, '');
  if (under !== undefined && !led) throw new Error('under names the lead a new lead answers to; give it with leads');
  if (under !== undefined && !swarm.members.some(member => member.name === under && isStaffed(member) && member.leads?.length)) {
    throw new Error(`under names a running member that leads queues; "${under.slice(0, 60)}" is not one (a lead answers to the swarm lead when it names none)`);
  }
  // A member that leads queues takes over the binding of the member it is added like, but neither its queue nor its role.
  const queue = led ? undefined : input.queue === undefined ? ticket?.queue ?? like.queue ?? (swarm.lead ? 'default' : undefined) : queueName(input.queue);
  if (ticket && ticket.queue !== queue) throw new Error('A successor must join its predecessor’s queue');
  const brief = input.brief === undefined ? undefined : scriptText(input.brief, 'member brief', 4000);
  const described = input.role === undefined ? (led ? undefined : like.role) : role(input.role);
  if (workspaceWanted && like.workflowTool) throw new Error('Workspace v1 does not support nested workflow delegation');
  if (!preview && workspaceWanted && names.some(name => !workspaces?.[name])) throw new Error('The worktrees of the new members were not resolved');
  if (queue) openQueue(state, queue, record);
  for (const name of names) {
    if (nameTaken(state, name)) throw new Error('Member name is already used in this workflow: ' + name);
    const workspace = workspaceWanted ? workspaces?.[name] : undefined;
    record(state, { type: 'swarm_member_added', swarmId: swarm.id, member: { name, execution: binding, turns: 0, added: true,
      ...(predecessor ? { predecessor } : {}), ...(skills ? { capabilities: [...skills] } : {}),
      ...(workspace ? { workspace } : {}),
      ...(described !== undefined ? { role: described } : {}), ...(brief !== undefined ? { brief } : {}), ...(like.workflowTool ? { workflowTool: true } : {}), ...(queue ? { queue } : {}),
      ...(led ? { leads: led, ...(under ? { under } : {}) } : {}) } });
  }
  if (led && !preview) {
    // The members already running were told who leads what in their first turn: the announcement brings them up to
    // date at their next one, and the post wakes the swarm's lead, which now has a part of the work to hand over.
    const text = `Member "${names[0]}" now leads ${led.length > 1 ? 'queues' : 'queue'} ${quoted(led)}: it plans their work, reads the results of their items and answers for what waits in them. `
      + `Members that consume ${led.length > 1 ? 'these queues' : 'this queue'}: it is the lead you ask. Lead: say in your status what its part must deliver, and let it split the work.`;
    const head = swarm.lead;
    systemPost(state, { text, topic: BOARD_ANNOUNCE_TOPIC, ...(head && state.agents?.some(agent => agent.key === head) ? { to: [head] } : {}) }, now);
    result.leads = led;
  }
  result.added = names;
  if (!preview && workspaceWanted) result.workspaces = names.map(name => ({ name, workspace: workspaces![name]! }));
  if (chosen) result.execution = { agentKind: binding.agentKind, ...binding.modelSettings };
}

/**
 * A system post in a topic of its own that must not undo the change it reports. It quotes names and members' text,
 * so an @name in it names nobody. A board that is out of topics takes the post without one; a board that cannot take
 * it at all goes without it.
 */
function systemPost(state: WorkflowView, input: { text: string; to?: string[]; topic: string }, now: number): void {
  for (const topic of [input.topic, undefined]) {
    try { postToBoard(state, { author: 'system' }, { ...input, topic }, now, { literal: true }); return; } catch {}
  }
}
