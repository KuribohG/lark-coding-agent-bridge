import { ensureSharedAgentAssets, resolveAgentState } from './state-layout';
import { log } from '../core/logger';
import { AgyAdapter } from './agy/adapter';
import { agyExecutionCapabilities } from './agy/capabilities';
import type { AgentLaunchProfiles } from './launch-config';
import { ClaudeAdapter } from './claude/adapter';
import { CLAUDE_EXECUTION_CAPABILITIES } from './claude/capabilities';
import { CodexAdapter } from './codex/adapter';
import { codexExecutionCapabilities } from './codex/capabilities';
import { DshAdapter } from './dsh/adapter';
import { DSH_EXECUTION_CAPABILITIES } from './dsh/capabilities';
import { PiAdapter } from './pi/adapter';
import { piBashTimeouts } from './pi/bash-timeout';
import { PI_EXECUTION_CAPABILITIES } from './pi/capabilities';
import { PiSdkAdapter } from './pi-sdk/adapter';
import { piSdkSandbox } from './pi-sdk/sandbox';
import { PI_SDK_EXECUTION_CAPABILITIES } from './pi-sdk/capabilities';
import {
  agentLaunchPatch,
  capabilityForBackend,
  type AgentCapability,
} from './capability';
import {
  AGENT_BACKEND_SPECS,
  AGENT_KINDS,
  REGISTERED_AGENT_KINDS,
  agentDisplayName,
  isAgentKind,
  isRegisteredAgentKind,
  type AgentBackendSpec,
} from './backend-spec';
import type { AgentAdapter, AgentExecutionCapabilities } from './types';
import type { AgentSystemPrompt } from './system-prompt';
import type { AgentExecutionProfile, AgentKind } from '../config/profile-schema';
import { accessToCodexSandbox } from '../config/permissions';
import { buildAgentEnvironment } from './launch-env';
import type { ModelProviderRegistry } from '../model-provider/provider';

export interface AgentBackend extends AgentBackendSpec {
  capability(profile: Pick<AgentExecutionProfile, 'agentKind' | 'permissions'>): AgentCapability;
  executionCapabilities(
    profile: Pick<AgentExecutionProfile, 'agentKind' | 'permissions' | 'pi' | 'agy'>,
  ): AgentExecutionCapabilities;
  existingProfile(profile: AgentExecutionProfile): Partial<AgentExecutionProfile>;
  launchPatch(binaryPath: string): AgentLaunchProfiles;
  createAdapter(input: CreateAgentAdapterInput): AgentAdapter;
}

export interface CreateAgentAdapterInput {
  modelProviders?: ModelProviderRegistry;
  profile: AgentExecutionProfile & { preferences?: { model?: string } };
  /** Live default model; startup-pinned providers (Codex daemon) resolve with it instead of the build-time snapshot. */
  currentModel?: () => string | undefined;
  profileDir: string;
  env: NodeJS.ProcessEnv;
  systemPrompt: AgentSystemPrompt;
}

