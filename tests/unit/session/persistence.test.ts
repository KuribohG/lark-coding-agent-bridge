import { open } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';
import { SessionCatalog } from '../../../src/session/catalog';
import { SessionStore } from '../../../src/session/store';
import { createTmpProfile } from '../../helpers/tmp-profile';

vi.mock('node:fs/promises', async importOriginal => {
  const fs = await importOriginal<typeof import('node:fs/promises')>();
  return { ...fs, open: vi.fn(fs.open) };
});

const cleanup: Array<() => Promise<void>> = [];
afterEach(async () => {
  vi.useRealTimers();
  vi.clearAllMocks();
  await Promise.all(cleanup.splice(0).map(close => close()));
});

const identity = { scopeId: 'chat', agentId: 'codex' as const, cwdRealpath: '/repo', policyFingerprint: 'fp' };
async function fixture(kind: 'legacy' | 'catalog') {
  const tmp = await createTmpProfile('session-persistence-');
  cleanup.push(tmp.cleanup);
  const file = join(tmp.profile, 'sessions.json');
  const sessions = new SessionStore(file);
  const catalog = new SessionCatalog(file);
  const legacy = kind === 'legacy';
  return {
    store: legacy ? sessions : catalog,
    set: (id: string) => legacy
      ? sessions.set(identity.scopeId, id, identity.cwdRealpath)
      : catalog.upsertActive({ ...identity, threadId: id }),
    async reload() {
      if (legacy) {
        const restarted = new SessionStore(file);
        await restarted.load();
        return restarted.resumeFor(identity.scopeId, identity.cwdRealpath);
      }
      const restarted = new SessionCatalog(file);
      await restarted.load();
      return restarted.activeFor(identity)?.threadId;
    },
  };
}

it.each(['legacy', 'catalog'] as const)('reports %s write failure and retries without another mutation', async kind => {
  const h = await fixture(kind);
  h.set('previous');
  await h.store.flush();
  const enospc = Object.assign(new Error('no space'), { code: 'ENOSPC' });
  vi.mocked(open).mockRejectedValueOnce(enospc);
  h.set('selected');
  await expect(h.store.flush()).rejects.toBe(enospc);
  expect(await h.reload()).toBe('previous');
  await h.store.flush();
  expect(await h.reload()).toBe('selected');
});

it.each(['legacy', 'catalog'] as const)('keeps a background %s write failure visible to flush', async kind => {
  const h = await fixture(kind);
  const eio = Object.assign(new Error('write failed'), { code: 'EIO' });
  vi.mocked(open).mockRejectedValueOnce(eio);
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
  h.set('first');
  await vi.advanceTimersByTimeAsync(200);
  vi.useRealTimers();
  await vi.waitFor(() => expect(open).toHaveBeenCalled());
  await expect(h.store.flush()).rejects.toBe(eio);
  h.set('second');
  await h.store.flush();
  expect(await h.reload()).toBe('second');
});

it.each(['legacy', 'catalog'] as const)('reports %s directory I/O failure after the rename', async kind => {
  const h = await fixture(kind);
  const fs = await vi.importActual<typeof import('node:fs/promises')>('node:fs/promises');
  const eio = Object.assign(new Error('directory I/O failure'), { code: 'EIO' });
  vi.mocked(open).mockImplementationOnce(fs.open).mockRejectedValueOnce(eio);
  h.set('selected');
  await expect(h.store.flush()).rejects.toBe(eio);
  await h.store.flush();
  expect(await h.reload()).toBe('selected');
});

it('still supports filesystems without directory sync', async () => {
  const h = await fixture('catalog');
  const fs = await vi.importActual<typeof import('node:fs/promises')>('node:fs/promises');
  const unsupported = Object.assign(new Error('not supported'), { code: 'ENOTSUP' });
  vi.mocked(open).mockImplementationOnce(fs.open).mockRejectedValueOnce(unsupported);
  h.set('selected');
  await h.store.flush();
  expect(await h.reload()).toBe('selected');
});
