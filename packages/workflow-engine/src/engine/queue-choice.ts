/** Stateless selection over the dependency-ready line. "free" includes
 * both resource availability and the retry owner's slot. */
export interface Choice {
  readonly resources: readonly string[];
  readonly priority?: number;
}

export const urgent = (job: Choice) => (job.priority ?? 0) > 0;

export function retryTurn(ring: readonly string[], previous: string, responds: (id: string) => boolean) {
  const start = ring.indexOf(previous) + 1;
  for (let i = 0; i < ring.length; i++) {
    const candidate = ring[(start + i) % ring.length]!;
    if (responds(candidate)) return candidate;
  }
}

export function disjoint(a: Choice, b: Choice) {
  return !a.resources.some(key => b.resources.includes(key));
}

/** QueueChoice.FifoChoice and SwarmQueue.Offers. Select across the pool
 * before filtering by caller. A busy owner retains its retry turn. */
export function choose<T extends Choice>(line: readonly T[], owed: boolean, free: (job: T) => boolean, mine: (job: T) => boolean): T | undefined {
  const head = line[0];
  if (!head) return;
  const first = !owed && line.find(job => urgent(job) && free(job));
  if (first) return mine(first) ? first : undefined;
  if (free(head)) return mine(head) ? head : undefined;
  let spare: T | undefined;
  for (const job of line) {
    if (!free(job) || !disjoint(job, head)) continue;
    spare ??= job;
    if (mine(job) && (job === spare || disjoint(job, spare))) return job;
  }
}