const IMPLEMENTATIONS: Record<AgentKind, Pick<AgentBackend, 'executionCapabilities' | 'createAdapter'>> = {
  agy: {
    executionCapabilities: (profile) => agyExecutionCapabilities(profile.agy?.transport),
    createAdapter: ({ profile, env, systemPrompt }) => new AgyAdapter({
      binary: profile.agy?.binaryPath,
      transport: profile.agy?.transport,
      authMode: profile.agy?.authMode,
      apiKey: profile.agy?.apiKey,
      baseUrl: profile.agy?.baseUrl,
      model: profile.agy?.model,
      contextWindow: profile.agy?.contextWindow,
      context1m: profile.agy?.context1m,
      additionalDirs: profile.agy?.additionalDirs,
      unsetEnv: profile.agy?.unsetEnv,
      env: buildAgentEnvironment(env, profile.agy?.env, process.env, profile.agy?.unsetEnv),
      systemPrompt,
    }),
  },
  claude: {
    executionCapabilities: () => CLAUDE_EXECUTION_CAPABILITIES,
    createAdapter: ({ profile, profileDir, env, systemPrompt }) => new ClaudeAdapter({
      binary: profile.claude?.binaryPath,
      configDir: profile.claude?.configDir,
      authMode: profile.claude?.authMode,
      apiKey: profile.claude?.apiKey,
      authToken: profile.claude?.authToken,
      baseUrl: profile.claude?.baseUrl,
      model: profile.claude?.model,
      context1m: profile.claude?.context1m,
      unsetEnv: profile.claude?.unsetEnv,
      mcpConfig: profile.claude?.mcpConfig,
      autoMemoryDirectory: resolveAgentState(profile, 'claude', { profileDir, env }).memoryDir,
      env: buildAgentEnvironment(env, profile.claude?.env, process.env, profile.claude?.unsetEnv),
      systemPrompt,
    }),
  },
  codex: {
    executionCapabilities: () => codexExecutionCapabilities(),
    createAdapter: ({ profile, profileDir, env, systemPrompt, modelProviders, currentModel }) => {
      const codex = profile.codex;
      if (!codex?.binaryPath) throw new Error('codex profile requires codex.binaryPath');
      const state = resolveAgentState(profile, 'codex', { profileDir, env });
      return new CodexAdapter({
        binary: codex.binaryPath,
        authMode: codex.authMode,
        apiKey: codex.apiKey,
        baseUrl: codex.baseUrl,
        model: codex.model,
        context1m: codex.context1m,
        unsetEnv: codex.unsetEnv,
        systemPrompt,
        transport: codex.transport,
        appServerMode: codex.appServerMode,
        startupProvider: () => modelProviders?.resolveStartup('codex', currentModel ? currentModel() : profile.preferences?.model, codex.provider),
        profileStateDir: profileDir,
        ...(state.exportHome ? { codexHome: state.home } : {}),
        inheritCodexHome: codex.authMode === 'api_key'
          ? false
          : codex.authMode === 'oauth'
            ? (codex.inheritCodexHome ?? true)
            : codex.inheritCodexHome === true,
        ignoreUserConfig: codex.ignoreUserConfig === true,
        ignoreRules: codex.ignoreRules,
        sandbox: accessToCodexSandbox(profile.permissions.defaultAccess),
        env: buildAgentEnvironment(env, codex.env, process.env, codex.unsetEnv),
      });
    },
  },
  dsh: {
    executionCapabilities: () => DSH_EXECUTION_CAPABILITIES,
    // Each run brings its host-owned session, so the adapter itself holds no launch state.
    createAdapter: () => new DshAdapter(),
  },
  pi: {
    executionCapabilities: (profile) => (
      profile.pi?.transport === 'sdk' ? PI_SDK_EXECUTION_CAPABILITIES : PI_EXECUTION_CAPABILITIES
    ),
    createAdapter: ({ profile, profileDir, env, systemPrompt }) => {
      const pi = profile.pi;
      if (!pi?.binaryPath) throw new Error('pi profile requires pi.binaryPath');
      if (pi.transport === 'sdk') {
        return new PiSdkAdapter({
          config: pi,
          profileStateDir: profileDir,
          env: buildAgentEnvironment(env, pi.env, process.env, pi.unsetEnv),
          systemPrompt,
          ...(profile.execSandbox?.enabled ? { sandbox: piSdkSandbox(profile, { profileDir, env }) } : {}),
        });
      }
      return new PiAdapter({
        binary: pi.binaryPath,
        agentDir: pi.agentDir,
        profileStateDir: profileDir,
        env: buildAgentEnvironment(env, pi.env, process.env, pi.unsetEnv),
        systemPrompt,
        bashTimeouts: piBashTimeouts(pi),
      });
    },
  },
};

const BACKENDS = Object.fromEntries(REGISTERED_AGENT_KINDS.map((kind): [AgentKind, AgentBackend] => [kind, {
  ...AGENT_BACKEND_SPECS[kind],
  ...IMPLEMENTATIONS[kind],
  capability: (profile: Pick<AgentExecutionProfile, 'permissions'>) => capabilityForBackend(kind, profile),
  existingProfile: (profile: AgentExecutionProfile) => profile[kind] ? { [kind]: profile[kind] } : {},
  launchPatch: (binaryPath: string) => agentLaunchPatch(kind, binaryPath),
}])) as Record<AgentKind, AgentBackend>;

export { AGENT_KINDS };
export const AGENT_OPTIONS = Object.freeze(AGENT_KINDS.map((kind) => ({
  value: kind,
  label: BACKENDS[kind].displayName,
})));

export function backendFor(kind: AgentKind): AgentBackend {
  return BACKENDS[kind];
}

export { agentDisplayName, isAgentKind, isRegisteredAgentKind };

export function capabilityForProfile(
  profile: Pick<AgentExecutionProfile, 'agentKind' | 'permissions'>,
): AgentCapability {
  return backendFor(profile.agentKind).capability(profile);
}

export function executionCapabilitiesForProfile(
  profile: Pick<AgentExecutionProfile, 'agentKind' | 'permissions' | 'pi' | 'agy'>,
): AgentExecutionCapabilities {
  return backendFor(profile.agentKind).executionCapabilities(profile);
}

export function detectedAgentCandidates(): Array<{
  kind: AgentKind;
  command: string;
}> {
  return AGENT_KINDS.map((kind) => {
    const backend = backendFor(kind);
    return {
      kind,
      command: process.env[backend.commandEnv] ?? backend.defaultCommand,
    };
  });
}

export function createAgentAdapter(input: CreateAgentAdapterInput): AgentAdapter {
  linkSharedAgentAssets(input);
  return backendFor(input.profile.agentKind).createAdapter(input);
}

function linkSharedAgentAssets(input: CreateAgentAdapterInput): void {
  const shared = input.profile.state?.shared;
  if (!shared) return;
  try {
    const layout = resolveAgentState(input.profile, input.profile.agentKind, { profileDir: input.profileDir, env: input.env });
    const report = ensureSharedAgentAssets(layout, shared);
    if (report.linked.length > 0) log.info('agent-state', 'shared-linked', { agent: layout.kind, linked: report.linked });
    if (report.conflicts.length > 0) log.warn('agent-state', 'shared-conflict', { agent: layout.kind, conflicts: report.conflicts });
  } catch (err) {
    log.fail('agent-state', err, { step: 'link-shared', agent: input.profile.agentKind });
  }
}
