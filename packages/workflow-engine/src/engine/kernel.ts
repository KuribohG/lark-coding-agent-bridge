import { silentLogger } from './ports';
import { ChildWorkflows } from './kernel-children';
import type { KernelContext } from './kernel-context';
import { WorkflowLifecycle } from './kernel-lifecycle';
import { KernelOperations } from './kernel-operations';
import { RestartRecovery } from './kernel-recovery';
import { WorkflowScheduler } from './kernel-scheduler';
import { ScriptApi } from './kernel-script-api';
import { settleEventWaits } from './event-waits';
import { BUSY } from './kernel-state';
import { scratchSlots } from './scratch';
import { WorkflowStore } from './kernel-store';
import { resumeSubmissions } from './tools/work-queue';
import type { NativeIdKind, WorkflowCaller, WorkflowEvent, WorkflowHost, WorkflowLogger, WorkflowState, WorkflowView } from './types';
import { WorkerHosts, type WorkerHostRecord } from './worker-hosts';

export { RESUME_DEADLINE, RESUME_ROOT_CHANGED } from './kernel-recovery';

/** Concrete wiring of KernelContext. Collaborators keep a reference and call each other only at call time. */
class KernelParts implements KernelContext {
  closed = false;
  readonly store: WorkflowStore;
  readonly cleaningWorkspaces = new Set<string>();
  readonly hosts: WorkerHosts;
  readonly scheduler: WorkflowScheduler;
  readonly children: ChildWorkflows;
  readonly lifecycle: WorkflowLifecycle;
  readonly recovery: RestartRecovery;
  readonly scripts: ScriptApi;
  readonly operations: KernelOperations;

  constructor(path: string, readonly host: WorkflowHost, readonly now: () => number) {
    // Whatever an operation changed, the waits it satisfied settle in the same commit.
    this.store = new WorkflowStore(path, now, {
      policy: state => { settleEventWaits(state, now()); },
      // A host listener that throws must not make a committed operation look failed to its caller.
      listenerFailed: error => this.log.warn('change-listener-failed', { error: String(error) }),
      backgroundCheckpoint: true,
      searchLogger: this.log,
      checkpointFailed: error => this.log.warn('background-checkpoint-unavailable', { error: String(error) }),
      snapshotFailed: error => this.log.warn('snapshot-write-failed', { error: String(error) }),
      loadFailed: (workflowId, error) => this.log.warn('workflow-unreadable', { workflowId, error: error.message }),
    });
    this.hosts = new WorkerHosts(this.store.db);
    this.scheduler = new WorkflowScheduler(this);
    this.children = new ChildWorkflows(this);
    this.lifecycle = new WorkflowLifecycle(this);
    this.recovery = new RestartRecovery(this);
    this.scripts = new ScriptApi(this);
    this.operations = new KernelOperations(this);
  }

  get log(): WorkflowLogger { return this.host.log ?? silentLogger; }

  nativeIdKind(agentKind: string): NativeIdKind {
    return this.host.nativeIdKind?.(agentKind) ?? 'sessionId';
  }
}

/**
 * Bridge-owned state. No model or CLI process opens this database.
 * The kernel is a facade over the collaborators wired in KernelParts. Workflow states it returns are detached copies
 * in the public shape; the live in-memory states stay inside the engine.
 */
export class WorkflowKernel {
  private readonly ctx: KernelParts;

  constructor(path: string, host: WorkflowHost, now = Date.now) {
    this.ctx = new KernelParts(path, host, now);
    const legacy = this.ctx.store.legacyUnfinished();
    if (legacy) this.ctx.log.warn('legacy-workflows-ignored', { count: legacy });
    this.ctx.recovery.retireInterrupted();
  }

  private copy(state: WorkflowView | undefined): WorkflowState | undefined {
    return state && this.ctx.store.public(state);
  }

  state(scopeId: string, workflowId?: string): WorkflowState | undefined {
    return this.copy(this.ctx.store.state(scopeId, workflowId));
  }

  context(scopeId: string): string {
    return this.contextWithEvents(scopeId).instructions;
  }

