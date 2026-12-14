import { createRequire } from 'node:module';
import { Worker } from 'node:worker_threads';
import type Database from 'better-sqlite3';
import type { WorkflowLogger } from './types';

export function archiveMatch(terms: readonly string[]): string | undefined {
  const tokens = new Set<string>();
  for (const term of terms) {
    if (term.includes('\0')) continue;
    const chars = [...term];
    for (let offset = 0; offset + 3 <= chars.length && tokens.size < 12; offset++) {
      const token = chars.slice(offset, offset + 3).join('');
      tokens.add(`"${token.replaceAll('"', '""')}"`);
    }
  }
  return tokens.size ? [...tokens].join(' AND ') : undefined;
}

export function archiveSearchSql(terms: number, indexed = false): string {
  const filter = 'workflow_id = ? AND kind = ?' + ` AND instr(lower(${indexed ? 'archive.' : ''}data), ?) > 0`.repeat(terms);
  if (!indexed) return `SELECT id, data FROM wf_archive WHERE ${filter} ORDER BY rowid DESC LIMIT ?`;
  return `SELECT archive.id, archive.data, wf_archive_fts_v1.rowid AS position FROM wf_archive_fts_v1
    CROSS JOIN wf_archive archive ON archive.rowid = wf_archive_fts_v1.rowid
    WHERE wf_archive_fts_v1 MATCH ? AND ${filter}
      AND NOT EXISTS (SELECT 1 FROM wf_archive_dirty_v1 WHERE ref = wf_archive_fts_v1.rowid)
    UNION ALL
    SELECT archive.id, archive.data, ref AS position FROM wf_archive_dirty_v1 CROSS JOIN wf_archive archive ON archive.rowid = ref
    WHERE ${filter} ORDER BY position DESC LIMIT ?`;
}

export const ARCHIVE_INDEX_USABLE = `SELECT NOT EXISTS(SELECT 1 FROM wf_archive_backfill_v1)
  AND NOT EXISTS(SELECT 1 FROM wf_archive_dirty_v1 LIMIT 1 OFFSET 512) AND (SELECT count(*) FROM sqlite_master
    WHERE type='trigger' AND tbl_name='wf_archive' AND name IN ('wf_archive_insert_v1',
      'wf_archive_replace_v1', 'wf_archive_update_v1', 'wf_archive_delete_v1'))=4`;

