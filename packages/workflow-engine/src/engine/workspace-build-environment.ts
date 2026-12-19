import { mkdir, readdir, rm, stat } from 'node:fs/promises';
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
  private static readonly SNAPSHOTS_KEPT = 2;

  constructor(private readonly root: string) {}

  private ownerTarget(workflowId: string, ownerId: string): string {
    return resolve(this.root, 'cargo-target', workflowId, ownerId);
  }

  /** The default Cargo target for a worker: stable across its turns, private to it, and outside its mounted files. */
  workerTarget(owner: BuildEnvironmentOwner): string {
    return this.ownerTarget(owner.workflowId, owner.id);
  }

  /**
   * The Cargo target for checking an immutable snapshot. Repeating a check of the same snapshot may reuse its cache;
   * the next snapshot gets another directory, so corruption from one commit cannot masquerade as a failure of another.
   */
  snapshotTarget(workflowId: string, ownerId: string, snapshotId: string): string {
    return resolve(this.ownerTarget(workflowId, ownerId), 'snapshots', workflowDigest(snapshotId).slice(0, 24));
  }

  /** Environment owned by the workspace policy, to which a caller may explicitly override the cache location. */
  worker(owner: BuildEnvironmentOwner, explicit: Record<string, string> = {}): Record<string, string> {
    return { CARGO_TARGET_DIR: explicit.CARGO_TARGET_DIR || this.workerTarget(owner) };
  }

  async snapshot(workflowId: string, ownerId: string, snapshotId: string): Promise<Record<string, string>> {
    const directory = this.snapshotTarget(workflowId, ownerId, snapshotId);
    await mkdir(directory, { recursive: true, mode: 0o700 });
    await this.pruneSnapshots(resolve(this.ownerTarget(workflowId, ownerId), 'snapshots'), directory).catch(() => undefined);
    return { CARGO_TARGET_DIR: directory };
  }

  /** Remove every build cache owned by a retired workspace or landing train. */
  async remove(workflowId: string, ownerId: string): Promise<void> {
    await rm(this.ownerTarget(workflowId, ownerId), { recursive: true, force: true, maxRetries: 2 });
  }

  private async pruneSnapshots(root: string, current: string): Promise<void> {
    const entries = await readdir(root, { withFileTypes: true });
    const others = await Promise.all(entries
      .filter(entry => entry.isDirectory() && resolve(root, entry.name) !== current)
      .map(async entry => ({ path: resolve(root, entry.name), mtime: (await stat(resolve(root, entry.name))).mtimeMs })));
    others.sort((left, right) => right.mtime - left.mtime);
    for (const entry of others.slice(Math.max(0, WorkspaceBuildEnvironment.SNAPSHOTS_KEPT - 1))) {
      await rm(entry.path, { recursive: true, force: true, maxRetries: 2 }).catch(() => undefined);
    }
  }
}
