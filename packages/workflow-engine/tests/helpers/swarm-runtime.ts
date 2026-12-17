import { randomUUID } from 'node:crypto';
import { afterEach, expect, vi } from 'vitest';
import { callWorkflow, WorkflowRuntime, type WorkerRunSpec, type WorkflowRoot } from '../../src';

const cleanup: Array<() => Promise<void>> = [];
afterEach(async () => { for (const close of cleanup.splice(0)) await close(); });

type Behaviour = 'fail-after-claim' | 'drain' | 'idle';

/** A runtime whose workers follow a per-member plan: fail holding a claim, drain the queue, or end the turn at once. */
export async function runtimeHarness(plan: Record<string, Behaviour[]>, usual: Record<string, Behaviour> = {}) {
  const root: WorkflowRoot = { scopeId: 'chat', profile: 'embedded', agentKind: 'custom-agent', cwdRealpath: '/repo', policyFingerprint: 'policy', catalogBinding: 'main', modelSettings: {} };
  const turns: string[] = [];
  let runtime!: WorkflowRuntime;
  const memberOf = (spec: WorkerRunSpec) => runtime.kernel.state(root.scopeId)!.agents!.find(agent => spec.sessionKey.endsWith(':' + agent.sessionRef))!.key;
  const work = async (spec: WorkerRunSpec, behaviour: Behaviour) => {
    if (behaviour === 'idle') return;
    const call = (method: string, args: Record<string, unknown> = {}) => callWorkflow(method, { operationId: randomUUID(), ...args }, spec.env);
    for (;;) {
      const grant = await call('claim_work') as { claimId: string; generation: number } | null;
      if (!grant) return;
      if (behaviour === 'fail-after-claim') throw new Error('boom');
      await call('complete_work', { claimId: grant.claimId, generation: grant.generation, result: 'done' });
    }
  };
  runtime = new WorkflowRuntime({ path: ':memory:', resolveRoot: async () => root, wakeMain: async () => {},
    runner: { async start(spec) {
      await spec.validateBeforeRun();
      const name = memberOf(spec);
      const behaviour = plan[name]?.shift() ?? usual[name] ?? 'drain';
      turns.push(name + ':' + behaviour);
      const done = work(spec, behaviour).then(() => undefined, (error: Error) => error.message);
      return { runId: randomUUID(), result: done.then(error => error ? 'failed' as const : 'completed' as const), stop: async () => {},
        waitForExit: async () => { await done; return true; }, stopReason: () => undefined,
        async *events() {
          yield { type: 'session' as const, nativeSessionId: spec.resume?.id ?? 'native-' + name };
          const error = await done;
          if (error) { yield { type: 'error' as const, message: error }; yield { type: 'done' as const, normal: false }; }
          else { yield { type: 'final_text' as const, text: 'turn done' }; yield { type: 'done' as const, normal: true }; }
        } };
    } } });
  await runtime.start(); cleanup.push(async () => runtime.close());
  const main = runtime.bindMain(root.scopeId, 'start'); cleanup.push(async () => main.release());
  const state = () => runtime.kernel.state(root.scopeId)!;
  const call = async (method: string, args: Record<string, unknown> = {}): Promise<unknown> => {
    for (;;) {
      try { return await callWorkflow(method, { operationId: randomUUID(), workflowId: state()?.workflowId, expectedStateVersion: state()?.stateVersion, ...args }, main.env); }
      catch (error) { if (!(error instanceof Error && error.message.startsWith('stateVersion conflict'))) throw error; }
    }
  };
  const swarm = () => state().swarms![0]!;
  const member = (name: string) => (state().swarms?.[0]?.members ?? []).find(item => item.name === name) ?? { name } as ReturnType<typeof swarm>['members'][number];
  const item = (key: string) => state().workQueue!.items.find(entry => entry.key === key);
  const expectTurnEnded = (name: string) => expect(state().tasks.find(task => task.taskId === member(name).taskId)?.status).toBe('result_ready');
  const until = (check: () => void) => vi.waitFor(async () => { await runtime.tick(); check(); }, { timeout: 5000 });
  return { runtime, turns, state, call, swarm, member, item, until, expectTurnEnded };
}
