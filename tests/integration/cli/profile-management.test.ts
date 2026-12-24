import { encodeFixture, decodeFixture } from '../../helpers/config-fixture';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import * as atomic from '../../../src/platform/atomic-write';
import { activateProfile } from '../../../src/ui/fleet';
import { resolveAppPaths } from '../../../src/config/app-paths';
import {
  createDefaultProfileConfig,
  type AgentKind,
  type RootConfig,
} from '../../../src/config/profile-schema';
import { runProfileAutostart, runProfileList, runProfileUse } from '../../../src/cli/commands/profile';
import { loadRootConfig } from '../../../src/config/profile-store';
import type { ProcessEntry } from '../../../src/runtime/registry';

const roots: string[] = [];

async function makeRoot(): Promise<string> {
  const root = await mkdtemp(join(tmpdir(), 'bridge-profile-management-'));
  roots.push(root);
  return root;
}

afterEach(async () => {
  vi.restoreAllMocks();
  await Promise.all(roots.splice(0).map((root) => rm(root, { recursive: true, force: true })));
});

describe('profile management commands', () => {
  it('lists active profile first with running pid and agent identity', async () => {
    const root = await makeRoot();
    await writeProfiles(root, 'codex-dev', ['alpha', 'claude', 'codex-dev'], ['codex-dev']);
    await writeRegistry(root, [
      processEntry({
        id: 'run1',
        pid: 12345,
        profileName: 'codex-dev',
        agentKind: 'codex',
        appId: 'cli_codex',
      }),
    ]);
    const lines: string[] = [];
    vi.spyOn(console, 'log').mockImplementation((line: string) => {
      lines.push(line);
    });

    await runProfileList({ rootDir: root });

    expect(lines).toEqual([
      'ACTIVE  PROFILE    AGENT   AUTOSTART  STATUS',
      '*       codex-dev  codex   yes        pid=12345 agent=codex',
      '        alpha      claude             -',
      '        claude     claude             -',
    ]);
  });

  it('switches active profile atomically without rewriting running process entries', async () => {
    const root = await makeRoot();
    await writeProfiles(root, 'claude', ['claude', 'codex-dev']);
    const registryFile = resolveAppPaths({ rootDir: root }).userRegistryFile;
    const registry = {
      entries: [
        processEntry({
          id: 'run1',
          pid: 12345,
          profileName: 'claude',
          agentKind: 'claude',
          appId: 'cli_claude',
        }),
      ],
    };
    await writeJson(registryFile, registry);
    const beforeRegistry = await readFile(registryFile, 'utf8');
    vi.spyOn(console, 'log').mockImplementation(() => {});

    await runProfileUse('codex-dev', { rootDir: root });

    const rootConfig = decodeFixture(await readFile(join(root, 'config.toml'), 'utf8')) as RootConfig;
    await expect(readFile(join(root, 'active-profile'), 'utf8')).resolves.toBe('codex-dev\n');
    expect(rootConfig.activeProfile).toBe('codex-dev');
    expect(await readFile(registryFile, 'utf8')).toBe(beforeRegistry);
  });

  it.each(['cli', 'web'])('restores TOML when %s activation cannot update the sidecar', async entry => {
    const root = await makeRoot();
    await writeProfiles(root, 'claude', ['claude', 'codex-dev'], ['claude']);
    const { configFile, activeProfileFile } = resolveAppPaths({ rootDir: root });
    const before = await readFile(configFile, 'utf8');
    const write = atomic.writeFileAtomic;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
      if (path === activeProfileFile) throw new Error('sidecar write failed');
      return write(path, data, options);
    });
    const switching = entry === 'web' ? activateProfile('codex-dev', root) : runProfileUse('codex-dev', { rootDir: root });
    await expect(switching).rejects.toThrow('sidecar write failed');
    expect(await readFile(configFile, 'utf8')).toBe(before);
    expect(await readFile(activeProfileFile, 'utf8')).toBe('claude\n');
  });

  it.each(['cli', 'web'])('keeps both copies of the %s selection when rename reports a late error', async entry => {
    const root = await makeRoot();
    await writeProfiles(root, 'claude', ['claude', 'codex-dev'], []);
    const { configFile, activeProfileFile } = resolveAppPaths({ rootDir: root });
    const write = atomic.writeFileAtomic;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
      await write(path, data, options);
      if (path === activeProfileFile) throw new Error('late sidecar failure');
    });
    const switching = entry === 'web' ? activateProfile('codex-dev', root) : runProfileUse('codex-dev', { rootDir: root });
    await expect(switching).rejects.toThrow('late sidecar failure');
    expect(await readFile(activeProfileFile, 'utf8')).toBe('codex-dev\n');
    expect(await loadRootConfig(configFile)).toMatchObject({ activeProfile: 'codex-dev', autostartProfiles: [] });
  });

  it('restores the exact previous document when the TOML rename reports a late error', async () => {
    const root = await makeRoot();
    await writeProfiles(root, 'claude', ['claude', 'codex-dev']);
    const { configFile, activeProfileFile } = resolveAppPaths({ rootDir: root });
    const before = await readFile(configFile, 'utf8');
    const write = atomic.writeFileAtomic;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementationOnce(async (path, data, options) => {
      await write(path, data, options);
      throw new Error('late TOML failure');
    });
    await expect(activateProfile('codex-dev', root)).rejects.toThrow('late TOML failure');
    expect(await readFile(configFile, 'utf8')).toBe(before);
    expect(await readFile(activeProfileFile, 'utf8')).toBe('claude\n');
  });

  it('reports an inconsistent selection without overwriting a concurrent sidecar change', async () => {
    const root = await makeRoot();
    await writeProfiles(root, 'claude', ['alpha', 'claude', 'codex-dev']);
    const { configFile, activeProfileFile } = resolveAppPaths({ rootDir: root });
    const write = atomic.writeFileAtomic;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
      if (path !== activeProfileFile) return write(path, data, options);
      await writeFile(path, 'alpha\n');
      throw new Error('sidecar write failed');
    });
    await expect(activateProfile('codex-dev', root)).rejects.toThrow(/不一致/);
    expect(await readFile(activeProfileFile, 'utf8')).toBe('alpha\n');
    expect((await loadRootConfig(configFile))?.activeProfile).toBe('codex-dev');
  });

  it('will not roll back over an external edit after a failed sidecar rename', async () => {
    const root = await makeRoot();
    await writeProfiles(root, 'claude', ['claude', 'codex-dev']);
    const { configFile, activeProfileFile } = resolveAppPaths({ rootDir: root });
    const write = atomic.writeFileAtomic;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (path, data, options) => {
      if (path === activeProfileFile) {
        await writeFile(configFile, (await readFile(configFile, 'utf8')) + '# external edit\n');
        throw new Error('sidecar write failed');
      }
      return write(path, data, options);
    });
    await expect(activateProfile('codex-dev', root)).rejects.toThrow(/恢复配置失败/);
    expect(await readFile(configFile, 'utf8')).toContain('# external edit');
    expect(await readFile(activeProfileFile, 'utf8')).toBe('claude\n');
  });

  it('lists and edits the real implicit boot set after legacy sidecar drift', async () => {
    const root = await makeRoot();
    await writeProfiles(root, 'claude', ['alpha', 'claude', 'codex-dev']);
    await writeFile(join(root, 'active-profile'), 'codex-dev\n');
    const log = vi.spyOn(console, 'log').mockImplementation(() => {});
    await runProfileList({ rootDir: root });
    expect.soft(log).toHaveBeenCalledWith(expect.stringMatching(/^\*\s+codex-dev\s+codex\s+yes\s+/));
    await runProfileAutostart('codex-dev', undefined, { rootDir: root });
    expect.soft(log).toHaveBeenCalledWith('enabled: codex-dev');
    await runProfileAutostart('alpha', true, { rootDir: root });
    expect((await loadRootConfig(join(root, 'config.toml')))?.autostartProfiles).toEqual(['alpha', 'codex-dev']);
  });

  it('changes the supervisor boot set without changing the active profile', async () => {
    const root = await makeRoot();
    await writeProfiles(root, 'claude', ['alpha', 'claude']);
    vi.spyOn(console, 'log').mockImplementation(() => {});

    await runProfileAutostart('alpha', true, { rootDir: root });
    await expect(readFile(join(root, 'active-profile'), 'utf8')).resolves.toBe('claude\n');
    expect((await loadRootConfig(join(root, 'config.toml')))?.autostartProfiles).toEqual(['alpha', 'claude']);

    await runProfileAutostart('claude', false, { rootDir: root });
    expect((await loadRootConfig(join(root, 'config.toml')))?.autostartProfiles).toEqual(['alpha']);
    await expect(readFile(join(root, 'active-profile'), 'utf8')).resolves.toBe('claude\n');
  });
});

