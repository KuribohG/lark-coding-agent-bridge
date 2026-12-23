import { UnconfirmedCardDelivery } from '../card/delivery';
import type { AgentKind } from '../config/profile-schema';
import type { AgentAdapter } from '../agent/types';
import type { CommandContext } from './types';
import { validateModelId } from '../agent/models';
import {
  availableEfforts,
  parseEffort,
  REASONING_EFFORTS,
  resolveModelSettings,
  type ModelSettings,
  type ResolvedModelSettings,
} from '../agent/model-settings';
import {
  modelEnvironment,
  modelProviderOptions,
  resolveRunModelSettings,
  scopePreferences,
} from '../runtime/model-settings';
import { modelFormCard, modelSettingsSummary } from '../card/model-card';
import {
  AUTO_MODEL_PROVIDER,
  NATIVE_MODEL_PROVIDER,
  type ModelProviderOption,
} from '../model-provider/provider';
import { modelServiceName } from '../model-service/config';

export function modelScopeLabel(ctx: CommandContext): string {
  return ctx.chatMode === 'topic' ? '当前话题' : ctx.chatMode === 'p2p' ? '当前私聊' : '当前群聊';
}

function replyOptions(ctx: CommandContext) {
  return { replyTo: ctx.msg.messageId, ...(ctx.chatMode === 'topic' && ctx.msg.threadId ? { replyInThread: true as const } : {}) };
}

const MODEL_USAGE =
  '用法：/model <模型名|default> [强度] [任务]；/effort <强度|default>；全局默认请用 /config run。';

interface ModelCommandArguments {
  model: string;
  effort?: string;
  /** Text after the model and effort, submitted as a normal run. */
  prompt?: string;
}

/**
 * Parse `/model <model> [effort] [prompt...]`. The prompt keeps its original
 * whitespace; only the first one or two tokens are interpreted.
 */
function parseModelCommandArguments(args: string, agentKind: AgentKind, usage = MODEL_USAGE): ModelCommandArguments {
  const trimmed = args.trim();
  const first = /^\S+/.exec(trimmed);
  if (!first) throw new Error(usage);
  const rest = trimmed.slice(first[0].length).trimStart();
  if (!rest) return { model: first[0] };

  const second = /^\S+/.exec(rest)!;
  const effort = second[0];
  if (effort !== 'default' && !(REASONING_EFFORTS as readonly string[]).includes(effort)) {
    return { model: first[0], prompt: rest };
  }
  if (effort !== 'default' && !availableEfforts(agentKind).includes(effort)) {
    throw new Error(usage);
  }
  const prompt = rest.slice(effort.length).trimStart();
  return { model: first[0], effort, ...(prompt ? { prompt } : {}) };
}

/** A refused change whose message already says that nothing was saved. */
class ModelChangeRejected extends Error {}

async function modelInputs(ctx: CommandContext, agentKind: AgentKind, agent: AgentAdapter, includeCatalog: boolean) {
  const [store, environment, providers] = await Promise.all([
    scopePreferences(ctx.controls),
    modelEnvironment(ctx.controls, agentKind, includeCatalog),
    modelProviderOptions(ctx.controls, agentKind),
  ]);
  return { store, environment, providers, overrides: store.get(agentKind, ctx.scope), activeProvider: await agent.modelProviderState?.() };
}

/** The bot-wide model and effort belong to the bot's default engine only. */
function profileDefaults(ctx: CommandContext, agentKind: AgentKind) {
  const preferences = ctx.controls.profileConfig.preferences;
  return agentKind === ctx.controls.profileConfig.agentKind
    ? preferences
    : { ...preferences, model: undefined, modelProvider: undefined, reasoningEffort: undefined };
}

/**
 * Store the provider separately from the model: a `service/model` selection is
 * split before saving, so later model changes never imply a provider switch.
 */
function normalizeProviderPatch(
  providers: readonly ModelProviderOption[],
  patch: ModelSettings,
): ModelSettings {
  const requested = patch.provider === AUTO_MODEL_PROVIDER ? undefined : patch.provider;
  if (patch.model && patch.model !== 'default') {
    const option = providers.find(candidate => patch.model!.startsWith(`${candidate.id}/`));
    if (option) {
      if (requested && requested !== option.id) {
        throw new Error(`模型 ${patch.model} 属于 provider「${option.id}」，与所选的「${requested}」不一致`);
      }
      return { ...patch, provider: option.id, model: patch.model.slice(option.id.length + 1) };
    }
  }
  return requested ? { ...patch, provider: requested } : patch;
}

/** Validate a patch against the engine's models and save it for the scope. */
async function saveModelPatch(
  ctx: CommandContext,
  agentKind: AgentKind,
  inputs: Awaited<ReturnType<typeof modelInputs>>,
  patch: ModelSettings,
): Promise<ResolvedModelSettings> {
  const { store, environment, providers, overrides, activeProvider } = inputs;
  const normalized = normalizeProviderPatch(providers, patch);
  if (normalized.provider && normalized.provider !== NATIVE_MODEL_PROVIDER) modelServiceName(normalized.provider);
  const next = resolveModelSettings(
    profileDefaults(ctx, agentKind),
    { ...overrides, ...normalized },
    environment,
  );
  if (patch.reasoningEffort && next.reasoningEffort !== patch.reasoningEffort) throw new Error(next.notice);
  const requestedProvider = next.provider && next.provider !== NATIVE_MODEL_PROVIDER
    ? providers.find(provider => provider.id === next.provider)
    : undefined;
  if (activeProvider?.fixedUntilRestart && requestedProvider && requestedProvider.id !== activeProvider.id) {
    throw new ModelChangeRejected(`Provider 未切换，设置未保存。当前继续使用 ${activeProvider.displayName}；请修改 bridge 的 launch.provider 配置并重启后使用 ${requestedProvider.label}。普通消息仍可继续发送。`);
  }
  await store.update(agentKind, ctx.scope, normalized);
  return next;
}

