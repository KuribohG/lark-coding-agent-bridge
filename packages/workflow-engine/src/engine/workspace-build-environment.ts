import { resolve } from 'node:path';
import { workflowDigest } from './digest';

export interface BuildEnvironmentOwner {
  workflowId: string;
  id: string;
}

/**
 * One policy for build caches owned by a managed workspace. The workspace filesystem and build-tool caches have
 * different lifecycles: checkouts are expected to be replaced or reset, while Cargo's archive/link cache must live
 * outside a FUSE workspace and never cross immutable snapshots. Keeping the paths here prevents worker execution and
 * landing checks from growing subtly different environment rules.
 */
export class WorkspaceBuildEnvironment {
  constructor(private readonly root: string) {}

  /** The default Cargo target for a worker: stable across its turns, private to it, and outside its mounted files. */
  workerTarget(owner: BuildEnvironmentOwner): string {
    return resolve(this.root, 'cargo-target', owner.workflowId, owner.id);
  }

  /**
   * The Cargo target for checking an immutable snapshot. Repeating a check of the same snapshot may reuse its cache;
   * the next snapshot gets another directory, so corruption from one commit cannot masquerade as a failure of another.
   */
  snapshotTarget(workflowId: string, snapshotId: string): string {
    return resolve(this.root, 'cargo-target', workflowId, workflowDigest(snapshotId).slice(0, 24));
  }

  /** Environment owned by the workspace policy, to which a caller may explicitly override the cache location. */
  worker(owner: BuildEnvironmentOwner, explicit: Record<string, string> = {}): Record<string, string> {
    return { CARGO_TARGET_DIR: explicit.CARGO_TARGET_DIR || this.workerTarget(owner) };
  }

  snapshot(workflowId: string, snapshotId: string): Record<string, string> {
    return { CARGO_TARGET_DIR: this.snapshotTarget(workflowId, snapshotId) };
  }
}