export function archiveIndexer(db: Database.Database, enableFts: boolean): ((limit?: number) => boolean) | undefined {
  db.exec('CREATE INDEX IF NOT EXISTS wf_archive_scan ON wf_archive(workflow_id, kind)');
  if (!enableFts) return;
  const schema = db.prepare(`SELECT count(*) FROM sqlite_master WHERE name IN (
    'wf_archive_fts_v1', 'wf_archive_backfill_v1', 'wf_archive_dirty_v1', 'wf_archive_insert_v1',
    'wf_archive_replace_v1', 'wf_archive_update_v1', 'wf_archive_delete_v1')`).pluck();
  if (schema.get() !== 7) db.transaction(() => {
    if (schema.get() === 7) return;
    db.exec(`CREATE VIRTUAL TABLE IF NOT EXISTS wf_archive_fts_v1 USING fts5(data,
        tokenize='trigram case_sensitive 1', detail=none, content='', contentless_delete=1);
      CREATE TABLE IF NOT EXISTS wf_archive_backfill_v1 (last_id INTEGER);
      DELETE FROM wf_archive_backfill_v1;
      INSERT INTO wf_archive_backfill_v1 VALUES (0);
      CREATE TABLE IF NOT EXISTS wf_archive_dirty_v1 (ref INTEGER PRIMARY KEY);
      CREATE TRIGGER IF NOT EXISTS wf_archive_replace_v1 BEFORE INSERT ON wf_archive
        WHEN NEW.kind IN ('workItem','post') BEGIN
        INSERT OR IGNORE INTO wf_archive_dirty_v1 SELECT rowid FROM wf_archive
          WHERE workflow_id=NEW.workflow_id AND kind=NEW.kind AND id=NEW.id;
      END;
      CREATE TRIGGER IF NOT EXISTS wf_archive_insert_v1 AFTER INSERT ON wf_archive
        WHEN NEW.kind IN ('workItem','post') BEGIN
        INSERT OR IGNORE INTO wf_archive_dirty_v1 VALUES(NEW.rowid);
      END;
      CREATE TRIGGER IF NOT EXISTS wf_archive_update_v1 AFTER UPDATE ON wf_archive
        WHEN OLD.kind IN ('workItem','post') OR NEW.kind IN ('workItem','post') BEGIN
        INSERT OR IGNORE INTO wf_archive_dirty_v1 VALUES(OLD.rowid),(NEW.rowid);
      END;
      CREATE TRIGGER IF NOT EXISTS wf_archive_delete_v1 AFTER DELETE ON wf_archive
        WHEN OLD.kind IN ('workItem','post') BEGIN
        INSERT OR IGNORE INTO wf_archive_dirty_v1 VALUES(OLD.rowid);
      END;`);
  }).immediate();

  type Row = { ref: bigint; text: string | null };
  const cursor = db.prepare('SELECT last_id FROM wf_archive_backfill_v1').pluck().safeIntegers();
  const history = db.prepare<[bigint, number], Row>(`SELECT rowid AS ref,
    CASE WHEN kind IN ('workItem','post') THEN lower(data) END AS text
    FROM wf_archive WHERE rowid > ? ORDER BY rowid LIMIT ?`).safeIntegers();
  const advance = db.prepare('UPDATE wf_archive_backfill_v1 SET last_id=?');
  const changes = db.prepare<[number], Row>(`SELECT ref, lower(archive.data) AS text FROM wf_archive_dirty_v1
    LEFT JOIN wf_archive archive ON archive.rowid=ref AND archive.kind IN ('workItem','post') LIMIT ?`).safeIntegers();
  const clear = db.prepare('DELETE FROM wf_archive_dirty_v1 WHERE ref=?');
  const remove = db.prepare('DELETE FROM wf_archive_fts_v1 WHERE rowid=?');
  const put = db.prepare('INSERT OR REPLACE INTO wf_archive_fts_v1(rowid,data) VALUES (?,?)');
  return db.transaction((limit = 128) => {
    const last = cursor.get() as bigint | undefined;
    const rows = last === undefined ? changes.all(limit) : history.all(last, limit);
    for (const row of rows) {
      if (row.text !== null) put.run(row.ref, row.text);
      else if (last === undefined) remove.run(row.ref);
      if (last === undefined) clear.run(row.ref);
    }
    if (last !== undefined) {
      if (rows.length < limit) db.exec('DELETE FROM wf_archive_backfill_v1');
      else advance.run(rows[rows.length - 1]!.ref);
    }
    return last !== undefined || rows.length === limit;
  });
}

const INDEX_WORKER = `
const { parentPort, workerData } = require('node:worker_threads');
const Database = require(workerData.module);
const createIndexer = (${archiveIndexer.toString()});
let writer, batch, reported = false;
const start = performance.now();
function maintain() {
  try {
    if (!writer) {
      writer = new Database(workerData.path, { fileMustExist: true, timeout: 0 });
      writer.pragma('synchronous = NORMAL');
    }
    batch ??= createIndexer(writer, workerData.fts);
    if (!batch) { writer.close(); return; }
    const more = batch();
    if (!more && !reported) {
      reported = true;
      parentPort.postMessage({ index: 'ready', elapsedMs: Math.round(performance.now() - start) });
    }
    setTimeout(maintain, more ? 5 : 1000);
  } catch (error) {
    if (error.code?.startsWith('SQLITE_BUSY') || error.code === 'SQLITE_LOCKED') {
      setTimeout(maintain, 100);
    } else {
      writer?.close();
      parentPort.postMessage({ index: 'unavailable', code: error.code || error.name });
    }
  }
}
maintain();
`;

export function maintainArchiveIndex(path: string, fts: boolean, log?: WorkflowLogger): (() => void) | undefined {
  const report = (fields: { index: string; code?: string; elapsedMs?: number }) => {
    try { log?.[fields.code ? 'warn' : 'info']('archive-search-index', fields); } catch {}
  };
  try {
    const worker = new Worker(INDEX_WORKER, { eval: true, workerData: { path, fts,
      module: createRequire(import.meta.url).resolve('better-sqlite3') } });
    worker.on('message', report);
    worker.once('error', error => report({ index: 'unavailable', code: error.name }));
    worker.unref();
    return () => { void worker.terminate(); };
  } catch {
    report({ index: 'unavailable', code: 'worker-start' });
    return undefined;
  }
}
