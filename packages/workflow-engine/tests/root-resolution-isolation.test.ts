import { randomUUID } from 'node:crypto';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { WorkflowKernel } from '../src/engine/kernel';
import type { WorkflowRoot } from '../src/engine/types';

const kernels = new Set<WorkflowKernel>();
const directories = new Set<string>();

afterEach(async () => {
  for (const kernel of [...kernels]) {
    kernels.delete(kernel);
    await kernel.close().catch(() => undefined);
  }
  await Promise.all([...directories].map((directory) => rm(directory, { recursive: true, force: true })));
  directories.clear();
});

function root(scopeId: string): WorkflowRoot {
  return {
    scopeId,
    profile: 'default',
    agentKind: 'codex',
    cwdRealpath: '/workspace',
    policyFingerprint: 'policy',
    catalogBinding: `binding-${scopeId}`,
    modelSettings: {},
  };
}

function host(roots: ReadonlyMap<string, WorkflowRoot>, failing: Set<string>) {
  const resolveRoot = vi.fn(async (scope: string) => {
    if (failing.has(scope)) throw new Error(`invalid model configuration for ${scope}`);
    return roots.get(scope);
  });
  return {
    resolveRoot,
    wakeMain: vi.fn(async () => {}),
    getTimeoutMinutes: () => 480,
    execute: vi.fn(async () => ({ status: 'completed' as const, text: 'done' })),
  };
}

function kernel(path: string, roots: ReadonlyMap<string, WorkflowRoot>, failing = new Set<string>()) {
  const workflowHost = host(roots, failing);
  const value = new WorkflowKernel(path, workflowHost);
  kernels.add(value);
  return { value, resolveRoot: workflowHost.resolveRoot };
}

async function close(value: WorkflowKernel): Promise<void> {
  if (!kernels.delete(value)) return;
  await value.close();
}

async function start(value: WorkflowKernel, scopeId: string): Promise<void> {
  await value.call({ kind: 'main', scopeId, allowStart: true }, 'run_script', {
    operationId: randomUUID(),
    goal: 'Check one workflow scope',
    plan: 'Run a read-only workflow and return its result.',
    script: 'return null;',
  });
  const state = value.state(scopeId)!;
  value.beginScript(scopeId, state.workflowId);
}

describe('root resolution isolation', () => {
  it('invalidates a scope whose root cannot be resolved and schedules the other scopes', async () => {
    const roots = new Map([['bad-scope', root('bad-scope')], ['good-scope', root('good-scope')]]);
    const failing = new Set<string>();
    const h = kernel(':memory:', roots, failing);
    await start(h.value, 'bad-scope');
    await start(h.value, 'good-scope');
    failing.add('bad-scope');

    await expect(h.value.tick()).resolves.toBeUndefined();

    expect(h.resolveRoot).toHaveBeenCalledWith('good-scope');
    expect(h.value.state('bad-scope')).toMatchObject({ status: 'binding_attention' });
    expect(h.value.state('good-scope')).toMatchObject({ status: 'active' });
  });

  it('continues startup recovery after one workflow root cannot be resolved', async () => {
    const directory = await mkdtemp(join(tmpdir(), 'workflow-root-recovery-'));
    directories.add(directory);
    const path = join(directory, 'workflows.sqlite');
    const roots = new Map([['bad-scope', root('bad-scope')], ['good-scope', root('good-scope')]]);

    const first = kernel(path, roots);
    await start(first.value, 'bad-scope');
    await start(first.value, 'good-scope');
    await close(first.value);

    const restored = kernel(path, roots, new Set(['bad-scope']));
    const outcomes = await restored.value.resumeAfterRestart();

    expect(outcomes).toEqual(expect.arrayContaining([
      expect.objectContaining({
        state: expect.objectContaining({ root: expect.objectContaining({ scopeId: 'bad-scope' }) }),
        resumed: false,
        reason: 'invalid model configuration for bad-scope',
      }),
      expect.objectContaining({
        state: expect.objectContaining({ root: expect.objectContaining({ scopeId: 'good-scope' }) }),
        resumed: true,
      }),
    ]));
    expect(restored.value.state('bad-scope')).toMatchObject({
      status: 'interrupted',
      restart: { resume: false },
    });
    expect(restored.value.state('good-scope')).toMatchObject({ status: 'active' });
  });
});
