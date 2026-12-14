import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import Database from 'better-sqlite3';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ARCHIVE_INDEX_USABLE, archiveIndexer, archiveMatch, archiveSearchSql } from '../src/engine/archive-index';
import { ArchiveSearchReader } from '../src/engine/archive-search';

const cleanup: Array<() => unknown> = [];
afterEach(async () => {
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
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
    expect(db.prepare("SELECT name FROM sqlite_master WHERE name LIKE 'wf_archive_%'").all()).toEqual([]);
  });
});

describe('optional archive index', () => {
  it('builds beside the reader on a legacy file, then uses the index without changing short searches', async () => {
    const { reader, log, scan, db, add } = await fixture();
    for (let index = 1; index <= 350; index++) add.run('one', 'post', String(index), JSON.stringify({ text: `blue ${index} 合成数据` }));
    const ready = new Promise<void>((resolve, reject) => {
      log.info.mockImplementation((event, fields) => { if (event === 'archive-search-index' && fields.index === 'ready') resolve(); });
      log.warn.mockImplementation((event, fields) => reject(new Error(`${event}: ${fields.code}`)));
    });
    expect(await scan(['zz'])).toEqual([]);
    await ready;
    expect(db.prepare(ARCHIVE_INDEX_USABLE).pluck().get()).toBe(1);
    expect(await scan(['合成数据'])).toHaveLength(200);
    expect(await scan(['合成'])).toHaveLength(200);
    expect(await scan(['blue', '349'])).toEqual([{ text: 'blue 349 合成数据' }]);
    expect(reader.metrics()).toMatchObject({ scans: 4, indexed: 2 });
  });

  it('resumes interrupted batches and observes writes from a legacy connection before and after catch-up', async () => {
    const { path, reader, scan, db } = await fixture(true);
    const first = new Database(path);
    try { expect(archiveIndexer(first, true)!(1)).toBe(true); } finally { first.close(); }
    const ready = () => db.prepare(ARCHIVE_INDEX_USABLE).pluck().get();
    expect(ready()).toBe(0);
    expect(await scan(['blue'], 'two', 'workItem')).toHaveLength(1);
    expect(reader.metrics().indexed).toBe(0);
    const legacy = new Database(path);
    cleanup.push(() => legacy.close());
    legacy.exec(`INSERT OR REPLACE INTO wf_archive VALUES ('one','post','a',NULL,NULL,'{"text":"changed"}');
      UPDATE wf_archive SET data='{"text":"amended"}' WHERE workflow_id='two' AND kind='post';
      DELETE FROM wf_archive WHERE workflow_id='one' AND kind='workItem';`);
    const step = archiveIndexer(db, true)!;
    const drain = () => {
      for (let count = 0; count < 20; count++) if (!step(2)) return;
      throw new Error('index did not catch up');
    };
    drain();
    expect(ready()).toBe(1);
    expect(await scan(['changed'])).toEqual([{ text: 'changed' }]);
    expect(await scan(['amended'], 'two')).toEqual([{ text: 'amended' }]);
    expect(await scan(['blue'], 'one', 'workItem')).toEqual([]);
    expect(reader.metrics().indexed).toBe(3);
    legacy.exec(`BEGIN; UPDATE wf_archive SET data='{}'; ROLLBACK`);
    expect(ready()).toBe(1);
    legacy.exec(`UPDATE wf_archive SET data='{"text":"reopened"}' WHERE kind='post';
      INSERT OR REPLACE INTO wf_archive VALUES ('two','post','a',NULL,NULL,'{"text":"replaced"}')`);
    expect(ready()).toBe(1);
    expect(await scan(['reopened'])).toHaveLength(1);
    expect(reader.metrics().indexed).toBe(4);
    drain();
    expect(await scan(['reopened'])).toHaveLength(1);
    expect(await scan(['replaced'], 'two')).toHaveLength(1);
    expect(await scan(['amended'], 'two')).toEqual([]);
    legacy.exec('DELETE FROM wf_archive');
    drain();
    expect(db.prepare('SELECT count(*) FROM wf_archive_fts_v1').pluck().get()).toBe(0);
  });

  it('merges changed and indexed rows once in archive order, falling back for a large backlog', async () => {
    const { db, scan, reader, add } = await fixture(true);
    for (let index = 0; index < 240; index++) add.run('one', 'post', String(index), JSON.stringify({ text: 'orange', index }));
    const step = archiveIndexer(db, true)!;
    step(500); step();
    db.exec(`UPDATE wf_archive SET data='{"text":"orange amended"}' WHERE id='239';
      DELETE FROM wf_archive WHERE id='238'`);
    add.run('one', 'post', 'new', '{"text":"orange added"}');
    expect(await scan(['orange'], 'one', 'post', 3)).toEqual([
      { text: 'orange added' }, { text: 'orange amended' }, { text: 'orange', index: 237 },
    ]);
    db.transaction(() => {
      for (let index = 0; index < 513; index++) add.run('two', 'post', String(index), '{"text":"orange"}');
    })();
    expect(await scan(['orange'])).toHaveLength(200);
    expect(reader.metrics()).toMatchObject({ indexed: 1, scans: 2 });
  });

  it('returns the original ordered SQL candidates, including punctuation, Unicode and trigram false positives', async () => {
    const { reader, db, scan, add } = await fixture(true);
    for (const text of ['abc xyz bcd', 'ABCD', 'a-b:c+d', '中🦊文测试', 'café 中文', 'aaaabaab', 'a"-b', 'or NOT *foo']) {
      add.run('one', 'workItem', text, JSON.stringify({ text }));
    }
    const step = archiveIndexer(db, true)!;
    expect(step()).toBe(true);
    expect(step()).toBe(false);
    const cases = [['abcd'], ['a-b:c'], ['中🦊文'], ['中文'], ['é 中'], ['aaaa'], ['a\\"-b'], ['not', '*foo'], ['ab', 'red'], ['missing'], []];
    for (const terms of cases) {
      const rows = db.prepare(archiveSearchSql(terms.length)).all('one', 'workItem', ...terms, 2) as Array<{ data: string }>;
      expect(await scan(terms, 'one', 'workItem', 2), terms.join(' ')).toEqual(rows.map(row => JSON.parse(row.data)));
    }
    expect(reader.metrics().indexed).toBe(cases.filter(terms => archiveMatch(terms)).length);
  });

  it('supports disabling FTS on existing indexed files and falls back if an index becomes unavailable', async () => {
    vi.stubEnv('WORKFLOW_ARCHIVE_FTS', '0');
    const { db, scan, reader, path } = await fixture(true);
    expect(archiveIndexer(db, false)).toBeUndefined();
    expect(db.prepare("SELECT 1 FROM sqlite_master WHERE name='wf_archive_scan'").get()).toBeDefined();
    const step = archiveIndexer(db, true)!;
    step(); step();
    expect(await scan(['blue'])).toHaveLength(1);
    expect(reader.metrics().indexed).toBe(0);
    vi.unstubAllEnvs();
    const observer = new ArchiveSearchReader(path, 4096, { readonly: true });
    cleanup.push(() => observer.close());
    const search = () => observer.search('one', 'post', ['blue'], 200, rows => rows.length);
    expect(await search()).toBe(1);
    db.exec('DROP TABLE wf_archive_fts_v1');
    expect(await search()).toBe(1);
    expect(observer.metrics()).toMatchObject({ scans: 2, indexed: 1 });
  });
});
