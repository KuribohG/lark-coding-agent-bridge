import type { MemberView, SwarmView } from './types';

/** A dedicated name is never reused within the workflow. A new session
 * can repair a temporary fault, but cannot change an instance's identity. */
export function membership(swarm: SwarmView) {
  const workers = swarm.members.filter(member => member.queue);
  const team = workers.filter(member => !member.failure && member.stopped !== 'retired');
  const filled = new Set(workers.map(member => member.predecessor));
  const tickets = workers.filter(member => member.failure && !filled.has(member.name));
  return { team, tickets, needsStaff: !team.length && tickets.length > 0 };
}

export function capability(value: unknown): string {
  if (typeof value !== 'string' || !/^[a-zA-Z0-9_.-]{1,64}$/.test(value)) throw new Error('Invalid capability name');
  return value;
}

export function capabilities(value: unknown): string[] {
  if (!Array.isArray(value) || value.length > 64) throw new Error('capabilities must be an array of at most 64 names');
  return [...new Set(value.map(capability))].sort();
}

/** Include temporarily absent workers when evaluating declared coverage. */
export function consumers(groups: readonly SwarmView[]): Map<string, MemberView[]> {
  const queues = new Map<string, MemberView[]>();
  for (const group of groups) for (const member of membership(group).team) {
    const name = member.queue!;
    const team = queues.get(name) ?? [];
    team.push(member);
    queues.set(name, team);
  }
  return queues;
}
