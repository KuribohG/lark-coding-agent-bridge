import { randomUUID } from 'node:crypto';
import { freezeWorkClaims, holdWorkClaims, keepSubmissions, recoverSwarmClaims, releaseWorkClaims, returnSubmissions } from './work-queue';
import { workerSelection } from './execution';
import { scriptArgs, scriptText, SCRIPT_MAX_REVISIONS } from './script-contract';
import { acknowledge, addArtifact, BUSY, sameRoot } from './kernel-state';
import { emit } from './kernel-store';
import { recoverCleanups } from './swarm-workspaces';
import type { KernelContext } from './kernel-context';
import type { WorkflowState, WorkflowView } from './types';

export const RESUME_ROOT_CHANGED = 'root_changed';
export const RESUME_DEADLINE = 'deadline';
/** How long after a restart a member may take to resume the turn whose work claim was kept for it. */
const CLAIM_ADOPTION_MS = 10 * 60_000;

/** Restart handling: retiring what the previous process left running, and explicit or automatic script replay. */
export class RestartRecovery {
  constructor(private readonly ctx: KernelContext) {}

  retireInterrupted(): void {
    const { store } = this.ctx;
    // The last heartbeat approximates when the previous process stopped; the outage does not count toward deadlines.
    const beat = store.heartbeat();
    const since = Number.isFinite(beat) && beat > 0 ? Math.min(beat, this.ctx.now()) : this.ctx.now();
    const resumable = (state: WorkflowView) => state.status === 'active' && ['queued', 'running'].includes(state.script!.status);
    // Roots whose scripts this restart replays on its own, now or because an earlier restart never got to it.
    const resuming = new Set(store.list().filter(state => !state.parent && (resumable(state) || state.status === 'interrupted' && state.restart?.resume))
      .map(state => state.workflowId));
    for (const state of store.list()) store.transact(() => {
      recoverCleanups(this.ctx, state);
      const governed = Boolean(this.ctx.host.executionLedger);
      if (!governed && state.swarms?.length) {
        const hosted = new Set(this.ctx.hosts.list().filter(row => row.workflowId === state.workflowId).map(row => row.taskId));
        this.ctx.hosts.discardTasks(state.workflowId, recoverSwarmClaims(state, this.ctx.now(), hosted));
      }
      // Standalone turns can continue a hosted process. Swarm workers must pull again.
      const keep = !governed && resuming.has(state.parent?.rootWorkflowId ?? state.workflowId) && ['active', 'interrupted'].includes(state.status);
      // Workflows a previous restart already interrupted have nothing left to retire.
      // Cancellation remains authoritative until the last outstanding execution settles.
      if (!(governed && state.status === 'cancelling') && (state.status !== 'interrupted' || state.script!.status !== 'interrupted')) {
        emit(state, { type: 'workflow_interrupted', ...(state.status !== 'interrupted'
          ? { restart: { since, resume: !state.parent && resumable(state) } } : {}) });
      }
      // The landing queue did not survive the restart. Where the workflow is replayed by itself the queue is handed
      // what it held once that has happened (`resumeSubmissions`); elsewhere it goes back to the members.
      if (keep && this.ctx.host.reboard) keepSubmissions(state, this.ctx.now() + CLAIM_ADOPTION_MS);
      else if (!['completed', 'cancelled'].includes(state.status)) returnSubmissions(state, this.ctx.now());
      if (governed) freezeWorkClaims(state, 'Host restart; execution settlement requires reconciliation');
      else if (keep) holdWorkClaims(state, this.ctx.now() + CLAIM_ADOPTION_MS);
      else this.dropClaims(state);
      // A caller that had started a child workflow had nothing left to do in that turn but to end it, and what it says
      // then is not its answer. A process that survived is not continued: the caller resumes in its session with the
      // child's result. A shutdown has already marked such a turn interrupted, a crash has left it running.
      if (!governed) this.ctx.hosts.discardTasks(state.workflowId, state.tasks.filter(task => task.waitingWorkflowId).map(task => task.taskId));
      for (const task of state.tasks) if (BUSY.has(task.status) || task.status === 'waiting_workflow' || task.status === 'waiting_input') {
        if (governed && task.attempts.length) {
          // Older snapshots recorded the stop only on the task.
          if (task.status === 'cancelling' && !task.attempts.at(-1)?.cancelRequested)
            emit(state, { type: 'execution_stop_requested', taskId: task.taskId });
          emit(state, { type: 'execution_uncertain', taskId: task.taskId, error: 'Bridge restarted; native execution requires reconciliation.' });
        } else emit(state, { type: 'task_interrupted', taskId: task.taskId, error: 'Bridge restarted; explicitly replay the script to continue.' });
      }
    }, 'restart');
  }

