import { afterEach } from 'vitest';
import { WorkflowStore } from '../../src/engine/kernel-store';
import { SCRIPT_DEFINITION } from '../../src/engine/script-contract';
import { pumpSwarms } from '../../src/engine/swarm-pump';
import type { SwarmMember, WorkflowSwarm, WorkflowWorkItem } from '../../src/engine/types';

export const execution = { agentKind: 'codex' as const, profile: 'default', modelSettings: {}, policyFingerprint: 'p', configurationFingerprint: 'c' };
export const member = (name: string, options: Partial<SwarmMember> = {}): SwarmMember => ({ name, turns: 0, execution, ...options });
export const swarm = (id: string, members: SwarmMember[], options: Partial<WorkflowSwarm> = {}): WorkflowSwarm => ({
  id, key: id, digest: id, runId: 'run', task: 'task', firstPost: 1, maxTurns: 3, status: 'running', members, turns: [], ...options,
});
export const item = (key: string, options: Partial<WorkflowWorkItem> = {}): WorkflowWorkItem => ({
  id: key, key, digest: key, title: key, input: null, resources: [], maxAttempts: 1, generation: 0, status: 'pending',
  progress: { version: 0, state: null }, createdAt: 1, updatedAt: 1, ...options,
});

const stores = new Set<WorkflowStore>();
afterEach(() => { for (const store of stores) store.close(); stores.clear(); });

/** Run a single scheduler pass at a time, with real event application but without starting workers. */
export function setup(swarms: WorkflowSwarm[], items: WorkflowWorkItem[] = [], maxConcurrentWorkers = 8, maxCalls = 8) {
  const store = new WorkflowStore(':memory:', () => 1_000);
  stores.add(store);
  const close = () => { stores.delete(store); store.close(); };
  const state = store.transact(() => store.create({
    workflowId: 'workflow', root: { scopeId: 'scope', profile: 'default', agentKind: 'codex', cwdRealpath: '/workspace',
      policyFingerprint: 'p', catalogBinding: 'root', modelSettings: {} },
    definition: { ...SCRIPT_DEFINITION, maxConcurrentWorkers }, definitionDigest: 'digest', goal: 'goal',
    stateVersion: 0, status: 'active', createdAt: 1, deadlineAt: 100_000, sessions: [], tasks: [], artifacts: [], events: [],
    script: { name: 'test', sourceRef: 'artifact:source', args: null, defaults: { agentKind: 'codex' },
      runId: 'run', revision: 0, status: 'running', maxCalls, calls: [], logs: [] },
    swarms, workQueue: { items, claims: [], operations: [] },
  }));
  const pump = (waiting: string[] = [], budget = Infinity, nativeIdKind: () => 'threadId' = () => 'threadId') => {
    let wanted: string[] = [];
    const changed = store.transact(() => pumpSwarms(state, nativeIdKind, 1_000, budget,
      id => waiting.includes(id) ? 'preparing' : 'ready', ids => { wanted = ids; }));
    return { changed, wanted, turns: state.swarms!.flatMap(s => s.turns.map(turn => turn.member)) };
  };
  return { store, state, pump, close };
}
