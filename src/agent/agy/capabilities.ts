import type { AgentExecutionCapabilities } from '../types';
import type { AgyTransport } from './config';

const AGY_EXECUTION_CAPABILITIES: AgentExecutionCapabilities = Object.freeze({
  finalAnswer: 'separate-event',
  input: 'unsupported',
});

/**
 * ACP mode keeps one `agy acp` JSON-RPC process per run and steers the active
 * turn when a follow-up `session/prompt` arrives while a turn is running.
 */
const AGY_ACP_EXECUTION_CAPABILITIES: AgentExecutionCapabilities = Object.freeze({
  finalAnswer: 'separate-event',
  input: 'active-turn',
});

export function agyExecutionCapabilities(transport?: AgyTransport): AgentExecutionCapabilities {
  return transport === 'stream-json' ? AGY_EXECUTION_CAPABILITIES : AGY_ACP_EXECUTION_CAPABILITIES;
}
