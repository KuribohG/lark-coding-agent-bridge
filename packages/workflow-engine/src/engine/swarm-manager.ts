import { emit } from './kernel-store';
import { scriptText } from './script-contract';
import { consumers, membership } from './swarm-membership';
import type { SwarmView, WorkflowView } from './types';

/** Only an explicit host decision is permanent. A timeout, broken turn,
 * exhausted budget or ignored wake is insufficient evidence. */
export function confirmFailure(state: WorkflowView, swarm: SwarmView, input: unknown, now: number, record = emit) {
  if (!input || typeof input !== 'object' || Array.isArray(input)) throw new Error('confirmFailure requires member and evidence');
  const { member, evidence } = input as Record<string, unknown>;
  const worker = swarm.members.find(entry => entry.name === member);
  if (!worker?.queue) throw new Error('confirmFailure requires a queue worker in this swarm');
  if (worker.failure) return worker.failure;
  const reason = scriptText(evidence, 'failure evidence', 500).trim();
  if (!reason) throw new Error('Permanent failure needs evidence');
  const agent = state.agents?.find(entry => entry.key === worker.name);
  const claim = agent && state.workQueue?.claims.find(c => c.agentId === agent.agentId && c.status === 'active' && !c.landing);
  const failure = { member: worker.name, evidence: reason, at: now, job: claim?.itemId ?? null,
    needsStaff: !membership(swarm).team.some(entry => entry !== worker) };
  record(state, { type: 'swarm_agent_failed', swarmId: swarm.id, failure, ...(claim ? { claimId: claim.id } : {}) });
  return failure;
}

/** Alerts are observations, never scheduling restrictions. Unrelated
 * queues, missed wakes and host restarts do not change a team's version. */
export function reportGaps(state: WorkflowView, groups: readonly SwarmView[]) {
  const teams = consumers(groups);
  let changed = false;
  for (const item of state.workQueue?.items ?? []) {
    const required = item.requiresCapability;
    if (!required || item.gate || item.withdrawn || item.supersededBy || !['claimed', 'pending'].includes(item.status)) continue;
    const queue = item.queue ?? 'default';
    const team = teams.get(queue);
    if (!team?.length || team.some(member => member.capabilities?.includes(required))) continue;
    const revision = state.workQueue?.teamRevisions?.[queue] ?? 0;
    if (item.gap?.revision === revision) continue;
    emit(state, { type: 'swarm_capability_gap', itemId: item.id, gap: { revision, team: team.map(member => member.name) } });
    changed = true;
  }
  return changed;
}
