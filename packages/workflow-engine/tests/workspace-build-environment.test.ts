import { access, mkdtemp, rm, utimes } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { WorkspaceBuildEnvironment } from '../src/engine/workspace-build-environment';

const cleanup: Array<() => Promise<unknown>> = [];
afterEach(async () => {
  for (const close of cleanup.splice(0).reverse()) await close();
});
const exists = (path: string) => access(path).then(() => true, () => false);

describe('managed workspace build environment', () => {
  it('keeps caches outside workspaces, limits snapshot history, and removes them with their owner', async () => {
    const root = await mkdtemp(join(tmpdir(), 'workspace-build-env-'));
    cleanup.push(() => rm(root, { recursive: true, force: true }));
    const environment = new WorkspaceBuildEnvironment(root);
    const owner = { workflowId: 'workflow-a', id: 'workspace-a' };
    expect(environment.worker(owner)).toEqual({
      CARGO_TARGET_DIR: join(root, 'cargo-target', owner.workflowId, owner.id),
    });
    expect(environment.worker(owner, { CARGO_TARGET_DIR: '/chosen/cache' })).toEqual({
      CARGO_TARGET_DIR: '/chosen/cache',
    });

    const first = await environment.snapshot(owner.workflowId, owner.id, 'snap:first');
    const repeated = await environment.snapshot(owner.workflowId, owner.id, 'snap:first');
    const second = await environment.snapshot(owner.workflowId, owner.id, 'snap:second');
    const firstDir = first.CARGO_TARGET_DIR!;
    const secondDir = second.CARGO_TARGET_DIR!;
    expect(first).toEqual(repeated);
    expect(second).not.toEqual(first);
    await utimes(firstDir, 1, 1);
    await utimes(secondDir, 2, 2);
    const third = await environment.snapshot(owner.workflowId, owner.id, 'snap:third');
    expect(await exists(firstDir)).toBe(false);
    expect(await exists(secondDir)).toBe(true);
    expect(await exists(third.CARGO_TARGET_DIR!)).toBe(true);

    await environment.remove(owner.workflowId, owner.id);
    expect(await exists(environment.workerTarget(owner))).toBe(false);
  });
});
