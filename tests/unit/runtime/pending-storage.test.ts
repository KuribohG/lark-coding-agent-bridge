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
