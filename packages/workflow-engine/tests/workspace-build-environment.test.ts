import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { WorkspaceBuildEnvironment } from '../src/engine/workspace-build-environment';

describe('managed workspace build environment', () => {
  it('keeps worker and snapshot caches outside workspaces and never shares them across commits', () => {
    const root = '/private/worktrees';
    const environment = new WorkspaceBuildEnvironment(root);
    const owner = { workflowId: 'workflow-a', id: 'workspace-a' };
    expect(environment.worker(owner)).toEqual({
      CARGO_TARGET_DIR: join(root, 'cargo-target', owner.workflowId, owner.id),
    });
    expect(environment.worker(owner, { CARGO_TARGET_DIR: '/chosen/cache' })).toEqual({
      CARGO_TARGET_DIR: '/chosen/cache',
    });

    const first = environment.snapshot(owner.workflowId, 'snap:first');
    const repeated = environment.snapshot(owner.workflowId, 'snap:first');
    const second = environment.snapshot(owner.workflowId, 'snap:second');
    expect(first).toEqual(repeated);
    expect(second).not.toEqual(first);
    expect(first.CARGO_TARGET_DIR).not.toContain('/workspace-a');
  });
});