  /** Nothing replays these turns on its own, so their claims return to the queue. */
  private dropClaims(state: WorkflowView): void {
    // A surviving worker could not submit a released claim; its turn restarts instead.
    this.ctx.hosts.discardTasks(state.workflowId, (state.workQueue?.claims ?? []).filter(claim => claim.status === 'active').map(claim => claim.taskId));
    releaseWorkClaims(state, this.ctx.now(), 'Bridge restarted; explicitly replay to continue');
  }

  /** Interrupted time does not count toward the deadline; restore it once when the workflow is replayed. */
  resumeClock(state: WorkflowView): void {
    if (state.status !== 'interrupted' || !state.restart) return;
    emit(state, { type: 'clock_resumed', deadlineAt: state.deadlineAt + (this.ctx.host.executionLedger ? 0 : Math.max(0, this.ctx.now() - state.restart.since)) });
  }

  /** Replays root scripts that a restart interrupted mid-run; anything else still waits for an explicit replay. */
  async resumeAfterRestart(): Promise<Array<{ state: WorkflowState; resumed: boolean; reason?: string }>> {
    const { store } = this.ctx;
    const outcomes: Array<{ state: WorkflowState; resumed: boolean; reason?: string }> = [];
    const interrupted = store.list().filter(state => !state.parent && state.status === 'interrupted' && state.restart?.resume)
      .map(state => ({ scopeId: state.root.scopeId, workflowId: state.workflowId }));
    for (const { scopeId, workflowId } of interrupted) {
      let reason: string | undefined;
      try {
        const root = await this.ctx.host.resolveRoot(scopeId);
        if (this.ctx.closed) break;
        const state = store.state(scopeId, workflowId);
        if (!state || state.status !== 'interrupted' || !state.restart?.resume) continue;
        if (!root || !sameRoot(root, state.root)) throw new Error(RESUME_ROOT_CHANGED);
        store.transact(() => {
          this.resumeClock(state);
          if (this.ctx.now() >= state.deadlineAt) throw new Error(RESUME_DEADLINE);
          this.replayScript(state, {}, true);
        }, 'restart');
      } catch (error) { reason = error instanceof Error ? error.message : String(error); }
      if (this.ctx.closed) break;
      const current = store.state(scopeId, workflowId);
      if (!current) continue;
      if (reason === undefined) { outcomes.push({ state: store.public(current), resumed: true }); continue; }
      if (current.status !== 'interrupted' || !current.restart?.resume) continue;
      // Leave it interrupted for an explicit decision; do not retry automatically on every restart.
      store.transact(() => {
        emit(current, { type: 'restart_resume_disabled' });
        // The claims were kept for a replay that is not coming, and so was what the landing queue held.
        if (!this.ctx.host.executionLedger) for (const member of store.tree(current)) { returnSubmissions(member, this.ctx.now()); this.dropClaims(member); }
      }, 'restart');
      outcomes.push({ state: store.public(current), resumed: false, reason });
    }
    return outcomes;
  }

  replayScript(state: WorkflowView, args: Record<string, unknown>, automatic = false): void {
    const now = this.ctx.now;
    const script = state.script;
    if (!script) throw new Error('Not a script workflow');
    this.resumeClock(state);
    if (['queued', 'running'].includes(script.status) || state.tasks.some(task => BUSY.has(task.status))) throw new Error('Stop or pause the script and wait for workers to finish before replay');
    const children=this.ctx.store.descendants(state);
    if (children.some(child=>child.tasks.some(task=>BUSY.has(task.status)))) throw new Error('Wait for child workflow workers to stop before replay');
    // The limit bounds replays someone asked for; a bridge restart must not use them up.
    if (!automatic && script.revision >= SCRIPT_MAX_REVISIONS) throw new Error('Script replay limit reached');
    if (args.script !== undefined || Object.hasOwn(args, 'args') || args.execution !== undefined || !script.planRef) {
      scriptText(args.plan, 'updated plan', 12_000);
    }
    const planRef = args.plan !== undefined ? addArtifact(state, 'workflow-plan', scriptText(args.plan, 'plan', 12_000), now).ref : undefined;
    const sourceRef = args.script !== undefined ? addArtifact(state, 'workflow-script', scriptText(args.script, 'script'), now).ref : undefined;
    emit(state, { type: 'script_replayed', runId: randomUUID(), counted: !automatic,
      ...(planRef ? { planRef } : {}), ...(sourceRef ? { sourceRef } : {}),
      ...(Object.hasOwn(args, 'args') ? { args: { value: scriptArgs(args.args) } } : {}),
      ...(args.execution !== undefined ? { defaults: workerSelection(args.execution, state.root, this.ctx.host) } : {}) });
    acknowledge(state, state.events.filter(event => ['script_result_ready', 'script_failed'].includes(event.kind)), now());
    for (const child of children.filter(child=>child.parent!.workflowId===state.workflowId && ['paused','interrupted'].includes(child.status))) {
      this.replayScript(child, {}, automatic);
    }
  }
}
