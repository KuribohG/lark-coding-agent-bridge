import type { AgentFailureKind } from '../types';
import { classifyAgyFailure } from './errors';

export type ObjectValue = Record<string, unknown>;

export const object = (value: unknown): ObjectValue => (
  value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as ObjectValue
    : {}
);

export const text = (value: unknown): string => (typeof value === 'string' ? value : '');

export const nonNegativeNumber = (value: unknown): number | undefined => (
  typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : undefined
);

export class AgyAcpRpcError extends Error {
  readonly method: string;
  readonly code: unknown;
  readonly data: unknown;
  readonly failureKind: AgentFailureKind;

  constructor(message: string, input: {
    method: string;
    code?: unknown;
    data?: unknown;
    failureKind?: AgentFailureKind;
  }) {
    super(message);
    this.name = 'AgyAcpRpcError';
    this.method = input.method;
    this.code = input.code;
    this.data = input.data;
    this.failureKind = input.failureKind ?? classifyAgyFailure(message, input.code);
  }
}

interface PendingRequest {
  resolve(value: ObjectValue): void;
  reject(error: Error): void;
  timer?: NodeJS.Timeout;
  method: string;
}

/** JSON-RPC 2.0 client over `agy acp`'s newline-delimited stdio stream. */
export class AgyAcpRpc {
  private nextId = 0;
  private readonly pending = new Map<unknown, PendingRequest>();

  constructor(
    private readonly writeLine: (line: string) => boolean | void,
    private readonly isClosed: () => boolean,
  ) {}

  write(message: unknown): boolean {
    if (this.isClosed()) return false;
    try {
      return this.writeLine(`${JSON.stringify(message)}\n`) !== false;
    } catch {
      return false;
    }
  }

  notify(method: string, params?: unknown): boolean {
    return this.write({
      jsonrpc: '2.0',
      method,
      ...(params !== undefined ? { params } : {}),
    });
  }

  respond(id: unknown, result: unknown): boolean {
    return this.write({ jsonrpc: '2.0', id, result });
  }

  respondError(id: unknown, code: number, message: string): boolean {
    return this.write({ jsonrpc: '2.0', id, error: { code, message } });
  }

  /**
   * Sends a JSON-RPC request and returns both the assigned numeric ID and its
   * response promise synchronously so callers can register in-flight tracking
   * before yielding to the event loop. `timeoutMs <= 0` disables the timeout.
   */
  sendRequest(
    method: string,
    params: unknown,
    timeoutMs = 30_000,
  ): { id: number; promise: Promise<ObjectValue> } {
    if (this.isClosed()) {
      const promise = Promise.reject(new Error('agy acp connection closed'));
      void promise.catch(() => {});
      return { id: -1, promise };
    }
    const id = ++this.nextId;
    const promise = new Promise<ObjectValue>((resolve, reject) => {
      let timer: NodeJS.Timeout | undefined;
      if (timeoutMs > 0) {
        timer = setTimeout(() => {
          this.pending.delete(id);
          reject(new Error(`agy acp ${method} acknowledgement timed out; delivery is unknown`));
        }, timeoutMs);
        timer.unref?.();
      }
      this.pending.set(id, { resolve, reject, timer, method });
      if (!this.write({ jsonrpc: '2.0', id, method, params })) {
        this.pending.delete(id);
        if (timer) clearTimeout(timer);
        reject(new Error('agy acp connection closed'));
      }
    });
    return { id, promise };
  }

  request(method: string, params: unknown, timeoutMs = 30_000): Promise<ObjectValue> {
    return this.sendRequest(method, params, timeoutMs).promise;
  }

  handleResponse(id: unknown, message: ObjectValue): void {
    const entry = this.pending.get(id);
    if (!entry) return;
    this.pending.delete(id);
    if (entry.timer) clearTimeout(entry.timer);
    if (message.error) {
      const rpcError = object(message.error);
      const baseMessage = text(rpcError.message) || `agy acp rejected ${entry.method}`;
      const detail = extractRpcErrorDetail(rpcError.data);
      const fullMessage = detail && !baseMessage.includes(detail)
        ? `${baseMessage}: ${detail}`
        : baseMessage;
      entry.reject(new AgyAcpRpcError(
        fullMessage,
        { method: entry.method, code: rpcError.code, data: rpcError.data },
      ));
      return;
    }
    entry.resolve(object(message.result));
  }

  /** Registers a request sent by an earlier bridge process so its replayed response is consumed. */
  restorePending(
    id: number,
    method: string,
    resolve: (result: ObjectValue) => void,
    reject: (error: Error) => void = () => {},
  ): void {
    this.nextId = Math.max(this.nextId, id);
    this.pending.set(id, { method, resolve, reject });
  }

  failPending(error: Error): void {
    for (const entry of this.pending.values()) {
      if (entry.timer) clearTimeout(entry.timer);
      entry.reject(error);
    }
    this.pending.clear();
  }
}

function extractRpcErrorDetail(data: unknown): string {
  if (typeof data === 'string') return data.trim();
  const record = object(data);
  return (
    text(record.details)
    || text(record.detail)
    || text(record.message)
    || text(record.error)
    || text(object(record.error).message)
  ).trim();
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