/**
 * Save `<model|default> [effort] [prompt]` as the scope's settings for one
 * engine, which need not be the scope's current one. Throws when nothing was
 * saved.
 */
export async function saveScopeModelArguments(
  ctx: CommandContext,
  target: { agentKind: AgentKind; agent: AgentAdapter },
  args: string,
  usage?: string,
): Promise<{ settings: ResolvedModelSettings; prompt?: string }> {
  const parsed = parseModelCommandArguments(args, target.agentKind, usage);
  const patch: ModelSettings = {
    model: parsed.model === 'default' ? undefined : validateModelId(parsed.model),
    ...(parsed.model === 'default' ? { provider: undefined } : {}),
    reasoningEffort: parseEffort(parsed.effort, target.agentKind),
  };
  const settings = await saveModelPatch(ctx, target.agentKind, await modelInputs(ctx, target.agentKind, target.agent, false), patch);
  return { settings, ...(parsed.prompt ? { prompt: parsed.prompt } : {}) };
}

export async function handleModelCommand(field: 'model' | 'reasoningEffort', args: string, ctx: CommandContext): Promise<void> {
  const reply = (markdown: string) => ctx.channel.send(ctx.msg.chatId, { markdown }, replyOptions(ctx));
  let saved = false;
  try {
    const agentKind = ctx.agentKind;
    const inputs = await modelInputs(ctx, agentKind, ctx.agent, !args.trim());
    const { overrides, environment, providers, activeProvider } = inputs;
    if (!args.trim()) {
      const resolved = resolveModelSettings(profileDefaults(ctx, agentKind), overrides, environment);
      await ctx.channel.sendCard(ctx.msg.chatId, modelFormCard({
        agentKind, scope: ctx.scope, scopeLabel: modelScopeLabel(ctx), overrides, resolved, environment, providers, activeProvider,
      }), replyOptions(ctx));
      return;
    }
    const patch: ModelSettings = {};
    let followUpPrompt: string | undefined;
    if (args === 'submit' && ctx.fromCardAction) {
      const form = ctx.formValue ?? {};
      const picked = form.model_pick;
      const model = picked === '__provider_default__'
        ? undefined
        : picked && picked !== '__manual__'
          ? String(picked)
          : String(form.model ?? '').trim() || undefined;
      const providerPick = String(form.provider_pick ?? AUTO_MODEL_PROVIDER);
      patch.provider = providerPick === AUTO_MODEL_PROVIDER ? undefined : modelServiceName(providerPick);
      patch.model = model && model !== 'default' ? validateModelId(model) : undefined;
      patch.reasoningEffort = parseEffort(form.reasoning_effort, agentKind);
    } else if (field === 'model') {
      const parsed = parseModelCommandArguments(args, agentKind);
      patch.model = parsed.model === 'default' ? undefined : validateModelId(parsed.model);
      if (parsed.model === 'default') patch.provider = undefined;
      patch.reasoningEffort = parseEffort(parsed.effort, agentKind);
      followUpPrompt = parsed.prompt;
    } else {
      const match = /^(\S+)$/.exec(args.trim());
      if (!match) throw new Error('用法：/effort <强度|default>；全局默认请用 /config run。');
      patch.reasoningEffort = parseEffort(match[1], agentKind);
    }
    const next = await saveModelPatch(ctx, agentKind, inputs, patch);
    saved = true;
    if (followUpPrompt) {
      ctx.followUpPrompt = followUpPrompt;
      await reply(`已保存到${modelScopeLabel(ctx)}，开始执行。\n${modelSettingsSummary(next)}`);
      return;
    }
    await reply(`已保存到${modelScopeLabel(ctx)}。\n${modelSettingsSummary(next)}\n下一轮新任务生效，当前任务继续原设置。全局默认请用 /config run。`);
  } catch (err) {
    if (err instanceof UnconfirmedCardDelivery) throw err;
    if (err instanceof ModelChangeRejected) await reply(err.message);
    else await reply(`${saved ? '设置已保存，但发送回执失败' : '设置未保存'}：${err instanceof Error ? err.message : String(err)}`);
  }
}

export async function modelStatus(ctx: CommandContext): Promise<string> {
  const agentKind = ctx.agentKind;
  const next = await resolveRunModelSettings(ctx.controls, ctx.scope, undefined, agentKind);
  const active = ctx.activeRuns.get(ctx.scope)?.modelSettings;
  const provider = await ctx.agent.modelProviderState?.();
  return (provider ? `当前 Provider：\`${provider.displayName}\`（启动时固定）\n` : '') + `**下一轮 · ${modelScopeLabel(ctx)}**\n${modelSettingsSummary(next)}` +
    (active ? `\n**当前任务**：\`${active.model ?? 'CLI 默认'}\` / \`${active.reasoningEffort ?? 'CLI 默认'}\`` : '');
}
