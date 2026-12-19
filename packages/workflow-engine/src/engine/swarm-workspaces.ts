import type { KernelContext } from './kernel-context';
import { emit, type CleanupSelection } from './kernel-store';
import { scriptText } from './script-contract';
import { workflowDigest } from './digest';
import type { MemberView, SwarmView, WorkflowView } from './types';

type CleanupTarget = CleanupSelection['targets'][number];
export interface CleanupPlan {
  cleanup?: CleanupTarget[];
  cleaning?: ReadonlySet<string>;
}

export function workspaceOptions(value: unknown): Record<string, unknown> {
  const given = value === true ? {} : value as Record<string, unknown>;
  if (!given || typeof given !== 'object' || Array.isArray(given) || Object.keys(given).some(key => !['base', 'repo', 'isolation'].includes(key))) throw new Error('workspace is true or an object with base, repo and isolation');
  return given;
}

export interface WorkspaceRequest {
  name: string;
  like: MemberView;
  key: string;
}

/**
 * Create one worktree per validated member in a staffing request that asks for worktrees. A member added without one
 * runs in the workflow's own checkout, where editing code races the main agent and the other members, and cannot
 * submit work through a landing branch. Creation is the host operation behind the script's `createWorkspace` with
 * `wait: false`, keyed by the staffing operation, so a retried call reuses the worktree it already recorded and a
 * later replacement gets a fresh one. `staffSwarm` binds the IDs in the change that adds or replaces the members.
 */
export async function staffWorkspaces(ctx: KernelContext, state: WorkflowView, given: Record<string, unknown>, requests: WorkspaceRequest[]) {
  const signal = new AbortController().signal;
  // One view for the whole staffing call: every member's worktree is created against the same state snapshot.
  const view = ctx.store.workspaceView(state);
  // A member works where the member it is copied from works: unless the call says otherwise, its worktree comes from
  // the same repository and is kept apart from it the same way. The workflow's own directory is the repository only
  // for a member without a worktree, and under a bridge that directory is often no checkout at all.
  const made = await Promise.all(requests.map(async ({ name, like, key }) => {
    const origin = like.workspace !== undefined && (given.repo === undefined || given.isolation === undefined)
      ? await ctx.host.workspaceOrigin?.(view, like.workspace) : undefined;
    const options = { ...origin, ...given };
    // The call does not wait for the files of each worktree: the members are added at once, and each takes its first
    // turn when its own worktree is ready. Those with work waiting have theirs written first (see `want`).
    const created = await ctx.host.workspace!(view, { kind: 'create', key, wait: false, ...options }, signal) as { id?: unknown };
    if (typeof created?.id !== 'string') throw new Error('Workspace creation did not return an ID');
    return [name, created.id] as const;
  }));
  return Object.fromEntries(made);
}

/** Stable operation-scoped keys: retries reuse a worktree, later replacements get a new one. */
export function replacementWorkspaceRequests(
  swarm: SwarmView,
  names: string[],
  operationDigest: string,
): WorkspaceRequest[] {
  const operation = workflowDigest(operationDigest).slice(0, 20);
  return names.map(name => {
    const like = swarm.members.find(member => member.name === name);
    if (!like) throw new Error('Unknown swarm member: ' + name);
    return { name, like, key: `staff/replace/${swarm.id}/${operation}/${name}` };
  });
}

/** The members a cleanup names: those it lists, or every retired member that still holds a worktree. */
function cleanupNames(swarm: SwarmView, value: unknown): string[] {
  const names = value === 'retired'
    ? swarm.members.filter(member => member.stopped === 'retired' && member.workspace && !member.cleaned).map(member => member.name)
    : Array.isArray(value) ? value.map(name => scriptText(name, 'member name', 100)) : undefined;
  if (!names) throw new Error('cleanup is "retired" or an array of member names');
  if (names.length > 256) throw new Error('cleanup names at most 256 members');
  if (new Set(names).size !== names.length) throw new Error('Member names must be unique');
  return names;
}

/** The members whose worktrees a cleanup may release; already-cleaned ones are left out. */
function pendingCleanup(swarm: SwarmView, names: string[], retiredOnly: boolean, cleaning?: ReadonlySet<string>): CleanupTarget[] {
  return names.flatMap(name => {
    const member = swarm.members.find(item => item.name === name);
    if (!member) throw new Error('Unknown swarm member: ' + name);
    if (member.cleaned) return [];
    if (!member.stopped) throw new Error(`Member ${name} is still running; retire it before cleaning its worktree`);
    if (retiredOnly && member.stopped !== 'retired') throw new Error('The members selected for cleanup are no longer retired');
    if (!member.workspace) throw new Error(`Member ${name} has no managed worktree`);
    if (cleaning?.has(member.workspace)) throw new Error(`Member ${name}'s worktree is being cleaned`);
    return [{ name, workspace: member.workspace }];
  });
}

