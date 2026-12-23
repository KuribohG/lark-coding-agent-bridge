import { open } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import * as atomic from '../../../src/platform/atomic-write';
import { InterruptedTurns } from '../../../src/runtime/interrupted-turns';
import { PendingQueue } from '../../../src/runtime/pending-queue';
import { createTmpProfile, type TmpProfile } from '../../helpers/tmp-profile';

vi.mock('node:fs/promises', async original => {
  const fs = await original<typeof import('node:fs/promises')>();
  return { ...fs, open: vi.fn(fs.open) };
});

let tmp: TmpProfile;
let path: string;
const record = (scope: string) => ({ scope, messages: [{ messageId: scope, content: scope }] });
const full = Object.assign(new Error('disk full'), { code: 'ENOSPC' });

beforeEach(async () => {
  tmp = await createTmpProfile('journal-storage-');
  path = join(tmp.profile, 'interrupted-turns.json');
});
afterEach(async () => {
  vi.restoreAllMocks();
  await tmp.cleanup();
});

it.each(['pending', 'journal'] as const)('rejects a %s handoff on directory I/O failure after rename', async step => {
  const journal = new InterruptedTurns(path);
  const pending = new PendingQueue(0, () => {}, join(tmp.profile, 'pending.json'));
  pending.suspend();
  if (step === 'pending') pending.push('m', record('m').messages[0]!);
  const fs = await vi.importActual<typeof import('node:fs/promises')>('node:fs/promises');
  const error = Object.assign(new Error('directory I/O failure'), { code: 'EIO' });
  vi.mocked(open).mockImplementationOnce(fs.open).mockRejectedValueOnce(error);
  try {
    const save = () => step === 'pending' ? pending.flushPersistence() : journal.begin(record('m'));
    await expect(save()).rejects.toBe(error);
    await save();
  } finally {
    pending.detach();
  }
});

it('cancels a visible begin after directory sync fails without forgetting its host', async () => {
  const journal = new InterruptedTurns(path);
  const fs = await vi.importActual<typeof import('node:fs/promises')>('node:fs/promises');
  const error = Object.assign(new Error('directory I/O failure'), { code: 'EIO' });
  vi.mocked(open).mockImplementationOnce(fs.open).mockRejectedValueOnce(error);
  await expect(journal.begin({ ...record('m'), hostKey: 'host' })).rejects.toBe(error);
  expect(await new InterruptedTurns(path).load()).toMatchObject([{ messages: record('m').messages }]);
  await expect(journal.cancel('m')).resolves.toBe('host');
  expect(await new InterruptedTurns(path).load()).toMatchObject([{ messages: [], hostKey: 'host', cancelRequested: true }]);
});

it('rejects a failed begin without leaking its uncommitted turn into another scope’s queued write', async () => {
  const journal = new InterruptedTurns(path);
  vi.spyOn(atomic, 'writeFileAtomic').mockRejectedValueOnce(full);
  const failed = journal.begin(record('m')).catch(err => err);
  await journal.begin(record('n'));
  expect(await new InterruptedTurns(path).load()).toEqual([expect.objectContaining(record('n'))]);
  expect(await failed).toBe(full);
});

it('keeps the previous host and replay budget when a replacement record fails', async () => {
  const journal = new InterruptedTurns(path);
  const previous = { ...record('m'), hostKey: 'old', attempts: 1, startedAt: 123 };
  await journal.begin(previous);
  vi.spyOn(atomic, 'writeFileAtomic').mockRejectedValueOnce(full);
  await expect(journal.begin({ ...previous, hostKey: 'new', attempts: 2 })).rejects.toBe(full);
  await journal.begin(record('n'));
  expect(await new InterruptedTurns(path).load()).toContainEqual(previous);
});

it.each(['append', 'end'] as const)('reports failed %s and retries the uncommitted change on flush', async step => {
  const journal = new InterruptedTurns(path);
  await journal.begin(record('m'));
  vi.spyOn(atomic, 'writeFileAtomic').mockRejectedValueOnce(full);
  const write = step === 'end' ? journal.end('m') : journal.append('m', { messageId: 'n', content: 'n' });
  await expect(write).rejects.toBe(full);
  expect(await new InterruptedTurns(path).load()).toEqual([expect.objectContaining(record('m'))]);
  await journal.flush();
  const turns = await new InterruptedTurns(path).load();
  if (step === 'end') expect(turns).toEqual([]);
  else expect(turns[0]?.messages.map(m => m.messageId)).toEqual(['m', 'n']);
});

it('serializes an append and end behind a slow begin, returning the result of each write', async () => {
  const journal = new InterruptedTurns(path);
  const write = atomic.writeFileAtomic;
  const snapshots: string[][] = [];
  const release: Array<() => void> = [];
  vi.spyOn(atomic, 'writeFileAtomic').mockImplementation(async (file, data, options) => {
    snapshots.push(JSON.parse(String(data)).turns[0]?.messages.map((m: { messageId: string }) => m.messageId) ?? []);
    await new Promise<void>(resolve => release.push(resolve));
    await write(file, data, options);
  });
  const settled: string[] = [];
  const begin = journal.begin(record('m')).then(() => settled.push('begin'));
  const append = Promise.resolve(journal.append('m', { messageId: 'n', content: 'n' })).then(() => settled.push('append'));
  const end = Promise.resolve(journal.end('m')).then(() => settled.push('end'));
  for (const [index, operation] of [begin, append, end].entries()) {
    await vi.waitFor(() => expect(release).toHaveLength(index + 1));
    expect(settled).toHaveLength(index);
    release[index]!();
    await operation;
  }
  expect(settled).toEqual(['begin', 'append', 'end']);
  expect(snapshots).toEqual([['m'], ['m', 'n'], []]);
  expect(await new InterruptedTurns(path).load()).toEqual([]);
});
