import { join } from 'node:path';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import * as atomic from '../../../src/platform/atomic-write';
import { InterruptedTurns } from '../../../src/runtime/interrupted-turns';
import { createTmpProfile, type TmpProfile } from '../../helpers/tmp-profile';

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
