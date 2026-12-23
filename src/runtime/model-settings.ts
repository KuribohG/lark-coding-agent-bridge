import { dirname, join } from 'node:path';
import type { MutableProfileState } from '../config/config-ops';
import { resolveAppPaths } from '../config/app-paths';
import { ScopePreferencesStore } from '../session/scope-preferences';
import { resolveModelSettings, type ModelSettings } from '../agent/model-settings';
import { readModelEnvironment } from '../agent/model-environment';
import type { AgentKind } from '../config/profile-schema';
import { profileForAgentKind } from './execution-controller';
import { configSource } from '../config/config-source';
import {
  ModelProviderRegistry,
  type ModelProviderOption,
} from '../model-provider/provider';

const stores = new WeakMap<object, Promise<ScopePreferencesStore>>();

export function scopePreferences(state: MutableProfileState): Promise<ScopePreferencesStore> {
  let pending = stores.get(state);
  if (!pending) {
    const paths = resolveAppPaths({ rootDir: dirname(state.configPath), profile: state.profile });
    pending = (async () => {
      const store = new ScopePreferencesStore(join(paths.profileDir, 'scope-preferences.json'));
      await store.load();
      return store;
    })();
    stores.set(state, pending);
    pending.catch(() => stores.delete(state));
  }
  return pending;
}

export async function modelEnvironment(
  state: MutableProfileState,
  agentKind: AgentKind = state.profileConfig.agentKind,
  discover = false,
) {
  const paths = resolveAppPaths({ rootDir: dirname(state.configPath), profile: state.profile });
  const [native, root] = await Promise.all([
    readModelEnvironment(profileForAgentKind(state.profileConfig, agentKind), paths.profileDir),
    configSource(state.configPath).current(),
  ]);
  const models = await new ModelProviderRegistry(root?.modelServices ?? {}).modelOptions(agentKind, discover);
  return { ...native, models: [...native.models, ...models] };
}

export async function modelProviderOptions(
  state: MutableProfileState,
  agentKind: AgentKind = state.profileConfig.agentKind,
): Promise<ModelProviderOption[]> {
  const root = await configSource(state.configPath).current();
  return new ModelProviderRegistry(root?.modelServices ?? {}).options(agentKind);
}

// Profile run preferences belong only to the profile's default engine.
export function profileModelDefaults(state: MutableProfileState, agentKind: AgentKind): ModelSettings {
  if (agentKind !== state.profileConfig.agentKind) return {};
  const { model, modelProvider, reasoningEffort } = state.profileConfig.preferences;
  return { model, provider: modelProvider, reasoningEffort };
}

export async function resolveRunModelSettings(
  state: MutableProfileState,
  scope: string,
  patch?: Partial<ModelSettings>,
  agentKind: AgentKind = state.profileConfig.agentKind,
) {
  const [store, environment] = await Promise.all([scopePreferences(state), modelEnvironment(state, agentKind)]);
  const overrides = { ...store.get(agentKind, scope), ...patch };
  return resolveModelSettings(profileModelDefaults(state, agentKind), overrides, environment);
}