async function writeProfiles(
  root: string,
  activeProfile: string,
  names: string[],
  autostartProfiles?: string[],
): Promise<void> {
  const profiles: RootConfig['profiles'] = {};
  for (const name of names) {
    const agentKind: AgentKind = name.startsWith('codex') ? 'codex' : 'claude';
    profiles[name] = createDefaultProfileConfig({
      agentKind,
      accounts: {
        app: {
          id: `cli_${name.replace(/[^A-Za-z0-9]/g, '_')}`,
          secret: '${APP_SECRET}',
          tenant: 'feishu',
        },
      },
      ...(agentKind === 'codex' ? { codex: { binaryPath: 'codex' } } : {}),
    });
    await mkdir(join(root, 'profiles', name), { recursive: true });
  }
  const config: RootConfig = {
    schemaVersion: 2,
    activeProfile,
    ...(autostartProfiles ? { autostartProfiles } : {}),
    preferences: {},
    profiles,
  };
  await writeFile(join(root, 'config.toml'), `${encodeFixture(config, null, 2)}\n`, 'utf8');
  await writeFile(join(root, 'active-profile'), `${activeProfile}\n`, 'utf8');
}

function processEntry(overrides: Partial<ProcessEntry>): ProcessEntry {
  return {
    id: 'id',
    pid: process.pid,
    appId: 'cli_test',
    tenant: 'feishu',
    profileName: 'claude',
    agentKind: 'claude',
    configPath: '/tmp/config.json',
    startedAt: new Date().toISOString(),
    version: '0.1.32',
    ...overrides,
  };
}

async function writeRegistry(root: string, entries: ProcessEntry[]): Promise<void> {
  await writeJson(resolveAppPaths({ rootDir: root }).userRegistryFile, { entries });
}

async function writeJson(path: string, value: unknown): Promise<void> {
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, `${encodeFixture(value, null, 2)}\n`, 'utf8');
}
