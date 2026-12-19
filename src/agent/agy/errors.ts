import { classifyAgentFailure } from '../execution';
import type { AgentFailureKind } from '../types';

const ACP_EXECUTOR_ERROR_RE = /^\s*⚠\uFE0F?\s*agent executor error:\s*(.+)$/s;

/**
 * Matches standalone gRPC/API status banners that `agy acp` emits inside
 * `agent_message_chunk` (for example
 * `⚠ FAILED_PRECONDITION (code 400): User location is not supported for the API use.`
 * or `⚠ UNAVAILABLE (code 503): The service is currently unavailable.`).
 */
const ACP_STATUS_BANNER_RE =
  /^\s*⚠\uFE0F?\s*((?:CANCELLED|UNKNOWN|INVALID_ARGUMENT|DEADLINE_EXCEEDED|NOT_FOUND|ALREADY_EXISTS|PERMISSION_DENIED|RESOURCE_EXHAUSTED|FAILED_PRECONDITION|ABORTED|OUT_OF_RANGE|UNIMPLEMENTED|INTERNAL|UNAVAILABLE|DATA_LOSS|UNAUTHENTICATED)\s*\(code\s+\d+\):\s*.+)$/s;

const AGY_TRANSIENT_LOCATION_RE =
  /user location is not supported|location is not supported for the api|\bLOCATION_NOT_ELIGIBLE\b/i;

const AGY_CLIENT_ERROR_RE =
  /\b(?:Error|HTTP(?:\/[\d.]+)?)\s+4(?:0[024-79]|1\d|2[0-8])\b|\(code\s+4(?:0[024-79]|1\d|2[0-8])\)|\bStatus:\s*(?:INVALID_ARGUMENT|NOT_FOUND|FAILED_PRECONDITION|OUT_OF_RANGE|UNIMPLEMENTED|ALREADY_EXISTS)\b|\b(?:INVALID_ARGUMENT|NOT_FOUND|FAILED_PRECONDITION|OUT_OF_RANGE|UNIMPLEMENTED|ALREADY_EXISTS)\s*\(code\s+\d+\)/i;

/**
 * Extracts a fatal Antigravity ACP error banner emitted in `agent_message_chunk`.
 * Returns the error detail string, or `undefined` for ordinary assistant text.
 */
export function extractAcpErrorBanner(delta: string): string | undefined {
  const executor = ACP_EXECUTOR_ERROR_RE.exec(delta);
  if (executor?.[1]?.trim()) return executor[1].trim();
  const status = ACP_STATUS_BANNER_RE.exec(delta);
  if (status?.[1]?.trim()) return status[1].trim();
  return undefined;
}

/**
 * Classifies Antigravity CLI errors (ACP banners, JSON-RPC errors, and
 * stream-json failures) into bridge retry categories.
 */
export function classifyAgyFailure(message: string, code?: unknown): AgentFailureKind {
  if (/delivery is unknown/i.test(message)) return 'delivery_unknown';
  if (
    code === -32000
    || /sign in|log ?in|not authenticated|authentication required|not logged into Antigravity|\bUNAUTHENTICATED\b/i.test(message)
  ) {
    return 'authentication';
  }
  // Proxy pools with dynamic egress IPs occasionally hit a geo-flagged IP and
  // receive HTTP 400 FAILED_PRECONDITION / 403 LOCATION_NOT_ELIGIBLE; retrying
  // in a fresh `agy` process opens a new connection and recovers, while genuine
  // region blocks still fail after the bounded transient retry limit.
  if (AGY_TRANSIENT_LOCATION_RE.test(message)) {
    return 'transient';
  }
  const base = classifyAgentFailure(message);
  if (base !== 'runtime') return base;
  if (/\bError\s+429\b|\bStatus:\s*RESOURCE_EXHAUSTED\b|\bRESOURCE_EXHAUSTED\s*\(code\s+\d+\)/i.test(message)) {
    return 'rate_limit';
  }
  if (
    /\bError\s+(?:408|500|502|503|504|529)\b/i.test(message)
    || /\(code\s+(?:408|500|502|503|504|529)\)/i.test(message)
    || /\bStatus:\s*(?:INTERNAL|UNAVAILABLE|DEADLINE_EXCEEDED)\b/i.test(message)
    || /\b(?:INTERNAL|UNAVAILABLE|DEADLINE_EXCEEDED)\s*\(code\s+\d+\)/.test(message)
    || /\btransport error\s*\((?:Unavailable|DeadlineExceeded|Internal)\b/i.test(message)
    || /\b(?:ECONNREFUSED|socket hang up|connection reset by peer|unexpected EOF|TLS handshake timeout|i\/o timeout|context deadline exceeded|http2: client connection lost)\b/i.test(message)
    || (!AGY_CLIENT_ERROR_RE.test(message) && /upstream returned an error response/i.test(message))
  ) {
    return 'transient';
  }
  return 'runtime';
}