/** A retry may drop completed removals. A replay gets a new run ID, but cannot retarget the swarm or a member's worktree. */
export function selectCleanup(swarm: SwarmView, value: unknown, prior?: CleanupSelection) {
  if (prior && prior.swarmId !== swarm.id) throw new Error('Swarm changed during staffing');
  const names = prior ? prior.targets.map(item => item.name) : cleanupNames(swarm, value);
  const targets = pendingCleanup(swarm, names, value === 'retired');
  if (prior) verifyTargets(targets, prior.targets);
  return targets;
}

function verifyTargets(pending: CleanupTarget[], targets: CleanupTarget[]): void {
  const selected = new Map(targets.map(item => [item.name, item.workspace]));
  if (pending.some(item => selected.get(item.name) !== item.workspace)) throw new Error('The worktrees selected for cleanup changed during staffing');
}

/** A preview applies the same events to a draft. At commit the host's removals may already be in the journal. */
export function applyCleanup(state: WorkflowView, swarm: SwarmView, value: unknown, plan: CleanupPlan, preview?: typeof emit): string[] {
  const targets = plan.cleanup ?? [];
  const record = preview ?? emit;
  // A wildcard is expanded only once. A retirement during creation must never widen this operation.
  const names = value === 'retired' && plan.cleanup ? targets.map(item => item.name) : cleanupNames(swarm, value);
  const pending = pendingCleanup(swarm, names, value === 'retired', plan.cleaning);
  if (targets.some(item => !names.includes(item.name)) || (preview && pending.length !== targets.length)) {
    throw new Error('The members selected for cleanup changed during staffing');
  }
  verifyTargets(pending, targets);
  for (const item of pending) record(state, { type: 'swarm_member_workspace_cleaned', swarmId: swarm.id, member: item.name });
  return targets.map(item => item.name);
}

function removed(ctx: KernelContext, state: WorkflowView, workspace: string): boolean {
  try { return ctx.host.workspaceRemoved?.(state.root, state.workflowId, workspace) ?? false; }
  catch (error) {
    ctx.log.warn('workspace-removal-lookup-failed', { workflowId: state.workflowId, workspace, error: String(error) });
    return false;
  }
}

/** Git cannot roll back with the rest of a staffing request. Journal confirmed removals even if a sibling failed. */
export async function cleanWorkspaces(ctx: KernelContext, state: WorkflowView, swarmId: string, targets: CleanupTarget[]): Promise<void> {
  const { cleaningWorkspaces, store } = ctx;
  // The last preflight checked the whole batch. Reserve it before the first await.
  for (const item of targets) cleaningWorkspaces.add(item.workspace);
  try {
    const view = store.workspaceView(state);
    const signal = new AbortController().signal;
    const results = await Promise.allSettled(targets.map(async item => ctx.host.workspace!(view,
      { kind: 'cleanup', key: `staff/cleanup/${swarmId}/${item.name}`, workspace: item.workspace }, signal)));
    store.transact(() => {
      const live = store.state(state.root.scopeId, state.workflowId);
      const swarm = live?.swarms?.find(item => item.id === swarmId);
      if (!live || !swarm) return;
      for (const [index, target] of targets.entries()) {
        const member = swarm.members.find(item => item.name === target.name);
        if (!member?.stopped || member.workspace !== target.workspace) continue;
        // The host can fail after recording removal, e.g. while retiring a landing train.
        if (results[index]!.status === 'fulfilled' || removed(ctx, live, target.workspace)) {
          emit(live, { type: 'swarm_member_workspace_cleaned', swarmId, member: target.name });
        }
      }
    }, 'staff:cleanup');
    const failed = results.find(result => result.status === 'rejected');
    if (failed) throw failed.reason;
  } finally {
    for (const item of targets) cleaningWorkspaces.delete(item.workspace);
  }
}

/** Repair the gap between the host's commit and ours before a replay can revive a member. Never run Git here. */
export function recoverCleanups(ctx: KernelContext, state: WorkflowView): void {
  if (!ctx.host.workspaceRemoved) return;
  for (const swarm of state.swarms ?? []) for (const member of swarm.members) {
    if (member.stopped && member.workspace && !member.cleaned && removed(ctx, state, member.workspace)) {
      emit(state, { type: 'swarm_member_workspace_cleaned', swarmId: swarm.id, member: member.name });
    }
  }
}
