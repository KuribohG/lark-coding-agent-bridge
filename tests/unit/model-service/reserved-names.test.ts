import { readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';
import { resolveModelSettings } from '../../../src/agent/model-settings';
import { ConfigSource } from '../../../src/config/config-source';
import { createDefaultProfileConfig } from '../../../src/config/profile-schema';
import { createRootConfig, loadRootConfig, saveRootConfig } from '../../../src/config/profile-store';
import { ModelProviderRegistry } from '../../../src/model-provider/provider';
import { modelServiceName, type ModelServiceConfig } from '../../../src/model-service/config';
import { configureModelService, listModelServices } from '../../../src/model-service/registry';
import { ScopePreferencesStore } from '../../../src/session/scope-preferences';
import { createTmpProfile } from '../../helpers/tmp-profile';

const service: ModelServiceConfig = {
  protocol: 'responses', model: 'example-model', baseUrl: 'https://gateway.example/v1',
  apiKey: { source: 'env', id: 'RESERVED_NAME_FIXTURE_KEY' },
};
const cleanups: Array<() => Promise<void>> = [];
afterEach(async () => {
  vi.unstubAllEnvs();
  for (const cleanup of cleanups.splice(0)) await cleanup();
});

async function fixture() {
  const tmp = await createTmpProfile('provider-names-');
  cleanups.push(tmp.cleanup);
  vi.stubEnv('RESERVED_NAME_FIXTURE_KEY', 'fixture');
  const configPath = join(tmp.root, 'config.toml');
  const root = createRootConfig('test', createDefaultProfileConfig({
    agentKind: 'pi', pi: { binaryPath: 'pi', agentDir: tmp.profile },
    accounts: { app: { id: 'fixture', secret: 'fixture', tenant: 'feishu' } },
    preferences: { modelProvider: 'native' },
  }));
  await saveRootConfig(root, configPath);
  return { configPath, root, scopePath: join(tmp.profile, 'scope-preferences.json') };
}

it.each(['native', 'default'])('rejects %s at service creation and save without changing the file', async name => {
  const { configPath, root } = await fixture();
  const before = await readFile(configPath, 'utf8');
  const reserved = new RegExp(name + '.*保留');
  expect.soft(() => modelServiceName(name)).toThrow(reserved);
  await expect.soft(configureModelService(configPath, name, service)).rejects.toThrow(reserved);
  expect.soft(await listModelServices(configPath)).toEqual({});
  root.modelServices = { [name]: service };
  await expect.soft(saveRootConfig(root, configPath)).rejects.toThrow(reserved);
  expect(await readFile(configPath, 'utf8')).toBe(before);
});

it.each(['native', 'default'])('requires migration before listing a legacy %s service and binds the renamed service', async name => {
  const { configPath } = await fixture();
  const renamed = name + '-gateway';
  await configureModelService(configPath, renamed, service);
  const migrated = await readFile(configPath, 'utf8');
  expect(migrated).toContain(renamed);
  const source = new ConfigSource(configPath);
  expect((await source.current())?.modelServices).toHaveProperty(renamed);
  const legacy = migrated.replaceAll(renamed, name);
  await writeFile(configPath, legacy);
  const migration = new RegExp(name + '.*重命名');
  await expect.soft(loadRootConfig(configPath)).rejects.toThrow(migration);
  await expect.soft(listModelServices(configPath)).rejects.toThrow(migration);
  expect.soft(() => new ModelProviderRegistry({ [name]: service })).toThrow(migration);
  expect(Object.keys((await source.current())!.modelServices!)).toEqual([renamed]);
  expect(source.error?.message).toMatch(migration);
  expect(await readFile(configPath, 'utf8')).toBe(legacy);

  await writeFile(configPath, migrated);
  const root = (await loadRootConfig(configPath))!;
  expect(root.profiles.test!.preferences.modelProvider).toBe('native');
  const providers = new ModelProviderRegistry(await listModelServices(configPath));
  expect(providers.options('pi').map(option => option.id)).toEqual([renamed]);
  await expect(providers.resolveRun('pi', { provider: renamed, model: 'next' }))
    .resolves.toMatchObject({ id: renamed, pi: { model: { id: 'next' }, baseUrl: service.baseUrl } });
  await expect(providers.resolveRun('pi', { provider: 'native' })).resolves.toBeUndefined();
});

it('keeps native and inherited scope selections across a reload', async () => {
  const { scopePath } = await fixture();
  const store = new ScopePreferencesStore(scopePath);
  await store.update('pi', 'own', { provider: 'native' });
  await store.update('pi', 'inherited', { provider: 'default', model: 'next' });
  const reloaded = new ScopePreferencesStore(scopePath);
  await reloaded.load();
  const providers = new ModelProviderRegistry({ gateway: service });
  const resolve = (scope: string) => resolveModelSettings(
    { provider: 'gateway' }, reloaded.get('pi', scope), { models: [], defaults: {} },
  );
  expect(resolve('own')).toMatchObject({ provider: 'native', providerSource: 'scope' });
  expect(resolve('inherited')).toMatchObject({ provider: 'gateway', providerSource: 'profile', model: 'next' });
  await expect(providers.resolveRun('pi', resolve('own'))).resolves.toBeUndefined();
  await expect(providers.resolveRun('pi', resolve('inherited'))).resolves.toMatchObject({ id: 'gateway', pi: { model: { id: 'next' } } });
});
