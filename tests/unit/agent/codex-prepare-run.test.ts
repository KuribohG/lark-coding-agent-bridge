import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { CodexAdapter } from '../../../src/agent/codex/adapter.js';
import { writeVersionExecutable } from '../../helpers/fake-executable.js';

const cleanups: Array<() => Promise<void>> = [];

describe('CodexAdapter prepareRun', () => {
  it.each([
    { options: { cwd: '' }, error: 'cwd' },
    { options: { forkSession: true }, error: 'parent' },
    { options: { sandbox: 'invalid' as never }, error: 'sandbox' },
    { options: { model: '--invalid' }, error: '模型' },
    { options: { reasoningEffort: 'invalid' as never }, error: '思考强度' },
  ])('rejects invalid run options before launching: $error', async ({ options, error }) => {
    const adapter = new CodexAdapter({ binary: 'missing-codex', profileStateDir: '.' });
    await expect(async () => (await adapter.prepareRun({ runId: 'invalid', cwd: '.', prompt: 'test', ...options })).start()).rejects.toThrow(new RegExp(error, 'i'));
  });

  afterEach(async () => {
    await Promise.all(cleanups.splice(0).map((cleanup) => cleanup()));
  });

  it('allows a run when the configured Codex binary returns a version without stored metadata', async () => {
    const binary = await writeCodexBinary('codex 1.2.3');
    const adapter = new CodexAdapter({
      binary,
      profileStateDir: join(tmpdir(), 'codex-profile'),
    });

    await expect(adapter.prepareRun({ runId: 'prepared', cwd: '.', prompt: 'test' })).resolves.toMatchObject({ start: expect.any(Function) });
  });

  it('reuses a successful availability check instead of spawning codex every run', async () => {
    const binary = await writeCodexBinary('codex 1.2.3');
    const adapter = new CodexAdapter({
      binary,
      profileStateDir: join(tmpdir(), 'codex-profile'),
    });

    await adapter.prepareRun({ runId: 'prepared', cwd: '.', prompt: 'test' });
    await rm(binary, { force: true });
    await expect(adapter.prepareRun({ runId: 'prepared', cwd: '.', prompt: 'test' })).resolves.toMatchObject({ start: expect.any(Function) });
  });

  it('does not cache a failed availability check', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'codex-prepare-retry-'));
    cleanups.push(() => rm(dir, { recursive: true, force: true }));
    const binary = join(dir, 'codex');
    const adapter = new CodexAdapter({
      binary,
      profileStateDir: join(tmpdir(), 'codex-profile'),
    });

    await expect(adapter.prepareRun({ runId: 'prepared', cwd: '.', prompt: 'test' })).rejects.toMatchObject({ code: 'agent-binary-not-found' });
    await writeVersionExecutable(dir, 'codex', 'codex 1.2.3');
    await expect(adapter.prepareRun({ runId: 'prepared', cwd: '.', prompt: 'test' })).resolves.toMatchObject({ start: expect.any(Function) });
  });

  it('shares provider resolution but retries after a transient rejection', async () => {
    const binary = await writeCodexBinary('codex 1.2.3');
    let calls = 0;
    const adapter = new CodexAdapter({
      binary, profileStateDir: dirname(binary),
      startupProvider: async () => {
        if (++calls === 1) throw new Error('provider temporarily unavailable');
        return undefined;
      },
    });
    const initial = await Promise.allSettled([adapter.modelProviderState(), adapter.modelProviderState()]);
    expect(initial.map(result => result.status)).toEqual(['rejected', 'rejected']);
    expect(calls).toBe(1);
    const prepared = await adapter.prepareRun({ runId: 'retry', cwd: dirname(binary), prompt: 'test' });
    expect(prepared.provider?.id).toBe('openai');
    expect(await adapter.modelProviderState()).toMatchObject({ id: 'openai' });
    expect(calls).toBe(2);
  });

  it('distinguishes a native selection from a stale Bridge service on the same Codex route', async () => {
    const binary = await writeCodexBinary('codex 1.2.3');
    const home = dirname(binary);
    await writeFile(join(home, 'config.toml'), 'model_provider="local-route"\nmodel="restored"\n');
    const adapter = new CodexAdapter({ binary, profileStateDir: home, codexHome: home });
    const options = { runId: 'selection', cwd: home, prompt: 'test', model: 'chosen' };
    const native = await adapter.prepareRun({ ...options, requestedProviderId: 'native' });
    expect(native.provider).toEqual({ id: 'local-route' });
    expect(native.modelSettings.model).toBe('chosen');
    const stale = await adapter.prepareRun({ ...options, requestedProviderId: 'deleted' });
    expect(stale.provider).toEqual({ id: 'local-route', requestedId: 'deleted' });
    expect(stale.modelSettings.model).toBe('restored');
  });

  it('retries the private configuration after its contents are repaired', async () => {
    const binary = await writeCodexBinary('codex 1.2.3');
    const home = dirname(binary);
    const adapter = new CodexAdapter({ binary, profileStateDir: home, codexHome: home });
    const options = { runId: 'retry', cwd: home, prompt: 'test' };
    await writeFile(join(home, 'config.toml'), 'model = [');
    await expect(adapter.prepareRun(options)).rejects.toThrow();
    await writeFile(join(home, 'config.toml'), 'model_provider="native"\nmodel="restored"\n');
    expect((await adapter.prepareRun(options)).provider?.id).toBe('native');
    expect(await adapter.modelProviderState()).toMatchObject({ id: 'native', model: 'restored' });
  });

  it('reports a preflight diagnostic when the configured Codex binary is missing', async () => {
    const adapter = new CodexAdapter({
      binary: join(tmpdir(), 'missing-codex'),
      profileStateDir: join(tmpdir(), 'codex-profile'),
    });

    await expect(adapter.prepareRun({ runId: 'prepared', cwd: '.', prompt: 'test' })).rejects.toMatchObject({
      code: 'agent-binary-not-found',
      diagnostic: {
        code: 'agent-binary-not-found',
        agentId: 'codex',
        agentName: 'Codex CLI',
      },
    });
  });
});

async function writeCodexBinary(version: string): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), 'codex-prepare-run-test-'));
  cleanups.push(() => rm(dir, { recursive: true, force: true }));
  return writeVersionExecutable(dir, 'codex', version);
}
