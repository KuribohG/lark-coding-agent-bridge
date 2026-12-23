import { log } from '../core/logger';

/** Each write replaces a whole session file. A later write can retry all prior changes. */
export class SessionWriter {
  private saving: Promise<void> = Promise.resolve();
  private timer?: NodeJS.Timeout;
  private dirty = false;

  constructor(
    private readonly component: string,
    private readonly write: () => Promise<void>,
    private readonly delayMs = 0,
  ) {}

  schedule(): void {
    this.dirty = true;
    if (!this.delayMs) return this.enqueue();
    if (this.timer) return;
    this.timer = setTimeout(() => { this.timer = undefined; this.enqueue(); }, this.delayMs);
    this.timer.unref();
  }

  async flush(): Promise<void> {
    if (this.timer) { clearTimeout(this.timer); this.timer = undefined; }
    this.enqueue();
    const pending = this.saving;
    try {
      await pending;
    } catch (error) {
      // Report even a completed background failure once, then allow a flush-only retry.
      if (pending === this.saving) this.dirty = true;
      throw error;
    }
  }

  private enqueue(): void {
    if (!this.dirty) return;
    this.dirty = false;
    this.saving = this.saving.catch(() => {}).then(this.write);
    // Observe failures even when the caller only scheduled a background write.
    void this.saving.catch(error => log.fail(this.component, error, { step: 'persist' }));
  }
}

export const SESSION_SAVE_FAILED = '会话状态保存失败，请检查存储后重试。';

interface Flushable {
  flush(): Promise<void>;
}

export async function flushSessionState(input: {
  sessions: Flushable;
  sessionCatalog?: Flushable;
  workspaces?: Flushable;
}): Promise<void> {
  const results = await Promise.allSettled([input.sessions.flush(), input.sessionCatalog?.flush(), input.workspaces?.flush()]);
  for (const result of results) {
    if (result.status === 'rejected') throw new Error(SESSION_SAVE_FAILED, { cause: result.reason });
  }
}
