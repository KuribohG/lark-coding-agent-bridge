import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import Database from 'better-sqlite3';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ArchiveSearchReader } from '../src/engine/archive-search';

const cleanup: Array<() => unknown> = [];
afterEach(async () => {
  vi.restoreAllMocks();
  for (const close of cleanup.splice(0).reverse()) await close();
});

async function fixture(readonly = false) {
  const directory = await mkdtemp(join(tmpdir(), 'workflow-archive-'));
  cleanup.push(() => rm(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 }));
  const path = join(directory, 'state.sqlite');
  const db = new Database(path);
  cleanup.push(() => db.close());
  db.pragma('journal_mode = WAL');
  db.exec(`CREATE TABLE wf_archive (workflow_id TEXT NOT NULL, kind TEXT NOT NULL, id TEXT NOT NULL, key TEXT, num INTEGER,
    data TEXT NOT NULL, PRIMARY KEY(workflow_id, kind, id))`);
  const add = db.prepare('INSERT OR REPLACE INTO wf_archive(workflow_id,kind,id,data) VALUES (?,?,?,?)');
  for (const workflow of ['one', 'two']) {
    for (const kind of ['post', 'workItem']) add.run(workflow, kind, 'a', JSON.stringify({ text: 'Red blue', workflow, kind }));
  }
  const log = { info: vi.fn(), warn: vi.fn() };
  const reader = new ArchiveSearchReader(path, 4096, { readonly, log });
  cleanup.push(() => reader.close());
  const scan = (terms: string[], workflow = 'one', kind: 'post' | 'workItem' = 'post', limit = 200) =>
    reader.search(workflow, kind, terms, limit, rows => rows);
  return { db, reader, scan, log, add, path };
}

describe('shared archive candidates', () => {
  it('shares a normalized prefilter but not row objects, kinds, workflows or SQL limits', async () => {
    const { scan, reader } = await fixture();
    const [first, second] = await Promise.all([scan(['red', 'blue', 'red']), scan(['blue', 'red'])]);
    expect(first).toEqual(second);
    expect(first[0]).not.toBe(second[0]);
    Object.assign(first[0] as object, { text: 'changed' });
    expect(await scan(['red', 'blue'])).toMatchObject([{ text: 'Red blue' }]);
    expect(await scan(['red', 'blue'], 'two')).toMatchObject([{ workflow: 'two' }]);
    expect(await scan(['red', 'blue'], 'one', 'workItem')).toMatchObject([{ kind: 'workItem' }]);
    expect(await scan(['red', 'blue'], 'one', 'post', 0)).toEqual([]);
    expect(reader.metrics()).toMatchObject({ requests: 6, hits: 1, merged: 1, scans: 4 });
  });

  it('caches misses and invalidates only the changed generation, including amended rows', async () => {
    const { db, reader, scan } = await fixture();
    await scan(['green']);
    await scan(['green'], 'two');
    expect(await scan(['green'])).toEqual([]);
    db.prepare('UPDATE wf_archive SET data=? WHERE workflow_id=? AND kind=?').run('{"text":"green"}', 'one', 'post');
    reader.invalidate({ workflowId: 'one', kind: 'post' });
    expect(await scan(['green'])).toEqual([{ text: 'green' }]);
    expect(await scan(['green'], 'two')).toEqual([]);
    expect(reader.metrics()).toMatchObject({ hits: 2, scans: 3, entries: 2 });
    reader.invalidate();
    expect(reader.metrics()).toMatchObject({ entries: 0, bytes: 0 });
  });

  it('expires hot entries and evicts the least recently used entry', async () => {
    const { reader, scan } = await fixture();
    for (let index = 0; index < 256; index++) await scan([`absent-${index}`]);
    await scan(['absent-0']);
    await scan(['new']);
    await scan(['absent-0']);
    await scan(['absent-1']);
    expect(reader.metrics()).toMatchObject({ hits: 2, entries: 256, scans: 258 });
    vi.spyOn(performance, 'now').mockReturnValue(performance.now() + 60_001);
    await scan(['absent-0']);
    expect(reader.metrics()).toMatchObject({ hits: 2, scans: 259 });
  }, 15_000);

  it('evicts by retained bytes even when the entry count is small', async () => {
    const { reader, scan, add } = await fixture();
    const data = JSON.stringify({ text: 'lime plum apple ' + 'x'.repeat(3 * 1024 * 1024) });
    for (const id of ['b', 'c']) add.run('one', 'post', id, data);
    for (const word of ['lime', 'plum', 'apple']) await scan([word]);
    expect(reader.metrics().entries).toBe(2);
    expect(reader.metrics().bytes).toBeLessThanOrEqual(32 * 1024 * 1024);
    await scan(['lime']);
    expect(reader.metrics().scans).toBe(4);
  }, 15_000);

  it('admits other workflows and serves them before draining one workflow’s backlog', async () => {
    const { reader, scan } = await fixture();
    const order: string[] = [];
    const queue = Array.from({ length: 32 }, (_, index) => scan([`query-${index}`]).then(() => order.push(String(index))));
    const other = scan(['red'], 'two').then(() => order.push('other'));
    await expect(scan(['extra'])).rejects.toThrow('queue is full');
    await Promise.all([...queue, other]);
    expect(order.slice(0, 3)).toEqual(['0', 'other', '1']);
    expect(reader.metrics().pending).toBe(0);
  });

  it('keeps a read-only observer fresh without requiring notifications from a writer', async () => {
    const { scan, db, reader } = await fixture(true);
    expect(await scan(['red'])).toHaveLength(1);
    db.exec('DELETE FROM wf_archive');
    expect(await scan(['red'])).toEqual([]);
    expect(reader.metrics()).toMatchObject({ hits: 0, entries: 0 });
  });
});