  /** IDs are taken from the same bounded summary that goes into the prompt. */
  contextWithEvents(scopeId: string): { instructions: string; eventIds: string[] } {
    const state = this.ctx.store.state(scopeId);
    if (!state) return {
      instructions: '当前没有绑定工作流；仅 /workflow start 或 /workflow script 命令授权的本轮可调用 run_script。',
      eventIds: [],
    };
    const summary = this.ctx.operations.summary(state, true);
    return {
      instructions: `${state.definition.mainInstructions}\n<workflow_context source="bridge">\n${JSON.stringify(summary)}\n</workflow_context>`,
      eventIds: summary.events.map(event => event.id),
    };
  }

  /** A few lines on the scope's workflow for a turn that may inspect it; `status` has the rest. */
  brief(scopeId: string): string | undefined {
    const state = this.ctx.store.state(scopeId);
    if (!state) return undefined;
    const tasks: Record<string, number> = { ...state.archived?.statuses };
    for (const task of state.tasks) tasks[task.status] = (tasks[task.status] ?? 0) + 1;
    return JSON.stringify({ workflowId: state.workflowId, name: state.script?.name, status: state.status, scriptStatus: state.script?.status,
      stateVersion: state.stateVersion, goalPreview: state.goal.slice(0, 200), ...(state.charter ? { goalVersion: state.charter.version } : {}), deadlineAt: new Date(state.deadlineAt).toISOString(), tasks,
      scriptLogs: state.script?.logs.slice(-3), unacknowledgedEvents: state.events.filter(event => !event.acknowledged).length });
  }

  latest(scopeId: string): WorkflowState | undefined {
    return this.copy(this.ctx.store.latest(scopeId));
  }

  call(caller: WorkflowCaller, method: string, args: Record<string, unknown>): Promise<unknown> {
    return this.ctx.operations.call(caller, method, args);
  }

  waitingForChild(scopeId: string, workflowId: string, taskId: string, attemptId: string): boolean {
    return this.ctx.children.waitingForChild(scopeId, workflowId, taskId, attemptId);
  }

  /** Any committed change to a workflow of this scope. */
  onChange(scopeId: string, listener: () => void): () => void {
    return this.ctx.store.onChange(scopeId, listener);
  }

  /** Committed changes of one workflow on the given topics: `task:<id>`, `wait:<id>`, `pool`, `mailbox`, `lifecycle`. */
  watch(workflowId: string, topics: string[], listener: () => void): () => void {
    return this.ctx.store.watch(workflowId, topics, listener);
  }

  /** Every commit that changed a workflow. */
  onCommit(listener: () => void): () => void {
    return this.ctx.store.onCommit(listener);
  }

  /** Unfinished work, for host idle checks: scripts queued or running and tasks still executing. */
  activity(): { scripts: number; tasks: number } {
    let scripts = 0, tasks = 0;
    for (const state of this.ctx.store.list()) {
      if (state.status === 'active' && ['queued', 'running'].includes(state.script?.status ?? '')) scripts++;
      tasks += state.tasks.filter(task => BUSY.has(task.status)).length;
    }
    return { scripts, tasks };
  }

  /**
   * Who still owns a scratch directory: for each unfinished workflow, the slots in use (see scratchSlots), or
   * undefined for a workflow whose journal cannot be read, so nothing of it is taken for abandoned.
   */
  scratchOwners(): Map<string, Set<string> | undefined> {
    const owners = new Map<string, Set<string> | undefined>(this.ctx.store.openIds().map(id => [id, undefined]));
    for (const state of this.ctx.store.list()) owners.set(state.workflowId, scratchSlots(state));
    return owners;
  }

  /** The workflows that have not ended, whether or not their journal can be read. */
  unfinished(): Set<string> { return new Set(this.ctx.store.openIds()); }

  queuedScripts(): WorkflowState[] {
    return this.ctx.scripts.queuedScripts().map(state => this.ctx.store.public(state));
  }

  beginScript(scopeId: string, workflowId: string): { state: WorkflowState; source: string } | undefined {
    return this.ctx.scripts.beginScript(scopeId, workflowId);
  }

