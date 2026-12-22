import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { createWorkcellProvider } from '../../../src/agent/pi-sdk/workcell-provider';

describe('external workcell provider', () => {
  it('rejects a spawn error without leaving an unhandled ChildProcess error event', async () => {
    const provider = createWorkcellProvider(join(
      tmpdir(),
      `missing-lark-workcell-provider-${process.pid}-${Date.now()}`,
    ));
    try {
      await expect(provider.request('create', {}, 2000)).rejects.toThrow(/ENOENT/);
      expect(provider.isClosed).toBe(true);
    } finally {
      if (!provider.isClosed) await provider.close();
    }
  });
});
