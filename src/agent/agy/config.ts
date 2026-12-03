import {
  normalizeAuthMode,
  normalizeExecutableLaunch,
  type AgentAuthMode,
  type ExecutableLaunchConfig,
} from '../launch-options';

export type AgyTransport = 'stream-json' | 'acp';

export interface AgyConfig extends ExecutableLaunchConfig {
  /**
   * How runs reach Antigravity CLI. `acp` (default) runs `agy acp` (JSON-RPC
   * 2.0 on stdio), supporting mid-turn steering, native image blocks,
   * conversation forks, and protocol-level cancellation. `stream-json` runs
   * one headless turn per stdin message and supports customModelsConfig aliases.
   */
  transport?: AgyTransport;
  authMode?: AgentAuthMode;
  apiKey?: string;
  baseUrl?: string;
  model?: string;
  contextWindow?: number;
  context1m?: boolean;
  additionalDirs?: string[];
}

export function normalizeAgy(input: AgyConfig): AgyConfig {
  if (input.transport !== undefined && input.transport !== 'stream-json' && input.transport !== 'acp') {
    throw new Error('agy.transport must be stream-json or acp');
  }
  const additionalDirs = Array.isArray(input.additionalDirs)
    ? input.additionalDirs.filter((d): d is string => typeof d === 'string' && d.trim().length > 0)
    : undefined;
  return {
    ...normalizeExecutableLaunch(input, 'agy'),
    ...(input.transport ? { transport: input.transport } : {}),
    ...(input.authMode !== undefined ? { authMode: normalizeAuthMode(input.authMode, 'agy.authMode') } : {}),
    ...(typeof input.apiKey === 'string' && input.apiKey ? { apiKey: input.apiKey } : {}),
    ...(typeof input.baseUrl === 'string' && input.baseUrl ? { baseUrl: input.baseUrl } : {}),
    ...(typeof input.model === 'string' && input.model ? { model: input.model } : {}),
    ...(typeof input.contextWindow === 'number' ? { contextWindow: input.contextWindow } : {}),
    ...(typeof input.context1m === 'boolean' ? { context1m: input.context1m } : {}),
    ...(additionalDirs?.length ? { additionalDirs } : {}),
  };
}