  /** Whether this run of the workflow's script is still the one executing. */
  scriptRunning(scopeId: string, workflowId: string, runId: string): boolean {
    const state = this.ctx.store.state(scopeId, workflowId);
    return state?.status === 'active' && state.script?.status === 'running' && state.script.runId === runId;
  }

  scriptAgent(scopeId: string, workflowId: string, runId: string, input: unknown, managed = false): Promise<{ taskId: string; output: 'text' | 'json' }> {
    return this.ctx.scripts.scriptAgent(scopeId, workflowId, runId, input, managed);
  }

  scriptWorkspace(scopeId: string, workflowId: string, runId: string, input: unknown, signal: AbortSignal): Promise<unknown> {
    return this.ctx.scripts.scriptWorkspace(scopeId, workflowId, runId, input, signal);
  }

  scriptControl(scopeId: string, workflowId: string, runId: string, input: unknown): Promise<{ kind: string; taskId?: string; output?: 'text' | 'json'; waitId?: string }> {
    return this.ctx.scripts.scriptControl(scopeId, workflowId, runId, input);
  }

  scriptControlResult(scopeId: string, workflowId: string, runId: string, call: { kind: string; taskId?: string; waitId?: string }): unknown | undefined {
    return this.ctx.scripts.scriptControlResult(scopeId, workflowId, runId, call);
  }

  scriptWork(scopeId: string, workflowId: string, runId: string, input: unknown): Promise<unknown> {
    return this.ctx.scripts.scriptWork(scopeId, workflowId, runId, input);
  }

  scriptLandingSettled(scopeId: string, workflowId: string, runId: string): true | undefined {
    return this.ctx.scripts.scriptLandingSettled(scopeId, workflowId, runId);
  }

  scriptSwarmResult(scopeId: string, workflowId: string, runId: string, key: string): unknown | undefined {
    return this.ctx.scripts.scriptSwarmResult(scopeId, workflowId, runId, key);
  }

  scriptMailbox(scopeId: string, workflowId: string, runId: string, input: unknown): Promise<{ receiptId?: string; result?: unknown }> {
    return this.ctx.scripts.scriptMailbox(scopeId, workflowId, runId, input);
  }

  scriptMailboxResult(scopeId: string, workflowId: string, runId: string, receiptId: string): unknown[] | undefined {
    return this.ctx.scripts.scriptMailboxResult(scopeId, workflowId, runId, receiptId);
  }

  scriptTaskResult(scopeId: string, workflowId: string, runId: string, taskId: string): string | undefined {
    return this.ctx.scripts.scriptTaskResult(scopeId, workflowId, runId, taskId);
  }

  scriptProgress(scopeId: string, workflowId: string, runId: string, kind: 'phase' | 'log', text: string): void {
    this.ctx.scripts.scriptProgress(scopeId, workflowId, runId, kind, text);
  }

  finishScript(scopeId: string, workflowId: string, runId: string, result: { text: string } | { error: string; stopReason?: 'deadline' }): void {
    this.ctx.scripts.finishScript(scopeId, workflowId, runId, result);
  }

  /** Startup and outbox use the same idempotent authoritative host completion. */
  notifyExecution(scopeId: string, workflowId: string, executionId: string) {
    return this.ctx.scheduler.notifyExecution(scopeId, workflowId, executionId);
  }

  reconcileExecutions() {
    return this.ctx.scheduler.reconcileExecutions();
  }

  plan(scopeId: string, workflowId?: string): string {
    return this.ctx.scripts.plan(scopeId, workflowId);
  }

