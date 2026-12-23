import type { AgentRun } from '../agent/types';
import { sendRunInput, supportsRunInput } from '../agent/execution';
import type { ActiveRuns } from './active-runs';

export type FollowupResult = 'accepted' | 'queued' | 'cancelled' | 'unknown';

export type FollowupRecorder = (send: () => Promise<FollowupResult>) => Promise<FollowupResult>;

export class FollowupPersistenceError extends Error {
  constructor(readonly accepted: boolean, cause?: unknown) {
    super(accepted
      ? '任务已接收这条输入，但恢复记录未能保存，重启后可能丢失。请先核对任务进度，避免重复发送。'
      : '恢复记录未能保存，这条输入尚未发送，请重试。', { cause });
  }
}

/** Prepared supplement: its prompt, plus images a transport can attach natively. */
export interface FollowupContent {
  text: string;
  images?: readonly string[];
}

/** Serialize input preparation and delivery without blocking /stop. */
export class FollowupRouter {
  private readonly tails = new WeakMap<AgentRun, Promise<unknown>>();

  deliver(input: {
    scope: string;
    messageId: string;
    activeRuns: ActiveRuns;
    /** Input the bridge wrote itself: it is not one of the conversation's messages, and is not recorded as one. */
    internal?: boolean;
    record?: FollowupRecorder;
    prepare(): Promise<string | FollowupContent>;
  }): Promise<FollowupResult> {
    const { scope, activeRuns } = input;
    const handle = activeRuns.get(scope);
    if (!handle || !supportsRunInput(handle.run) || handle.interrupted) return Promise.resolve('queued');
    const generation = activeRuns.generation(scope);
    const cancelled = () => generation !== activeRuns.generation(scope) || handle.interrupted;
    const result = (this.tails.get(handle.run) ?? Promise.resolve()).then(async (): Promise<FollowupResult> => {
      if (cancelled()) return 'cancelled';
      let prepared: FollowupContent;
      try {
        const raw = await input.prepare();
        prepared = typeof raw === 'string' ? { text: raw } : raw;
      } catch { return cancelled() ? 'cancelled' : 'queued'; }
      if (cancelled()) return 'cancelled';
      if (activeRuns.get(scope) !== handle) return 'queued';
      const send = async (): Promise<FollowupResult> => {
        // Staging the input can itself race with stop or the next turn.
        if (cancelled()) return 'cancelled';
        if (activeRuns.get(scope) !== handle) return 'queued';
        const result = await sendRunInput(handle.run, {
          text: prepared.text,
          messageId: input.messageId,
          ...(prepared.images && prepared.images.length > 0 ? { images: prepared.images } : {}),
        });
        if (result.status === 'accepted' && !input.internal) activeRuns.recordInput(handle, input.messageId);
        if (result.status === 'unknown' && !input.internal) activeRuns.recordUnconfirmedInput(handle, input.messageId);
        // Once sent, a stop cannot turn possible delivery into permission to retry.
        if (result.status === 'accepted' || result.status === 'unknown') return result.status;
        return cancelled() ? 'cancelled' : 'queued';
      };
      const delivery = await (input.record ? input.record(send) : send());
      return delivery === 'queued' && cancelled() ? 'cancelled' : delivery;
    });
    // A failed write belongs to this input only.
    this.tails.set(handle.run, result.catch(() => {}));
    return result;
  }
}
