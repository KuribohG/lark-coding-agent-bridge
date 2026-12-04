import { createDefaultProfileConfig } from '../../../src/config/profile-schema';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { applyPreferencesChange, preparePreferencesChange } from '../../../src/runtime/preferences';
import { mkdtemp, readFile, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { parse } from 'smol-toml';
import {
  documentToRoot,
  formatDocument,
  parseDocument,
  resolveExecutionProfile,
  resolveRun,
  rootToDocument,
} from '../../../src/config/document';
import { diffValues, editToml, parseKeyPath } from '../../../src/config/toml-edit';
import { getAutostartProfiles, loadRootConfig, saveRootConfig } from '../../../src/config/profile-store';
import { inspectConfig, patchConfig } from '../../../src/config/service';
import { getCacheKeepalive } from '../../../src/config/schema';
import { reconcileProfile, type ReconcileTarget } from '../../../src/runtime/config-reconciler';
import type { ProfileConfig } from '../../../src/config/profile-schema';
import { larkDisplay } from '../../../src/channels/lark/config';
import { filterWebState } from '../../../src/channels/web/config';
import { initialState } from '../../../src/runtime/run-state';

vi.mock('../../../src/runtime/model-settings', () => ({ modelEnvironment: async () => ({ defaults: {}, models: [] }) }));

const source = `# handwritten configuration
version = 3
[defaults.run]
model = "global-model" # keep this
max_concurrent_runs = 3
[agents.codex.run]
effort = "high"
[channels.lark]
show_tools = false
progress = "detailed"
[channels.web]
show_tools = true
show_reasoning = false
[profiles.bot]
agent = "codex"
[profiles.bot.accounts.app]
id = "cli_test"
secret = { source = "env", id = "TEST_SECRET" }
tenant = "feishu"
[profiles.bot.run]
model = "profile-model"
[profiles.other]
agent = "claude"
[profiles.other.accounts.app]
id = "cli_other"
secret = { source = "env", id = "OTHER_SECRET" }
tenant = "feishu"
`;
const roots: string[] = [];
async function reload(state: ReconcileTarget['state'], path: string, execution?: ReconcileTarget['execution']) {
  const root = (await loadRootConfig(path))!;
  return (await reconcileProfile({ profile: 'bot', state, execution, modelServices: root.modelServices ?? {},
    applyLarkCliIdentity: async () => true }, root, { trigger: 'test' })).report;
}
const view = (profile: ProfileConfig) => ({ profileConfig: profile, cfg: profile });
afterEach(async () => { await Promise.all(roots.splice(0).map(root => rm(root, { recursive: true, force: true }))); });
async function file(text = source) {
  const root = await mkdtemp(join(tmpdir(), 'bridge-config-v3-')); roots.push(root);
  const path = join(root, 'config.toml'); await writeFile(path, text); return path;
}

describe('layered configuration', () => {
  it('round-trips the exec sandbox table without leaking internal field names', () => {
    const doc = parseDocument(source);
    doc.profiles.bot!.exec_sandbox = {
      enabled: true, require_landlock: true, allow_tcp: false, read_write: ['/data'], read_only: [],
    };
    const root = documentToRoot(doc);
    const expected = { enabled: true, requireLandlock: true, allowTcp: false, readWrite: ['/data'], readOnly: [] };
    expect(root.profiles.bot!.execSandbox).toEqual(expected);
    const text = formatDocument(rootToDocument(root));
    expect(text).toContain('require_landlock');
    expect(text).not.toContain('requireLandlock');
    expect(documentToRoot(parseDocument(text)).profiles.bot!.execSandbox).toEqual(expected);
  });

  it('rejects unknown or camelCase exec_sandbox keys', () => {
    const doc = parseDocument(source);
    (doc.profiles.bot as Record<string, unknown>).exec_sandbox = { enabled: true, readWrite: ['/data'] };
    expect(() => parseDocument(formatDocument(doc))).toThrow('exec_sandbox.readWrite');
  });

  it('resolves, reports and reloads workflow budgets through all execution layers', async () => {
    const path = await file();
    expect((await inspectConfig(path, 'bot')).run.workflow_timeout_minutes).toEqual({ value: 480, source: 'built-in' });
    for (const [layer, minutes] of [['defaults.run', 600], ['agents.codex.run', 720], ['profiles.bot.run', 960]] as const) {
      await patchConfig(path, [...layer.split('.'), 'workflow_timeout_minutes'], minutes);
      expect((await inspectConfig(path, 'bot')).run.workflow_timeout_minutes).toEqual({ value: minutes, source: `${layer}.workflow_timeout_minutes` });
    }
    const root = (await loadRootConfig(path))!;
    expect(root.profiles.other!.preferences.workflowTimeoutMinutes).toBe(600);
    const roundtrip = documentToRoot(parseDocument(formatDocument(rootToDocument(root))));
    expect(roundtrip.profiles.bot!.preferences.workflowTimeoutMinutes).toBe(960);
    const state = view(root.profiles.bot!);
    await patchConfig(path, ['profiles', 'bot', 'run', 'workflow_timeout_minutes'], undefined);
    expect((await reload(state, path)).pending).toEqual([]);
    expect(state.profileConfig.preferences.workflowTimeoutMinutes).toBe(720);
    expect(state.cfg.preferences.workflowTimeoutMinutes).toBe(720);
  });

  it.each([0, -1, 10081, 1.5, '480'])('rejects an invalid workflow timeout: %s', value => {
    const doc = parseDocument(source);
    doc.defaults!.run!.workflow_timeout_minutes = value;
    expect(() => parseDocument(formatDocument(doc))).toThrow('workflow_timeout_minutes');
  });

  it('resolves cache keep-alive settings, which stay off until an interval is configured', async () => {
    const path = await file();
    const run = (await inspectConfig(path, 'bot')).run;
    expect([run.cache_keepalive_interval_minutes, run.cache_keepalive_max_pings, run.cache_keepalive_min_context_tokens].map(item => item!.value))
      .toEqual([0, 6, 100000]);
    expect(getCacheKeepalive((await loadRootConfig(path))!.profiles.bot!)).toBeUndefined();
    await patchConfig(path, ['profiles', 'bot', 'run', 'cache_keepalive_interval_minutes'], 50);
    expect(getCacheKeepalive((await loadRootConfig(path))!.profiles.bot!)).toEqual({ intervalMs: 3_000_000, maxPings: 6, minContextTokens: 100000 });
    await patchConfig(path, ['defaults', 'run', 'cache_keepalive_max_pings'], 4);
    await patchConfig(path, ['profiles', 'bot', 'run', 'cache_keepalive_min_context_tokens'], 0);
    expect(getCacheKeepalive((await loadRootConfig(path))!.profiles.bot!)).toEqual({ intervalMs: 3_000_000, maxPings: 4, minContextTokens: 0 });
    await patchConfig(path, ['profiles', 'bot', 'run', 'cache_keepalive_interval_minutes'], 0);
    expect(getCacheKeepalive((await loadRootConfig(path))!.profiles.bot!)).toBeUndefined();
  });

  it.each([['cache_keepalive_interval_minutes', -1], ['cache_keepalive_interval_minutes', 1441], ['cache_keepalive_max_pings', 0],
    ['cache_keepalive_max_pings', 101], ['cache_keepalive_min_context_tokens', -1], ['cache_keepalive_min_context_tokens', 1.5]])(
    'rejects an out-of-range %s: %s', (key, value) => {
      const doc = parseDocument(source);
      doc.defaults!.run![key] = value;
      expect(() => parseDocument(formatDocument(doc))).toThrow(key);
    });

  it.each([1, 10080])('accepts workflow timeout boundary %i', value => {
    const doc = parseDocument(source);
    doc.defaults!.run!.workflow_timeout_minutes = value;
    expect(resolveRun(parseDocument(formatDocument(doc)), 'codex', 'bot').preferences.workflowTimeoutMinutes).toBe(value);
  });

  it('keeps active network settings until reconnect while reloading display settings', async () => {
    const path = await file(source + `
[channels.lark.network]
proxy = "http://proxy.example:3128"
no_proxy = "localhost"
`);
    const root = (await loadRootConfig(path))!;
    const profile = root.profiles.bot!;
    const state = view(profile);
    await patchConfig(path, ['channels', 'lark', 'profiles', 'bot', 'network', 'proxy'], 'direct');
    await patchConfig(path, ['channels', 'lark', 'profiles', 'bot', 'show_tools'], true);
    const result = await reload(state, path);
    expect(result.pending.map(change => [change.label, change.apply])).toEqual([['channels.lark.network.proxy', 'reconnect']]);
    expect(result.applied).toEqual(['channels.lark.show_tools']);
    expect(state.cfg.channels?.lark).toMatchObject({ show_tools: true,
      network: { proxy: 'http://proxy.example:3128', no_proxy: 'localhost' } });
    expect((await loadRootConfig(path))!.profiles.bot!.channels?.lark?.network?.proxy).toBe('direct');
    const inspected = await inspectConfig(path, 'bot');
    expect(inspected.channels.lark?.['network.proxy']).toEqual({ value: 'direct', source: 'channels.lark.profiles.bot.network.proxy' });
    expect(inspected.channels.lark?.['network.no_proxy']).toEqual({ value: 'localhost', source: 'channels.lark.network.no_proxy' });
  });

  it('preserves network settings through unrelated preference saves', async () => {
    const path = await file(source + '\n[channels.lark.network]\nproxy = "direct"\n');
    const root = (await loadRootConfig(path))!;
    root.profiles.bot!.preferences.model = 'new-model';
    await saveRootConfig(root, path);
    const saved = (await loadRootConfig(path))!;
    expect(saved.profiles.bot!.channels?.lark?.network).toEqual({ proxy: 'direct' });
    expect(saved.profiles.other!.channels?.lark?.network).toEqual({ proxy: 'direct' });
  });

  it('rejects inline monitoring settings', () => {
    expect(() => parseDocument(source + '\n[monitoring.concurrency]\nanalysis = 7\n')).toThrow('monitoring');
  });

  it.each([undefined, 'app-server'] as const)('preserves transport=%s across launch inheritance and round trips', transport => {
    const inherited = source + '\n[agents.codex.launch]\ntransport = "app-server"\n';
    const text = transport ? inherited + `\n[profiles.bot.launch]\ntransport = "${transport}"\n` : source;
    const root = documentToRoot(parseDocument(text));
    const expected = {
      transport: transport ?? 'app-server',
      appServerMode: 'daemon',
      ignoreUserConfig: false,
      ignoreRules: false,
    };
    expect(root.profiles.bot!.codex).toMatchObject(expected);
    expect(documentToRoot(parseDocument(formatDocument(rootToDocument(root)))).profiles.bot!.codex).toMatchObject(expected);
  });

  it('inherits and round-trips explicit per-run app-server mode', () => {
    const text = source + `
[agents.codex.launch]
appServerMode = "per-run"
`;
    const root = documentToRoot(parseDocument(text));
    expect(root.profiles.bot!.codex?.appServerMode).toBe('per-run');
    expect(documentToRoot(parseDocument(formatDocument(rootToDocument(root))))
      .profiles.bot!.codex?.appServerMode).toBe('per-run');
    expect(() => parseDocument(source + '\n[agents.codex.launch]\nappServerMode = "background"\n'))
      .toThrow(/daemon or per-run/);
  });

  it('keeps executable and state-directory controls separate for every switchable agent', () => {
    const text = source + `
[agents.claude.launch]
binaryPath = "/opt/claude"
configDir = "/state/claude"
mcpConfig = "/state/claude/mcp.json"
[agents.pi.launch]
binaryPath = "/opt/pi"
agentDir = "/state/pi"
[agents.codex.launch]
binaryPath = "/opt/codex"
codexHome = "/state/codex"
`;
    const root = documentToRoot(parseDocument(text));
    expect(root.profiles.bot).toMatchObject({
      claude: { binaryPath: '/opt/claude', configDir: '/state/claude', mcpConfig: '/state/claude/mcp.json' },
      pi: { binaryPath: '/opt/pi', agentDir: '/state/pi' },
      codex: { binaryPath: '/opt/codex', codexHome: '/state/codex' },
    });
    expect(documentToRoot(parseDocument(formatDocument(rootToDocument(root)))).profiles.bot).toMatchObject({
      claude: { binaryPath: '/opt/claude', configDir: '/state/claude', mcpConfig: '/state/claude/mcp.json' },
      pi: { binaryPath: '/opt/pi', agentDir: '/state/pi' },
      codex: { binaryPath: '/opt/codex', codexHome: '/state/codex' },
    });
  });

  it('rejects native state-directory fields on the wrong agent', () => {
    expect(() => parseDocument(source + '\n[agents.codex.launch]\nagentDir = "/state/pi"\n')).toThrow(/unknown setting/);
    expect(() => parseDocument(source + '\n[agents.pi.launch]\ncodexHome = "/state/codex"\n')).toThrow(/unknown setting/);
    expect(() => parseDocument(source + '\n[agents.codex.launch]\nmcpConfig = "/state/mcp.json"\n')).toThrow(/unknown setting/);
  });

  it('preserves pi SDK transport launch fields across round trips', () => {
    const text = source + `
[agents.pi.launch]
binaryPath = "/opt/pi"
agentDir = "/state/pi"
transport = "sdk"
sdkPath = "/opt/pi/dist/index.js"
nodePath = "/opt/node/bin/node"
idleTtlMs = 60000
maxSessions = 32
sessionPersistence = "memory"
bashDefaultTimeoutSeconds = 300
bashMaxTimeoutSeconds = 7200
`;
    const expected = {
      binaryPath: '/opt/pi',
      agentDir: '/state/pi',
      transport: 'sdk',
      sdkPath: '/opt/pi/dist/index.js',
      nodePath: '/opt/node/bin/node',
      idleTtlMs: 60000,
      maxSessions: 32,
      sessionPersistence: 'memory',
      bashDefaultTimeoutSeconds: 300,
      bashMaxTimeoutSeconds: 7200,
    };
    const root = documentToRoot(parseDocument(text));
    expect(root.profiles.bot!.pi).toMatchObject(expected);
    expect(documentToRoot(parseDocument(formatDocument(rootToDocument(root)))).profiles.bot!.pi).toMatchObject(expected);
  });

  it.each([
    '[agents.pi.launch]\ntransport = "exec"',
    '[agents.pi.launch]\nsessionPersistence = "disk"',
    '[agents.pi.launch]\nidleTtlMs = "60000"',
    '[agents.pi.launch]\nbashDefaultTimeoutSeconds = "600"',
  ])('rejects invalid pi SDK launch settings: %s', fragment => {
    expect(() => parseDocument(source + '\n' + fragment)).toThrow();
  });

  it('preserves agy transport launch settings across round trips and rejects invalid values', () => {
    const text = source + `
[agents.agy.launch]
binaryPath = "/opt/agy"
transport = "acp"
[profiles.agybot]
agent = "agy"
[profiles.agybot.accounts.app]
id = "cli_agy"
secret = { source = "env", id = "AGY_SECRET" }
tenant = "feishu"
[profiles.agybot.launch]
transport = "stream-json"
`;
    const root = documentToRoot(parseDocument(text));
    expect(root.profiles.bot!.agy).toMatchObject({ binaryPath: '/opt/agy', transport: 'acp' });
    expect(root.profiles.agybot!.agy).toMatchObject({ binaryPath: '/opt/agy', transport: 'stream-json' });
    const roundtripped = documentToRoot(parseDocument(formatDocument(rootToDocument(root))));
    expect(roundtripped.profiles.bot!.agy).toMatchObject({ binaryPath: '/opt/agy', transport: 'acp' });
    expect(roundtripped.profiles.agybot!.agy).toMatchObject({ binaryPath: '/opt/agy', transport: 'stream-json' });
    expect(() => parseDocument(source + '\n[agents.agy.launch]\ntransport = "sdk"\n')).toThrow(/stream-json or acp/);
  });

  it('inherits, merges and round-trips launch environment values', () => {
    const text = source + `
[agents.codex.launch.env]
HTTP_PROXY = "$HTTP_PROXY"
NO_PROXY = "localhost,127.0.0.1"
[profiles.bot.launch.env]
HTTP_PROXY = "http://profile-proxy.internal:8080"
HTTPS_PROXY = "\${HTTPS_PROXY}"
`;
    const root = documentToRoot(parseDocument(text));
    expect(root.profiles.bot!.codex?.env).toEqual({
      HTTP_PROXY: 'http://profile-proxy.internal:8080',
      HTTPS_PROXY: '${HTTPS_PROXY}',
      NO_PROXY: 'localhost,127.0.0.1',
    });
    expect(documentToRoot(parseDocument(formatDocument(rootToDocument(root))))
      .profiles.bot!.codex?.env).toEqual(root.profiles.bot!.codex?.env);
  });

  it.each([
    '[agents.codex.launch.env]\n"BAD-NAME" = "x"\n',
    '[agents.pi.launch.env]\nHTTP_PROXY = 8080\n',
  ])('rejects invalid launch environment tables: %s', fragment => {
    expect(() => parseDocument(source + fragment)).toThrow(/env/);
  });

  it.each([
    '[agents.codex.launch]\ntransport = "exec"',
    '[profiles.bot.launch]\ntransport = "exec"',
    '[agents.codex.launch]\nignoreRules = true',
    '[profiles.bot.launch]\nignoreUserConfig = true',
  ])('rejects removed exec settings before runtime: %s', fragment => {
    expect(() => parseDocument(source + '\n' + fragment)).toThrow(/app-server/);
  });

  it('inherits execution settings independently of each frontend', () => {
    const doc = parseDocument(source); const root = documentToRoot(doc);
    expect(root.profiles.bot!.preferences).toEqual({ model: 'profile-model', reasoningEffort: 'high', maxConcurrentRuns: 3 });
    expect(root.profiles.other!.preferences.model).toBe('global-model');
    expect(root.profiles.bot!.preferences).not.toHaveProperty('showToolCalls');
    expect(root.profiles.bot!.channels?.lark).toMatchObject({ show_tools: false, progress: 'detailed' });
    expect(root.profiles.bot!.channels?.web).toEqual({ show_tools: true, show_reasoning: false });
    expect(resolveRun(doc, 'codex', 'bot').sources.model).toBe('profiles.bot.run.model');
  });

  it('inherits and round-trips the per-profile Lark message debounce', () => {
    const text = source.replace(
      'progress = "detailed"',
      'progress = "detailed"\nmessage_debounce_ms = 600',
    ) + '\n[channels.lark.profiles.bot]\nmessage_debounce_ms = 250\n';
    const root = documentToRoot(parseDocument(text));

    expect(larkDisplay(root.profiles.bot!).message_debounce_ms).toBe(250);
    expect(larkDisplay(root.profiles.other!).message_debounce_ms).toBe(600);
    expect(documentToRoot(parseDocument(formatDocument(rootToDocument(root))))
      .profiles.bot!.channels?.lark?.message_debounce_ms).toBe(250);
  });

  it('keeps the supervisor autostart set independent from the active profile', () => {
    const withBootSet = source + `
[bridge]
active_profile = "bot"
autostart_profiles = ["bot", "other"]
`;
    const root = documentToRoot(parseDocument(withBootSet));
    expect(root.activeProfile).toBe('bot');
    expect(getAutostartProfiles(root)).toEqual(['bot', 'other']);
    expect(documentToRoot(parseDocument(formatDocument(rootToDocument(root)))).autostartProfiles)
      .toEqual(['bot', 'other']);

    const legacy = documentToRoot(parseDocument(source));
    expect(legacy.autostartProfiles).toBeUndefined();
    expect(getAutostartProfiles(legacy)).toEqual(['bot']);

    const empty = documentToRoot(parseDocument(withBootSet.replace('["bot", "other"]', '[]')));
    expect(getAutostartProfiles(empty)).toEqual([]);

    expect(() => parseDocument(withBootSet.replace('"other"]', '"missing"]')))
      .toThrow('autostart_profiles: profile not found');
  });

  it('resolves an account-free execution profile for standalone channels', () => {
    const doc = parseDocument(source + `
[agents.codex.launch]
binaryPath = "/opt/codex"
env = { HTTP_PROXY = "$HTTP_PROXY" }
[agents.pi.launch]
binaryPath = "/opt/pi"
`);
    const execution = resolveExecutionProfile(doc, 'codex', {
      profile: 'bot',
      fallbackPermissions: { defaultAccess: 'workspace', maxAccess: 'workspace' },
    });
    expect(execution.agentKind).toBe('codex');
    expect(execution.permissions).toEqual({ defaultAccess: 'workspace', maxAccess: 'workspace' });
    expect(execution.codex?.binaryPath).toBe('/opt/codex');
    expect(execution.codex?.env).toEqual({ HTTP_PROXY: '$HTTP_PROXY' });
    expect(execution.pi?.binaryPath).toBe('/opt/pi');
  });

  it('shares the workflow table with every profile and round-trips it', () => {
    const doc = parseDocument(source + `
[workflow]
train_directory = "/tmp/trains"
wsfs_state_directory = "~/wsfs-state"
giv_repo_directory = "/hf3fs/giv-repos"
signal_isolation = false
`);
    const root = documentToRoot(doc);
    const placement = { trainDirectory: '/tmp/trains', wsfsStateDirectory: '~/wsfs-state', givRepoDirectory: '/hf3fs/giv-repos', signalIsolation: false };
    expect(root.workflow).toEqual(placement);
    for (const profile of Object.values(root.profiles)) expect(profile.workflow).toEqual(placement);
    // A host without messaging credentials resolves the same table.
    expect(resolveExecutionProfile(doc, 'codex', { profile: 'bot' }).workflow).toEqual(placement);
    const written = parse(formatDocument(rootToDocument(root)));
    expect(written.workflow).toEqual({ train_directory: '/tmp/trains', wsfs_state_directory: '~/wsfs-state', giv_repo_directory: '/hf3fs/giv-repos', signal_isolation: false });
    for (const profile of Object.values(written.profiles as Record<string, object>)) expect(profile).not.toHaveProperty('workflow');
    // Without the table nothing is written, and nothing is set.
    expect(documentToRoot(parseDocument(source)).workflow).toBeUndefined();
    expect(parse(formatDocument(rootToDocument(documentToRoot(parseDocument(source))))).workflow).toBeUndefined();
    expect(() => parseDocument(source + '\n[workflow]\ntrain_dir = "/tmp/x"\n')).toThrow('workflow.train_dir: unknown setting');
    expect(() => parseDocument(source + '\n[workflow]\ntrain_directory = "relative/x"\n')).toThrow('workflow.train_directory: expected an absolute or ~/ path');
    expect(() => parseDocument(source + '\n[workflow]\nwsfs_state_directory = ""\n')).toThrow('workflow.wsfs_state_directory: expected a nonempty path');
    expect(() => parseDocument(source + '\n[workflow]\nsignal_isolation = "off"\n')).toThrow('workflow.signal_isolation: expected boolean');
    // Saying it is on is kept as said, apart from the directories.
    const on = documentToRoot(parseDocument(source + '\n[workflow]\nsignal_isolation = true\n'));
    expect(on.workflow).toEqual({ signalIsolation: true });
    expect(parse(formatDocument(rootToDocument(on))).workflow).toEqual({ signal_isolation: true });
  });

  it('keeps the workflow placement through an unrelated save and applies an edit of it without a restart', async () => {
    const path = await file(source + '\n[workflow]\ntrain_directory = "/tmp/trains"\n');
    const root = (await loadRootConfig(path))!;
    root.profiles.bot!.preferences.model = 'new-model';
    await saveRootConfig(root, path);
    expect((await loadRootConfig(path))!.workflow).toEqual({ trainDirectory: '/tmp/trains' });
    expect(await readFile(path, 'utf8')).toContain('[workflow]\ntrain_directory = "/tmp/trains"');
    // A running host reads the profile on every use: the reload hands it the new table, and nothing is left pending.
    const state = view((await loadRootConfig(path))!.profiles.bot!);
    await patchConfig(path, ['workflow', 'train_directory'], '/tmp/elsewhere');
    await patchConfig(path, ['workflow', 'wsfs_state_directory'], '/tmp/state');
    await patchConfig(path, ['workflow', 'giv_repo_directory'], '/tmp/giv-repos');
    await patchConfig(path, ['workflow', 'signal_isolation'], false);
    expect((await reload(state, path)).pending).toEqual([]);
    expect(state.profileConfig.workflow).toEqual({ trainDirectory: '/tmp/elsewhere', wsfsStateDirectory: '/tmp/state', givRepoDirectory: '/tmp/giv-repos', signalIsolation: false });
    await patchConfig(path, ['workflow', 'train_directory'], undefined);
    await patchConfig(path, ['workflow', 'wsfs_state_directory'], undefined);
    await patchConfig(path, ['workflow', 'giv_repo_directory'], undefined);
    await patchConfig(path, ['workflow', 'signal_isolation'], undefined);
    expect((await reload(state, path)).pending).toEqual([]);
    expect(state.profileConfig.workflow ?? {}).toEqual({});
  });

  it('distinguishes removing an override, native delegation and disabled values', () => {
    const inherited = parseDocument(editToml(source, ['profiles','bot','run','model'], undefined));
    expect(resolveRun(inherited, 'codex', 'bot').preferences.model).toBe('global-model');
    const native = parseDocument(editToml(source, ['profiles','bot','run','model'], { source: 'native' }));
    expect(resolveRun(native, 'codex', 'bot').preferences.model).toBeUndefined();
    const zero = parseDocument(editToml(source, ['profiles','bot','run','idle_timeout_minutes'], 0));
    expect(resolveRun(zero, 'codex', 'bot').preferences.runIdleTimeoutMinutes).toBe(0);
  });

  it.each([
    'channels = false',
    '[profiles.bot]\nagent = "codex"\n[profiles.bot.access]\nallowedUser = ["oops"]',
    '[profiles.bot]\nagent = "codex"\n[profiles.bot.access]\nrequireMentionInGroup = "false"',
    '[defaults.output]\nprogress = "brief"',
    '[agents.codex.output]\nshow_tools = false',
    '[profiles.bot.run]\nshow_tools = false',
    '[channels.web]\nprogress = "brief"',
    '[channels.lark]\nmessage_debounce_ms = -1',
    '[channels.lark]\nmessage_debounce_ms = 5001',
    '[channels.lark]\nmessage_debounce_ms = 1.5',
    '[channels.lark]\nmessage_debounce_ms = "250"',
    '[defaults.run]\nmax_concurrent_runs = 0',
  ])('rejects misplaced or invalid settings: %s', fragment => {
    expect(() => parseDocument(`version = 3\n${fragment}`)).toThrow();
  });

  it('rejects JSON instead of maintaining a second runtime format', async () => {
    await expect(loadRootConfig(await file('{"schemaVersion":2,"profiles":{}}'))).rejects.toThrow();
  });

  it('writes only changed overrides and preserves unrelated comments', async () => {
    const path = await file(); const root = (await loadRootConfig(path))!;
    root.profiles.bot!.preferences.reasoningEffort = 'medium';
    await saveRootConfig(root, path);
    const text = await readFile(path, 'utf8'); const doc = parseDocument(text);
    expect(text).toContain('# handwritten configuration'); expect(text).toContain('# keep this');
    expect(doc.profiles.bot!.run).toEqual({ model: 'profile-model', effort: 'medium' });
    expect(doc.profiles.bot!.run).not.toHaveProperty('max_concurrent_runs');
    expect(doc.channels?.lark).toEqual({ show_tools: false, progress: 'detailed' });
    expect(doc.channels?.lark).not.toHaveProperty('profiles');
  });

  it('rejects stale saves and invalid patches without changing disk', async () => {
    const path = await file(); const root = (await loadRootConfig(path))!;
    const revision = (await inspectConfig(path, 'bot')).revision;
    await patchConfig(path, ['channels','web','show_tools'], false, revision);
    const current = await readFile(path, 'utf8');
    root.profiles.bot!.preferences.model = 'stale';
    await expect(saveRootConfig(root, path)).rejects.toThrow('改变');
    await expect(patchConfig(path, ['defaults','run','model'], 'stale', revision)).rejects.toThrow('改变');
    await expect(patchConfig(path, ['defaults','run','max_concurrent_runs'], 999)).rejects.toThrow();
    expect(await readFile(path, 'utf8')).toBe(current);
  });

  it('changes channel overrides without changing execution or another frontend', async () => {
    const path = await file();
    await patchConfig(path, ['channels','lark','profiles','bot','show_tools'], true);
    const root = (await loadRootConfig(path))!;
    expect(larkDisplay(root.profiles.bot!).show_tools).toBe(true);
    expect(larkDisplay(root.profiles.other!).show_tools).toBe(false);
    expect(root.profiles.bot!.channels?.web?.show_tools).toBe(true);
    expect(root.profiles.bot!.preferences.model).toBe('profile-model');
  });

  it('rebuilds execution for launch edits and keeps the old adapter when the new one is unavailable', async () => {
    const path = await file(); const root = (await loadRootConfig(path))!;
    const state = view(root.profiles.bot!);
    await patchConfig(path, ['agents','codex','launch','binaryPath'], '/new/codex');
    await patchConfig(path, ['channels','lark','progress'], 'off');
    const broken = { reconfigure: vi.fn(async () => { throw new Error('codex binary check failed'); }), updateProfile: vi.fn() };
    const failed = await reload(state, path, broken);
    expect(failed.failed).toEqual([{ component: 'execution', error: 'codex binary check failed', paths: ['codex.binaryPath'] }]);
    expect(failed.pending.map(change => change.label)).toEqual(['codex.binaryPath']);
    expect(state.profileConfig.codex?.binaryPath).toBe('codex');
    expect(larkDisplay(state.cfg).progress).toBe('off');
    expect(broken.updateProfile).toHaveBeenCalledWith(state.profileConfig);

    const working = { reconfigure: vi.fn(async (_profile: unknown) => {}), updateProfile: vi.fn() };
    const applied = await reload(state, path, working);
    expect(working.reconfigure.mock.calls[0]![0]).toMatchObject({ codex: { binaryPath: '/new/codex' } });
    expect(applied).toMatchObject({ applied: ['codex.binaryPath'], components: ['execution'], pending: [], failed: [] });
    expect(state.profileConfig.codex?.binaryPath).toBe('/new/codex');
  });

  it('lets a newly added profile inherit global execution and frontend settings', async () => {
    const path = await file(); const root = (await loadRootConfig(path))!;
    root.profiles.newbot = createDefaultProfileConfig({ agentKind: 'claude', accounts: root.profiles.other!.accounts });
    await saveRootConfig(root, path);
    expect(root.profiles.newbot.preferences.model).toBe('global-model');
    expect(root.profiles.newbot.channels?.lark?.show_tools).toBe(false);
    const doc = parseDocument(await readFile(path, 'utf8'));
    expect(doc.profiles.newbot!.run).toEqual({});
    expect(doc.channels?.lark.profiles?.newbot).toBeUndefined();
  });

  it('saves a short frontend form without pinning execution defaults or other channel fields', async () => {
    const path = await file(source.replace('max_concurrent_runs = 3\n', ''));
    const root = (await loadRootConfig(path))!;
    const state = { configPath: path, profile: 'bot', profileConfig: root.profiles.bot!, cfg: root.profiles.bot! };
    const change = await preparePreferencesChange(state, { configRevision: (await inspectConfig(path, 'bot')).revision, showToolCalls: true });
    await applyPreferencesChange(state, change, 'disk');
    const doc = parseDocument(await readFile(path, 'utf8'));
    expect(doc.profiles.bot!.run).toEqual({ model: 'profile-model' });
    expect(doc.channels?.lark.profiles.bot).toEqual({ show_tools: true });
    expect(doc.channels?.web).toEqual({ show_tools: true, show_reasoning: false });
    expect(doc.profiles.bot).not.toHaveProperty('larkCli');
  });

  it('restores parent settings even when a native override resolves to an omitted CLI parameter', async () => {
    const path = await file(editToml(source, ['profiles', 'bot', 'run', 'model'], { source: 'native' }));
    const root = (await loadRootConfig(path))!;
    const state = { configPath: path, profile: 'bot', profileConfig: root.profiles.bot!, cfg: root.profiles.bot! };
    await applyPreferencesChange(state, await preparePreferencesChange(state, { showToolCalls: true }), 'disk');
    expect(parseDocument(await readFile(path, 'utf8')).profiles.bot!.run.model).toEqual({ source: 'native' });
    const change = await preparePreferencesChange(state, { inheritSettings: ['model', 'showToolCalls'] });
    await applyPreferencesChange(state, change, 'disk');
    expect(state.cfg.preferences.model).toBe('global-model');
    expect(state.cfg.channels?.lark?.show_tools).toBe(false);
    expect(parseDocument(await readFile(path, 'utf8')).profiles.bot!.run).not.toHaveProperty('model');
  });

  it('round-trips Pi launch metadata through the generic TOML launch layer', () => {
    const text = `${source}
[profiles.pi]
agent = "pi"
[profiles.pi.accounts.app]
id = "cli_pi"
secret = { source = "env", id = "PI_SECRET" }
tenant = "feishu"
[profiles.pi.launch]
binaryPath = "/opt/bin/pi"
`;
    const root = documentToRoot(parseDocument(text));
    expect(root.profiles.pi?.pi?.binaryPath).toBe('/opt/bin/pi');
    const roundTrip = documentToRoot(parseDocument(formatDocument(rootToDocument(root))));
    expect(roundTrip.profiles.pi?.pi?.binaryPath).toBe('/opt/bin/pi');
  });

  it('rejects stale frontend forms before writing or changing runtime state', async () => {
    const path = await file(); const root = (await loadRootConfig(path))!;
    const state = { configPath: path, profile: 'bot', profileConfig: root.profiles.bot!, cfg: root.profiles.bot! };
    const revision = (await inspectConfig(path, 'bot')).revision;
    const change = await preparePreferencesChange(state, { configRevision: revision, showToolCalls: true });
    await patchConfig(path, ['defaults', 'run', 'idle_timeout_minutes'], 5);
    await expect(preparePreferencesChange(state, { configRevision: revision, showToolCalls: true })).rejects.toThrow('改变');
    await expect(applyPreferencesChange(state, change, 'disk')).rejects.toThrow('改变');
    expect(state.cfg.channels?.lark?.show_tools).toBe(false);
    expect(parseDocument(await readFile(path, 'utf8')).channels?.lark).not.toHaveProperty('profiles');
  });

  it('filters Web presentation without modifying the execution event state', () => {
    const state = { ...initialState, reasoning: { content: 'thinking', active: false },
      blocks: [{ kind: 'tool' as const, tool: { id: 'x', name: 'Read', input: {}, status: 'done' as const } }] };
    const displayed = filterWebState(state, { show_tools: false, show_reasoning: false });
    expect(displayed.blocks).toEqual([]); expect(displayed.reasoning.content).toBe('');
    expect(state.blocks).toHaveLength(1); expect(state.reasoning.content).toBe('thinking');
  });
});

describe('TOML text editing', () => {
  it('edits dotted and quoted keys, multiline values and inline tables', () => {
    let text = '# comment\n[a]\n"b.c" = """hello\nworld""" # trailing\nx = { y = 1, z = 2 }\n';
    text = editToml(text, ['a','b.c'], 'new');
    text = editToml(text, ['a','x','y'], 3);
    expect(parse(text)).toEqual({ a: { 'b.c': 'new', x: { y: 3, z: 2 } } });
    expect(text).toContain('# comment'); expect(text).toContain('# trailing');
  });
  it('parses quoted paths and rejects unsafe paths and parser snippets containing secrets', () => {
    expect(parseKeyPath('profiles."bot.one".run.model')).toEqual(['profiles', 'bot.one', 'run', 'model']);
    expect(() => parseKeyPath('__proto__.key')).toThrow('invalid');
    expect(() => editToml('secret = "sensitive-value"oops', ['secret'], 'replacement')).toThrow('TOML syntax error');
    try { editToml('secret = "sensitive-value"oops', ['secret'], 'replacement'); }
    catch (error) { expect(String(error)).not.toContain('sensitive-value'); }
  });
  it('replaces arrays instead of merging their members', () => {
    expect(parse(editToml('[access]\nusers = ["a", "b"]\n', ['access','users'], []))).toEqual({ access: { users: [] } });
  });
  it('is byte-preserving for no-op saves', () => {
    expect(editToml(source, ['defaults','run','model'], 'global-model')).toBe(source);
  });
  it('diffs nested null-prototype tables leaf by leaf', () => {
    const table = (value: Record<string, unknown>) => Object.assign(Object.create(null), value);
    expect(diffValues(
      table({ launch: table({ env: table({ A: '1' }) }) }),
      table({ launch: table({ env: table({ A: '2' }) }) }),
    )).toEqual([{ path: ['launch', 'env', 'A'], value: '2' }]);
  });
});
