import { createRequire } from 'node:module';
import { Worker } from 'node:worker_threads';
import type { RecordKind } from './records';

const MAX_PENDING = 32;
const SEARCH_TIMEOUT_MS = 14_000;

export function archiveSearchSql(terms: number): string {
  return `SELECT id, data FROM wf_archive WHERE workflow_id = ? AND kind = ?${' AND instr(lower(data), ?) > 0'.repeat(terms)} ORDER BY rowid DESC LIMIT ?`;
}

const SOURCE = `
const { parentPort, workerData } = require('node:worker_threads');
const db = new (require(workerData.module))(workerData.path, { readonly: true, fileMustExist: true, timeout: 2000 });
db.pragma('query_only = ON');
db.pragma('cache_size = -' + workerData.cacheKiB);
parentPort.on('message', ({ sql, params }) => {
  try {
    const rows = db.prepare(sql).all(...params);
    parentPort.postMessage({ data: rows.map(row => row.data) });
  } catch (error) {
    parentPort.postMessage({ error: String(error) });
  }
});
`;

interface Scan {
  group: string;
  version: number;
  sql: string;
  params: Array<string | number>;
}

interface Pending extends Scan {
  promise: Promise<string[]>;
  resolve(data: string[]): void;
  reject(error: Error): void;
  timer: NodeJS.Timeout;
}

export class ArchiveSearchReader {
  private worker?: Worker;
  private terminating = false;
  private readonly pending = new Map<string, Pending>();
  private readonly versions = new Map<string, number>();
  private serial = 0;
  private closed = false;

  constructor(private readonly path: string, private readonly cacheKiB: number) {}

  invalidate(row?: { workflowId: string; kind: RecordKind }): void {
    if (row) this.versions.delete(JSON.stringify([row.workflowId, row.kind]));
    else this.versions.clear();
  }

  async search<Result>(workflowId: string, kind: RecordKind, terms: readonly string[], limit: number,
    collect: (rows: unknown[]) => Result): Promise<Result> {
    const group = JSON.stringify([workflowId, kind]);
    const deadline = performance.now() + SEARCH_TIMEOUT_MS;
    const params = [workflowId, kind, ...terms, limit];
    const sql = archiveSearchSql(terms.length);
    for (;;) {
      if (this.closed) throw new Error('Archive search reader is closed');
      const version = this.versions.get(group) ?? ++this.serial;
      this.versions.set(group, version);
      const key = JSON.stringify([version, params]);
      const remaining = deadline - performance.now();
      if (remaining <= 0) throw new Error('Archive search timed out');
      const data = await (this.pending.get(key)?.promise ?? this.enqueue(key, { group, version, sql, params }, remaining));
      if (this.closed) throw new Error('Archive search reader is closed');
      if (this.versions.get(group) === version) return collect(data.map(value => JSON.parse(value)));
    }
  }

  private enqueue(key: string, scan: Scan, timeout: number): Promise<string[]> {
    if (this.pending.size >= MAX_PENDING) throw new Error('Archive search queue is full');
    let resolve!: Pending['resolve'], reject!: Pending['reject'];
    const promise = new Promise<string[]>((accept, fail) => { resolve = accept; reject = fail; });
    const timer = setTimeout(() => this.expire(key), timeout);
    this.pending.set(key, { ...scan, promise, resolve, reject, timer });
    if (this.pending.size === 1) this.dispatch();
    return promise;
  }

  private expire(key: string): void {
    const job = this.pending.get(key);
    if (!job) return;
    const active = this.pending.keys().next().value === key;
    this.pending.delete(key);
    job.reject(new Error('Archive search timed out'));
    if (!active || !this.worker) return;
    const worker = this.worker;
    this.worker = undefined;
    this.terminating = true;
    worker.once('exit', () => { this.terminating = false; this.dispatch(); });
    void worker.terminate();
  }

  private dispatch(): void {
    if (this.terminating) return;
    for (const [key, job] of this.pending) {
      if (this.versions.get(job.group) !== job.version) {
        this.pending.delete(key);
        clearTimeout(job.timer);
        job.resolve([]);
        continue;
      }
      try {
        const worker = this.worker ??= this.open();
        worker.ref();
        worker.postMessage({ sql: job.sql, params: job.params });
      } catch (error) { this.stop(error as Error); }
      return;
    }
    this.worker?.unref();
  }

  private open(): Worker {
    const worker = new Worker(SOURCE, { eval: true, workerData: { path: this.path, cacheKiB: this.cacheKiB,
      module: createRequire(import.meta.url).resolve('better-sqlite3') } });
    worker.on('message', (reply: { data: string[] } | { error: string }) => {
      if (worker !== this.worker) return;
      const [key, job] = this.pending.entries().next().value!;
      this.pending.delete(key);
      clearTimeout(job.timer);
      if ('error' in reply) job.reject(new Error(reply.error));
      else job.resolve(reply.data);
      this.dispatch();
    });
    worker.once('error', error => { if (worker === this.worker) this.stop(error); });
    worker.once('exit', code => { if (worker === this.worker) this.stop(new Error(`Archive search reader exited (${code})`)); });
    return worker;
  }

  private stop(error: Error): void {
    const worker = this.worker;
    this.worker = undefined;
    if (worker) void worker.terminate();
    for (const job of this.pending.values()) { clearTimeout(job.timer); job.reject(error); }
    this.pending.clear();
  }

  close(): void {
    this.closed = true;
    this.stop(new Error('Archive search reader is closed'));
  }
}
