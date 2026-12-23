import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { finishQrRegistration, qrStatus, startQrRegistration } from '../../../src/ui/qr-register';
import { onboardCreate, onboardState, writeNewProfile } from '../../../src/ui/onboard';
import { resolveProfileRuntime } from '../../../src/runtime/profile-runtime';
import { resolveSupervisorBootProfiles } from '../../../src/cli/commands/start';
import * as atomic from '../../../src/platform/atomic-write';
import { getAutostartProfiles, loadRootConfig, saveRootConfig } from '../../../src/config/profile-store';

vi.mock('@larksuite/channel', async importOriginal => ({
  ...await importOriginal<typeof import('@larksuite/channel')>(),
  registerApp: async ({ onQRCodeReady }: { onQRCodeReady: (info: unknown) => void }) => {
    onQRCodeReady({ url: 'https://example.invalid/qr', expireIn: 60 });
    return { client_id: 'cli_qr', client_secret: 'qr-secret' };
  },
}));

vi.mock('../../../src/utils/feishu-auth', () => ({
  validateAppCredentials: async () => ({ ok: true, botName: 'Scanned' }),
}));

const roots: string[] = [];

afterEach(async () => {
  vi.restoreAllMocks();
  await Promise.all(roots.splice(0).map((r) => rm(r, { recursive: true, force: true })));
});

async function tmpRoot(): Promise<string> {
  const root = await mkdtemp(join(tmpdir(), 'bridge-onboard-'));
  roots.push(root);
  return root;
}