  /**
   * Replays root scripts that a restart interrupted mid-run; anything else still waits for an explicit replay. The
   * landing queue of a workflow that is replayed is handed what it held when the bridge stopped: `requeued` is how
   * many submissions.
   */
  async resumeAfterRestart(): Promise<Array<{ state: WorkflowState; resumed: boolean; reason?: string; requeued?: number }>> {
    const outcomes: Array<{ state: WorkflowState; resumed: boolean; reason?: string; requeued?: number }> = [];
    for (const outcome of await this.ctx.recovery.resumeAfterRestart()) {
      let requeued = 0;
      const root = outcome.resumed ? this.ctx.store.state(outcome.state.root.scopeId, outcome.state.workflowId) : undefined;
      for (const member of root ? this.ctx.store.tree(root).map(member => ({ scopeId: member.root.scopeId, workflowId: member.workflowId })) : []) {
        // A queue that cannot be handed its submissions leaves them to their leases, which return them to the members.
        requeued += await resumeSubmissions(this.ctx, member.scopeId, member.workflowId)
          .catch(error => { this.ctx.log.warn('workflow.landing.resume_failed', { workflowId: member.workflowId, error: error instanceof Error ? error.message : String(error) }); return 0; });
      }
      outcomes.push({ ...outcome, ...(requeued ? { requeued } : {}) });
    }
    return outcomes;
  }

  hasWake(scopeId: string): boolean {
    return this.ctx.lifecycle.hasWake(scopeId);
  }

  /** The notices the main agent has not been given yet, oldest first; they wake it, or go into the turn it is in. */
  undelivered(scopeId: string): WorkflowEvent[] {
    return this.ctx.lifecycle.undelivered(scopeId);
  }

  markNotified(scopeId: string, ids: string[], delivered?: boolean): void {
    this.ctx.lifecycle.markNotified(scopeId, ids, delivered);
  }

  invalidate(scopeId: string): void {
    this.ctx.lifecycle.invalidate(scopeId);
  }

  cancel(scopeId: string): boolean {
    return this.ctx.lifecycle.cancel(scopeId);
  }

  tick(): Promise<void> {
    return this.ctx.scheduler.tick();
  }

  /** Admission between ticks (see WorkflowScheduler.admitReady). True when a tick is needed first. */
  admitReady(): boolean {
    return this.ctx.scheduler.admitReady();
  }

  /** A running worker produced output; `busy` means a tool is in flight and silence is expected, until `busyUntil` when given. */
  noteWorkerActivity(taskId: string, attemptId: string, busy: boolean, busyUntil?: number): void {
    this.ctx.scheduler.noteActivity(taskId, attemptId, busy, busyUntil);
  }

  /** A process a previous controller left running for this turn. */
  workerHost(workflowId: string, match: string): WorkerHostRecord | undefined {
    return this.ctx.hosts.find(workflowId, match);
  }

  /** Whether the token belongs to a process a previous controller left running, which a replayed turn may yet continue. */
  awaitsWorker(tokenHash: string): boolean {
    return !this.ctx.closed && this.ctx.hosts.awaits(tokenHash);
  }

  putWorkerHost(record: Omit<WorkerHostRecord, 'discard'>): void {
    if (this.ctx.closed) throw new Error('Workflow service is closed');
    this.ctx.hosts.put(record);
  }

  removeWorkerHost(hostKey: string): void {
    if (!this.ctx.closed) this.ctx.hosts.remove(hostKey);
  }

  /** The process could not be ended for certain: nothing continues it, and it is ended again later. */
  discardWorkerHost(hostKey: string): void {
    if (!this.ctx.closed) this.ctx.hosts.discard(hostKey);
  }

  /** Whether a turn of this controller is running the process. */
  runsWorkerHost(hostKey: string): boolean {
    const record = this.ctx.hosts.get(hostKey);
    return Boolean(record && this.ctx.scheduler.isRunning(record.taskId));
  }

  /** Hosted processes no turn of this controller runs or can still continue. */
  orphanWorkerHosts(): WorkerHostRecord[] {
    if (this.ctx.closed) return [];
    return this.ctx.hosts.list().filter(record => {
      if (this.ctx.scheduler.isRunning(record.taskId)) return false;
      if (record.discard) return true;
      const parsed = this.ctx.store.byId(record.workflowId);
      // A replay that is still running may yet reach the call; anything else has nobody left to attach.
      return parsed?.status !== 'active' || !['queued', 'running'].includes(parsed.script?.status ?? '');
    });
  }

  beginShutdown(): void {
    this.ctx.closed = true;
    this.ctx.scheduler.abortAll('shutdown');
  }

  async close(): Promise<void> {
    this.beginShutdown();
    await this.ctx.scheduler.settled();
    this.ctx.store.close();
  }
}
