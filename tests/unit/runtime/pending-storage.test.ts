import { readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import * as atomic from '../../../src/platform/atomic-write';
import { PendingQueue } from '../../../src/runtime/pending-queue';
import { createTmpProfile, type TmpProfile } from '../../helpers/tmp-profile';

vi.mock('node:fs/promises', async original => {
  const fs = await original<typeof import('node:fs/promises')>();
  return { ...fs, readFile: vi.fn(fs.readFile) };
});

let tmp: TmpProfile;
let path: string;
let queue: PendingQueue;
const input = (messageId: string) => ({ messageId, content: messageId });
const flushed: string[] = [];

beforeEach(async () => {
  tmp = await createTmpProfile('queue-storage-');
  path = join(tmp.profile, 'pending.json');
  queue = new PendingQueue(0, (_, batch) => { flushed.push(...batch.map(message => message.messageId)); }, path);
});
afterEach(async () => {
  queue.detach();
  vi.restoreAllMocks();
  flushed.length = 0;
  await tmp.cleanup();
});

it('keeps unread data intact and merges new input only after a successful read', async () => {
  const saved = JSON.stringify([{ scope: 's', queuedAt: 1, messages: [input('m')] }]);
  await writeFile(path, saved);
  const error = Object.assign(new Error('read error'), { code: 'EIO' });
  vi.mocked(readFile).mockRejectedValueOnce(error);
  const loadError = await queue.load().catch(err => err);
  queue.push('s', input('n'));
  queue.resume();
  const saveError = await queue.flushPersistence().catch(err => err);
  expect(await readFile(path, 'utf8')).toBe(saved);
  expect(loadError).toBe(error);
  expect(saveError).toBe(error);
  expect(flushed).toEqual([]);

  await queue.reload();
  expect(JSON.parse(await readFile(path, 'utf8'))).toEqual([
    { scope: 's', queuedAt: 1, messages: [input('m'), input('n')] },
  ]);
  queue.resume();
  await vi.waitFor(() => expect(flushed).toEqual(['m', 'n']));
  await queue.flushPersistence();
  expect(JSON.parse(await readFile(path, 'utf8'))).toEqual([]);
});

it('cannot resume or overwrite a held queue after reload fails', async () => {
  queue.suspend();
  queue.holdPersistence();
  await queue.load();
  queue.push('s', input('new'));
  await writeFile(path, '{');
  await expect(queue.reload()).rejects.toThrow(SyntaxError);
  queue.resume();
  await expect(queue.flushPersistence()).rejects.toThrow(SyntaxError);
  expect(await readFile(path, 'utf8')).toBe('{');
  expect(flushed).toEqual([]);
});

it('retries a failed atomic write even if no other input arrived', async () => {
  queue.suspend();
  queue.push('s', input('m'));
  const error = Object.assign(new Error('disk full'), { code: 'ENOSPC' });
  vi.spyOn(atomic, 'writeFileAtomic').mockRejectedValueOnce(error);
  await expect(queue.flushPersistence()).rejects.toBe(error);
  await queue.flushPersistence();
  expect(JSON.parse(await readFile(path, 'utf8'))[0].messages).toEqual([input('m')]);
});

it('keeps both sides of a capacity-sized takeover across another restart', async () => {
  queue.suspend();
  const original = Array.from({ length: 100 }, (_, i) => input(String(i)));
  for (const message of original) queue.push('s', message);
  await queue.flushPersistence();
  const next = new PendingQueue(0, () => {}, path);
  next.suspend();
  next.holdPersistence();
  next.push('s', input('next'));
  queue.detach();
  await next.reload();
  const restored = new PendingQueue(0, () => {}, path);
  await restored.load();
  expect(restored.push('s', input('overflow'))).toBeUndefined();
  expect(restored.cancel('s')).toEqual([...original, input('next')]);
  restored.detach();
});

it('drains in-flight and coalesced old writes before yielding the file', async () => {
  queue.suspend();
  const write = atomic.writeFileAtomic;
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  const save = vi.spyOn(atomic, 'writeFileAtomic').mockImplementationOnce(async (...args) => {
    await gate;
    await write(...args);
  });
  queue.push('s', input('old'));
  const first = queue.flushPersistence();
  await vi.waitFor(() => expect(save).toHaveBeenCalled());
  queue.push('s', input('last'));
  const next = new PendingQueue(0, () => {}, path);
  next.suspend();
  next.holdPersistence();
  next.push('s', input('next'));
  const handoff = (async () => {
    await queue.retire();
    await next.reload();
  })();
  try {
    await new Promise(resolve => setImmediate(resolve));
    expect(queue.push('s', input('too-late'))).toBeUndefined();
    expect(save).toHaveBeenCalledTimes(1);
  } finally {
    release();
    await Promise.all([first, handoff]);
  }
  expect(JSON.parse(await readFile(path, 'utf8'))[0].messages).toEqual([input('old'), input('last'), input('next')]);
});

it('allows the old writer to resume after a failed final save', async () => {
  queue.suspend();
  queue.push('s', input('old'));
  vi.spyOn(atomic, 'writeFileAtomic').mockRejectedValueOnce(new Error('disk full'));
  await expect(queue.retire()).rejects.toThrow('disk full');
  expect(queue.push('s', input('retry'))).toBe(2);
  await queue.flushPersistence();
  expect(JSON.parse(await readFile(path, 'utf8'))[0].messages).toEqual([input('old'), input('retry')]);
});

it('splits a merged batch at the character budget without losing the second part', async () => {
  const batches: string[][] = [];
  const next = new PendingQueue(0, (_scope, batch) => batches.push(batch.map(m => m.messageId)), path);
  queue.suspend();
  queue.push('s', { ...input('old'), content: 'x'.repeat(150_000) });
  await queue.retire();
  next.suspend();
  next.holdPersistence();
  next.push('s', { ...input('new'), content: 'x'.repeat(150_000) });
  await next.reload();
  next.resume();
  await vi.waitFor(() => expect(batches).toEqual([['old'], ['new']]));
  await next.flushPersistence();
});

it('hands off a channel without a state directory through the same paused queues', async () => {
  const previous = new PendingQueue(0, () => {});
  const next = new PendingQueue(0, (_, batch) => flushed.push(...batch.map(m => m.messageId)));
  previous.suspend();
  next.suspend();
  next.holdPersistence();
  previous.push('s', input('old'));
  next.push('s', input('old'));
  next.push('s', input('new'));
  await previous.retire(next);
  await next.finishTakeover();
  next.resume();
  await vi.waitFor(() => expect(flushed).toEqual(['old', 'new']));
  next.detach();
});

it.each(['retire', 'read', 'merged'] as const)('returns candidate input to the original owner on failed %s', async step => {
  queue.suspend();
  queue.push('s', input('old'));
  const next = new PendingQueue(0, () => {}, path);
  next.suspend();
  next.holdPersistence();
  next.push('s', input('new'));
  if (step === 'retire') vi.spyOn(atomic, 'writeFileAtomic').mockRejectedValueOnce(new Error('disk full'));
  if (step === 'read') {
    const error = Object.assign(new Error('read error'), { code: 'EIO' });
    vi.mocked(readFile).mockRejectedValueOnce(error).mockRejectedValueOnce(error);
  }
  if (step === 'merged') {
    const write = atomic.writeFileAtomic;
    vi.spyOn(atomic, 'writeFileAtomic').mockImplementationOnce(write).mockRejectedValueOnce(new Error('disk full'));
  }
  await expect(queue.retire(next)).rejects.toThrow();
  expect(next.push('s', input('late'))).toBeUndefined();
  expect(JSON.parse(await readFile(path, 'utf8'))[0].messages).toEqual([input('old'), input('new')]);
  queue.resume();
  await vi.waitFor(() => expect(flushed).toEqual(['old', 'new']));
  await queue.flushPersistence();
});

it('retries a transient takeover read before making the new writer live', async () => {
  queue.suspend();
  queue.push('s', input('old'));
  const next = new PendingQueue(0, (_, batch) => flushed.push(...batch.map(m => m.messageId)), path);
  next.suspend();
  next.holdPersistence();
  next.push('s', input('new'));
  vi.mocked(readFile).mockRejectedValueOnce(Object.assign(new Error('read error'), { code: 'EIO' }));
  await queue.retire(next);
  expect(queue.push('s', input('stale'))).toBeUndefined();
  next.push('s', input('late'));
  await next.finishTakeover();
  expect(JSON.parse(await readFile(path, 'utf8'))[0].messages).toEqual([input('old'), input('new'), input('late')]);
  next.resume();
  await vi.waitFor(() => expect(flushed).toEqual(['old', 'new', 'late']));
  await next.flushPersistence();
  next.detach();
});
