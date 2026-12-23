import { encodeFixture, decodeFixture } from '../../helpers/config-fixture';
import { mkdir, mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { normalizeInbox } from '../../../src/inbox/config';
import { removeService } from '../../../src/cli/commands/model-service';
import * as profileStore from '../../../src/config/profile-store';
import { InboxManager } from '../../../src/monitoring/sources/lark/manager';
import { loadMonitorRoot } from '../../../src/monitoring/store';
import { createDefaultProfileConfig } from '../../../src/config/profile-schema';
import {
  createRootConfig,
  loadRootConfig,
  runtimeProfileConfig,
  saveRootConfig,
  writeActiveProfile,
} from '../../../src/config/profile-store';
import { startUiServer } from '../../../src/ui/server';
import type { UiServerHandle, UiSupervisor } from '../../../src/ui/types';
import { validateWorkItemsAction } from '../../../src/plugins/work-items/plugin';
import { saveWithMonitors } from '../../helpers/monitors';

const app = { id: 'cli_test', secret: '${APP_SECRET}', tenant: 'feishu' as const };

const roots: string[] = [];
let handle: UiServerHandle;
let rootDir: string;
let configPath: string;
let base: string;
// profile -> controls (a MutableProfileState/Controls-ish object)
// eslint-disable-next-line @typescript-eslint/no-explicit-any
let online: Map<string, any>;

// eslint-disable-next-line @typescript-eslint/no-explicit-any
async function makeControls(profile: string): Promise<any> {
  const root = (await loadRootConfig(configPath))!;
  return {
    configPath,
    profile,
    cfg: runtimeProfileConfig(root, profile),
    profileConfig: root.profiles[profile]!,
    ownerRefreshState: 'unknown',
    processId: 'test',
    refreshOwner: async () => {},
    restart: async () => {},
  };
}

function stubSupervisor(): UiSupervisor {
  return {
    isOnline: (p) => online.has(p),
    controlsFor: (p) => online.get(p),
    channelFor: () => undefined,
    list: () =>
      [...online.keys()].map((p) => ({
        profile: p,
        agentKind: 'claude' as const,
        online: true,
        pid: process.pid,
        startedAt: new Date().toISOString(),
        botName: `bot-${p}`,
      })),
    startProfile: async (p) => {
      online.set(p, await makeControls(p));
    },
    stopProfile: async (p) => {
      online.delete(p);
    },
    restartProfile: async () => {},
    validatePluginAction: action => validateWorkItemsAction({ configPath }, action),
  };
}

function get(path: string, token?: string, headers: Record<string, string> = {}) {
  return fetch(`${base}${path}`, { headers: { ...(token ? { 'x-ui-token': token } : {}), ...headers } });
}
function post(path: string, token: string, body: unknown) {
  return fetch(`${base}${path}`, {
    method: 'POST',
    headers: { 'x-ui-token': token, 'content-type': 'application/json' },
    body: encodeFixture(body),
  });
}
// eslint-disable-next-line @typescript-eslint/no-explicit-any
async function json(res: Response): Promise<any> {
  return res.json();
}

beforeEach(async () => {
  rootDir = await mkdtemp(join(tmpdir(), 'bridge-ui-'));
  roots.push(rootDir);
  configPath = join(rootDir, 'config.toml');
  await mkdir(join(rootDir, 'profiles', 'claude'), { recursive: true });
  await saveRootConfig(
    createRootConfig('claude', createDefaultProfileConfig({ agentKind: 'claude', accounts: { app } })),
    configPath,
  );
  // second profile 'work' on disk (offline)
  const rc = (await loadRootConfig(configPath))!;
  await mkdir(join(rootDir, 'profiles', 'work'), { recursive: true });
  rc.profiles.work = createDefaultProfileConfig({ agentKind: 'claude', accounts: { app: { ...app, id: 'cli_work' } } });
  await saveRootConfig(rc, configPath);
  await writeActiveProfile(rootDir, 'claude');

  online = new Map();
  online.set('claude', await makeControls('claude')); // claude online, work offline

  handle = await startUiServer({ supervisor: stubSupervisor(), version: 'test', rootDir });
  base = `http://127.0.0.1:${handle.port}`;
});

afterEach(async () => {
  vi.unstubAllEnvs();
  await handle.close();
  await Promise.all(roots.splice(0).map((r) => rm(r, { recursive: true, force: true })));
});

describe('ui server (supervisor-backed)', () => {
  it.each(['CLI removal', 'console removal', 'assistant selection'])('rejects %s when the other writer wins the model service lock', async entry => {
    const root = (await loadRootConfig(configPath))!;
    root.modelServices = { screen: { protocol: 'responses', baseUrl: 'https://model.test/v1', model: 'screen',
      apiKey: { source: 'env', id: 'TEST_UI_MODEL_KEY' } } };
    root.inbox = normalizeInbox({ enabled: false, executorProfile: 'claude' });
    await saveWithMonitors(root, configPath);
    const manager = new InboxManager(configPath, () => undefined, rootDir);
    const select = () => manager.configure({ ...root.inbox, triageService: 'screen' });
    const remove = () => removeService('screen', { config: configPath });
    const lock = profileStore.withConfigFileLock;
    // Let the competing writer commit after any unlocked preflight, before taking the real lock.
    const barrier = vi.spyOn(profileStore, 'withConfigFileLock').mockImplementationOnce(async (path, fn) => {
      if (entry === 'assistant selection') await remove();
      else await select();
      return lock(path, fn);
    });
    try {
      if (entry === 'assistant selection') {
        await expect(select()).rejects.toThrow('找不到所选筛选模型服务');
        const saved = (await loadMonitorRoot(configPath))!;
        expect(saved.inbox?.triageService).toBeUndefined();
        expect(saved.modelServices?.screen).toBeUndefined();
        return;
      }
      if (entry === 'CLI removal') {
        await expect(remove()).rejects.toThrow('仍引用');
      } else {
        const response = await post('/api/model-services/remove', handle.token, { name: 'screen' });
        expect(response.status).toBe(400);
        expect(await response.text()).toContain('仍引用');
      }
      const saved = (await loadMonitorRoot(configPath))!;
      expect(saved.inbox).toMatchObject({ enabled: false, triageService: 'screen' });
      expect(saved.modelServices?.screen).toEqual(root.modelServices.screen);
    } finally {
      barrier.mockRestore();
      await manager.close();
    }
  });

  it('manages independent model services behind console auth, without exposing resolved credentials', async () => {
    vi.stubEnv('TEST_UI_MODEL_KEY', 'private-ui-model-key');
    const config = { protocol: 'responses', baseUrl: 'https://model.test/v1', model: 'screen', apiKey: { source: 'env', id: 'TEST_UI_MODEL_KEY' } };
    expect((await get('/api/model-services')).status).toBe(401);
    expect((await post('/api/model-services', 'wrong', { name: 'screen', config })).status).toBe(401);
    expect((await get('/api/model-services', handle.token, { origin: 'https://evil.example' })).status).toBe(403);
    expect((await post('/api/model-services', handle.token, { name: 'screen', config })).status).toBe(200);
    const view = await json(await get('/api/model-services', handle.token));
    expect(view.services.screen).toEqual(config);
    expect(encodeFixture(view)).not.toContain('private-ui-model-key');
    const checked = await json(await post('/api/model-services/check', handle.token, { name: 'screen' }));
    expect(checked).toEqual({ model: 'screen', note: expect.stringContaining('尚未请求') });
    expect(encodeFixture(checked)).not.toContain('private-ui-model-key');
    await post('/api/config?profile=work', handle.token, { model: 'sonnet' });
    expect((await loadRootConfig(configPath))!.modelServices!.screen).toEqual(config);
    const before = await readFile(configPath, 'utf8');
    const invalid = await post('/api/model-services', handle.token, { name: 'screen', config: { ...config, apiKey: 'literal-private-key' } });
    expect(invalid.status).toBe(400); expect(await invalid.text()).not.toContain('literal-private-key');
    expect(await readFile(configPath, 'utf8')).toBe(before);
    const root = (await loadRootConfig(configPath))!;
    root.inbox = normalizeInbox({ executorProfile: 'claude', triageService: 'screen', enabled: false }); await saveWithMonitors(root, configPath);
    expect((await post('/api/model-services/remove', handle.token, { name: 'screen' })).status).toBe(400);
    delete root.inbox.triageService; await saveWithMonitors(root, configPath);
    expect((await post('/api/model-services/remove', handle.token, { name: 'screen' })).status).toBe(200);
    expect(await json(await get('/api/model-services', handle.token))).toEqual({ services: {} });
  });

  it('rejects API calls without the token', async () => {
    expect((await get('/api/status')).status).toBe(401);
    expect((await get('/api/config', 'wrong-token-value')).status).toBe(401);
  });

  it('rejects cross-origin requests', async () => {
    const res = await get('/api/status', handle.token, { origin: 'http://evil.example.com' });
    expect(res.status).toBe(403);
  });

  it('serves the console shell without a token', async () => {
    const res = await get('/');
    expect(res.status).toBe(200);
    expect(res.headers.get('content-type')).toContain('text/html');
    expect(await res.text()).toContain('控制台');
  });

  it('uses the TOML default for status and implicit targets without a sidecar', async () => {
    await rm(join(rootDir, 'active-profile'));
    expect(await json(await get('/api/status', handle.token))).toMatchObject({ activeProfile: 'claude' });
    expect(await json(await get('/api/config', handle.token))).toMatchObject({ live: true });
  });

  it('returns status and config for the active (online) profile', async () => {
    const status = await json(await get('/api/status', handle.token));
    expect(status).toMatchObject({ hosted: true, version: 'test', activeProfile: 'claude', online: 1 });

    const config = await json(await get('/api/config', handle.token));
    expect(config.mode).toBe('personal');
    expect(config.live).toBe(true);
  });

  it('lists and edits the real implicit boot set after legacy sidecar drift', async () => {
    await writeActiveProfile(rootDir, 'work');
    const listed = await json(await get('/api/profiles', handle.token));
    expect.soft(listed.profiles).toEqual(expect.arrayContaining([
      expect.objectContaining({ name: 'claude', active: false, autostart: false }),
      expect.objectContaining({ name: 'work', active: true, autostart: true }),
    ]));
    await json(await post('/api/profiles/autostart', handle.token, { profile: 'work', enabled: false }));
    expect((await loadRootConfig(configPath))?.autostartProfiles).toEqual([]);
    const updated = await json(await get('/api/profiles', handle.token));
    expect(updated.profiles).toContainEqual(expect.objectContaining({ name: 'work', active: true, autostart: false }));
  });

  it('changes supervisor autostart independently from the active profile', async () => {
    let profiles = await json(await get('/api/profiles', handle.token));
    expect(profiles.profiles).toEqual(expect.arrayContaining([
      expect.objectContaining({ name: 'claude', active: true, autostart: true }),
      expect.objectContaining({ name: 'work', active: false, autostart: false }),
    ]));

    await json(await post('/api/profiles/autostart', handle.token, {
      profile: 'claude',
      enabled: false,
    }));
    await json(await post('/api/profiles/autostart', handle.token, {
      profile: 'work',
      enabled: true,
    }));

    profiles = await json(await get('/api/profiles', handle.token));
    expect(profiles.profiles).toEqual(expect.arrayContaining([
      expect.objectContaining({ name: 'claude', active: true, autostart: false }),
      expect.objectContaining({ name: 'work', active: false, autostart: true }),
    ]));
    expect((await loadRootConfig(configPath))?.autostartProfiles).toEqual(['work']);
  });

  it('applies a config change live to an online profile and persists it', async () => {
    const view = await json(
      await post('/api/config', handle.token, { mode: 'team', maxConcurrentRuns: 7, requireMentionInGroup: false }),
    );
    expect(view.mode).toBe('team');
    expect(view.live).toBe(true);
    expect(online.get('claude').profileConfig.mode).toBe('team'); // in-memory controls updated

    const saved = decodeFixture(await readFile(configPath, 'utf8'));
    expect(saved.profiles.claude.mode).toBe('team');
  });

  it('reads and writes an offline profile on disk (deferred, live=false)', async () => {
    const view = await json(await get('/api/config?profile=work', handle.token));
    expect(view.live).toBe(false);

    const saved = await json(
      await post('/api/config?profile=work', handle.token, { mode: 'team' }),
    );
    expect(saved.live).toBe(false);
    const disk = decodeFixture(await readFile(configPath, 'utf8'));
    expect(disk.profiles.work.mode).toBe('team');
    expect(disk.profiles.claude.mode).toBe('personal');
  });

  it('accepts custom model defaults, rejects invalid effort before saving, and resets both fields', async () => {
    const view = await json(await post('/api/config', handle.token, {
      model: 'private/web-model', reasoningEffort: 'high',
    }));
    expect(view).toMatchObject({ model: 'private/web-model', reasoningEffort: 'high', live: true });
    expect(online.get('claude').profileConfig.preferences).toMatchObject({ model: 'private/web-model', reasoningEffort: 'high' });
    const before = await readFile(configPath, 'utf8');
    const invalid = await post('/api/config', handle.token, { model: 'private/rejected', reasoningEffort: 'invalid' });
    expect(invalid.status).toBe(400);
    expect(await readFile(configPath, 'utf8')).toBe(before);
    const reset = await json(await post('/api/config', handle.token, { model: 'default', reasoningEffort: 'default' }));
    expect(reset).toMatchObject({ model: 'default', reasoningEffort: 'default' });
    expect(online.get('claude').profileConfig.preferences.model).toBeUndefined();
    expect(online.get('claude').profileConfig.preferences.reasoningEffort).toBeUndefined();
  });

  it('adds and removes access entries', async () => {
    const added = await json(await post('/api/access', handle.token, { action: 'add', kind: 'user', id: 'ou_alice' }));
    expect(added.allowedUsers).toContain('ou_alice');
    const removed = await json(await post('/api/access', handle.token, { action: 'remove', kind: 'user', id: 'ou_alice' }));
    expect(removed.allowedUsers).not.toContain('ou_alice');
  });

  it('sets and clears a per-chat @-mention override, and drops it when the chat is removed', async () => {
    await json(await post('/api/access', handle.token, { action: 'add', kind: 'chat', id: 'oc_grp' }));

    // Set an override (respond to all — no @ needed).
    const set = await json(
      await post('/api/access', handle.token, { action: 'set-mention', kind: 'chat', id: 'oc_grp', requireMention: false }),
    );
    expect(set.chatRequireMention).toEqual({ oc_grp: false });
    expect(online.get('claude').profileConfig.access.chatRequireMention).toEqual({ oc_grp: false });

    // Clear it (follow global) with null.
    const cleared = await json(
      await post('/api/access', handle.token, { action: 'set-mention', kind: 'chat', id: 'oc_grp', requireMention: null }),
    );
    expect(cleared.chatRequireMention).toEqual({});

    // Re-set then remove the chat → override is dropped too.
    await json(await post('/api/access', handle.token, { action: 'set-mention', kind: 'chat', id: 'oc_grp', requireMention: true }));
    const afterRemove = await json(
      await post('/api/access', handle.token, { action: 'remove', kind: 'chat', id: 'oc_grp' }),
    );
    expect(afterRemove.allowedChats).not.toContain('oc_grp');
    expect(afterRemove.chatRequireMention).toEqual({});
  });

  it('lists profiles with online flag from the supervisor', async () => {
    const { profiles } = await json(await get('/api/profiles', handle.token));
    const byName = Object.fromEntries(profiles.map((p: { name: string }) => [p.name, p]));
    expect(byName.claude.running).toBe(true);
    expect(byName.work.running).toBe(false);
  });

  it('lists online channels from the supervisor', async () => {
    const { bots } = await json(await get('/api/bots', handle.token));
    expect(bots.map((b: { profileName: string }) => b.profileName)).toEqual(['claude']);
  });

  it('starts and stops a profile via the supervisor', async () => {
    expect((await post('/api/profiles/start', handle.token, { profile: 'work' })).status).toBe(200);
    expect(online.has('work')).toBe(true);
    expect((await post('/api/profiles/stop', handle.token, { profile: 'claude' })).status).toBe(200);
    expect(online.has('claude')).toBe(false);
  });

  it('returns 404 for an unknown QR registration session', async () => {
    const res = await get('/api/profiles/qr/status?sessionId=nope', handle.token);
    expect(res.status).toBe(404);
  });
});