describe('writeNewProfile (new-profile is additive)', () => {
  function add(root: string, profile: string) {
    return writeNewProfile({
      profile, agentKind: 'claude', appId: `cli_${profile}`, appSecret: 'secret', tenant: 'feishu', workspace: root,
    }, root);
  }

  it.each([{ boot: undefined }, { boot: ['work'] }, { boot: [] }])('keeps the active profile on restart with $boot', async ({ boot }) => {
    const root = await tmpRoot();
    const config = join(root, 'config.toml');
    const sidecar = join(root, 'active-profile');
    await add(root, 'first');
    await add(root, 'work');
    if (boot !== undefined) {
      const current = (await loadRootConfig(config))!;
      current.autostartProfiles = boot;
      await saveRootConfig(current, config);
    }
    await add(root, 'new');
    const saved = (await loadRootConfig(config))!;
    expect(saved.activeProfile).toBe('first');
    expect(await readFile(sidecar, 'utf8')).toBe('first\n');
    expect(saved.autostartProfiles).toEqual(boot);
    expect(getAutostartProfiles(saved)).toEqual(boot ?? ['first']);
    const runtime = await resolveProfileRuntime({ config, allowBootstrap: true });
    expect(runtime.profile).toBe('first');
    expect(resolveSupervisorBootProfiles({ root: saved, resolvedProfile: runtime.profile })).toEqual(boot ?? ['first']);
    await rm(sidecar);
    await expect(resolveProfileRuntime({ config })).resolves.toMatchObject({ profile: 'first' });
    await expect(resolveProfileRuntime({ config, allowBootstrap: true })).resolves.toMatchObject({ profile: 'first' });
    await expect(onboardState(root)).resolves.toMatchObject({ activeProfile: 'first' });
  });

  it('keeps the web-selected default after QR finish and retry', async () => {
    const root = await tmpRoot();
    await onboardCreate({ profile: 'web', workspace: root, appId: 'cli_web', appSecret: 'web-secret' }, root);
    const { sessionId } = await startQrRegistration(root);
    await vi.waitFor(() => expect(qrStatus(sessionId).status).toBe('scanned'));
    const finish = () => finishQrRegistration({ sessionId, profile: 'qr' }, root);
    await expect(finish()).resolves.toEqual({ profile: 'qr' });
    await expect(finish()).resolves.toEqual({ profile: 'qr' });
    expect(qrStatus(sessionId).status).toBe('done');
    const saved = (await loadRootConfig(join(root, 'config.toml')))!;
    expect(saved.profiles.qr?.accounts.app.id).toBe('cli_qr');
    expect(saved.activeProfile).toBe('web');
    expect(await readFile(join(root, 'active-profile'), 'utf8')).toBe('web\n');
  });

  it('preserves an implicit legacy default when a new table precedes it', async () => {
    const root = await tmpRoot();
    const config = join(root, 'config.toml');
    await add(root, 'original');
    await rm(join(root, 'active-profile'));
    await writeFile(config, (await readFile(config, 'utf8')).replace(/^active_profile = .*$/m, ''));
    await add(root, 'added');
    expect((await loadRootConfig(config))?.activeProfile).toBe('original');
    expect(await readFile(join(root, 'active-profile'), 'utf8')).toBe('original\n');
  });

  it('mirrors an existing sidecar selection into TOML when adding a profile', async () => {
    const root = await tmpRoot();
    const config = join(root, 'config.toml');
    await add(root, 'first');
    await add(root, 'work');
    await writeFile(join(root, 'active-profile'), 'work\n');
    await add(root, 'new');
    expect((await loadRootConfig(config))?.activeProfile).toBe('work');
    await rm(join(root, 'active-profile'));
    await expect(resolveProfileRuntime({ config })).resolves.toMatchObject({ profile: 'work' });
  });

  it('reports a failed sidecar write and keeps a usable committed first profile', async () => {
    const root = await tmpRoot();
    const config = join(root, 'config.toml');
    const sidecar = join(root, 'active-profile');
    const write = atomic.writeFileAtomic;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
      if (path === sidecar) throw new Error('sidecar write failed');
      return write(path, data, options);
    });
    const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
    await expect(add(root, 'first')).resolves.toEqual({ profile: 'first' });
    expect(warning).toHaveBeenCalledWith(expect.stringContaining('sidecar write failed'));
    await expect(readFile(sidecar)).rejects.toMatchObject({ code: 'ENOENT' });
    await expect(resolveProfileRuntime({ config })).resolves.toMatchObject({ profile: 'first' });
    vi.restoreAllMocks();
    await add(root, 'second');
    expect(await readFile(sidecar, 'utf8')).toBe('first\n');
  });

  it('refuses to overwrite an existing profile and lets a new name coexist', async () => {
    const root = await tmpRoot();
    const base = {
      profile: 'claude',
      agentKind: 'claude' as const,
      appSecret: 'secret',
      tenant: 'feishu' as const,
      workspace: root,
    };

    const first = await writeNewProfile({ ...base, appId: 'cli_a' }, root);
    expect(first.profile).toBe('claude');

    // Same name → refuse (do NOT clobber the existing profile).
    await expect(writeNewProfile({ ...base, appId: 'cli_b' }, root)).rejects.toThrow(/已存在/);

    // The existing profile still points at the original app.
    const afterCollision = (await loadRootConfig(join(root, 'config.toml')))!;
    expect(afterCollision.profiles.claude?.accounts.app.id).toBe('cli_a');

    // A different name is added alongside.
    const second = await writeNewProfile({ ...base, profile: 'work', appId: 'cli_b' }, root);
    expect(second.profile).toBe('work');
    const root2 = (await loadRootConfig(join(root, 'config.toml')))!;
    expect(Object.keys(root2.profiles).sort()).toEqual(['claude', 'work']);
  });

  it('creates a profile with a Unicode (Chinese) name from the scanned bot name', async () => {
    const root = await tmpRoot();

    const created = await writeNewProfile(
      {
        profile: '助手',
        agentKind: 'claude',
        appId: 'cli_nimo',
        appSecret: 'secret',
        tenant: 'feishu',
        workspace: root,
      },
      root,
    );
    expect(created.profile).toBe('助手');

    const cfg = (await loadRootConfig(join(root, 'config.toml')))!;
    expect(cfg.profiles['助手']?.accounts.app.id).toBe('cli_nimo');
  });

  it('rejects a path-unsafe profile name with a clear 400 (not a 500)', async () => {
    const root = await tmpRoot();
    await expect(
      writeNewProfile(
        { profile: 'a/b', agentKind: 'claude', appId: 'cli_x', appSecret: 's', tenant: 'feishu' },
        root,
      ),
    ).rejects.toMatchObject({ status: 400 });
  });
});
