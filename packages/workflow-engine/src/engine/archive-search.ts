import { createRequire } from 'node:module';
import { Worker } from 'node:worker_threads';
import { ARCHIVE_INDEX_USABLE, archiveMatch, archiveSearchSql, maintainArchiveIndex } from './archive-index';
import type { RecordKind } from './records';
import type { WorkflowLogger } from './types';

const MAX_PER_WORKFLOW = 32;
const MAX_PENDING = 64;
const SEARCH_TIMEOUT_MS = 14_000;
const CACHE_ENTRIES = 256;
const CACHE_BYTES = 32 * 1024 * 1024;
const CACHE_TTL_MS = 60_000;

const SOURCE = `
const { parentPort, workerData } = require('node:worker_threads');
const Database = require(workerData.module);
const db = new Database(workerData.path, { readonly: true, fileMustExist: true, timeout: 2000 });
db.pragma('query_only = ON');
db.pragma('cache_size = -' + workerData.cacheKiB);
let ready;
const indexedRead = db.transaction(({ indexedSql, match, params }) => {
  ready ??= db.prepare(workerData.ready).pluck();
  if (ready.get()) return db.prepare(indexedSql).all(match, ...params.slice(0, -1), ...params);
});
parentPort.on('message', request => {
  try {
    const start = performance.now();
    let rows;
    if (workerData.fts && request.match) {
      try { rows = indexedRead(request); }
      catch { ready = undefined; }
    }
    const indexed = !!rows;
    rows ??= db.prepare(request.sql).all(...request.params);
    parentPort.postMessage({ data: rows.map(row => row.data), sqlMs: performance.now() - start, indexed });
  } catch (error) {
    parentPort.postMessage({ error: String(error) });
  }
});
`;

interface Scan {
  workflowId: string;
  group: string;
  version: number;
  sql: string;
  indexedSql?: string;
  match?: string;
  params: Array<string | number>;
}

interface Pending extends Scan {
  queuedAt: number;
  promise: Promise<string[]>;
  resolve(data: string[]): void;
  reject(error: Error): void;
  timer: NodeJS.Timeout;
}

interface Cached {
  version: number;
  expires: number;
  bytes: number;
  data: string[];
}

export class ArchiveSearchReader {
  private readonly fts = process.env.WORKFLOW_ARCHIVE_FTS !== '0';
  private readonly stopIndex?: () => void;
  private worker?: Worker;
  private terminating = false;
  private active?: string;
  private readonly served = new Map<string, number>();
  private readonly pending = new Map<string, Pending>();
  private readonly versions = new Map<string, number>();
  private readonly cache = new Map<string, Cached>();
  private bytes = 0;
  private readonly stats = { requests: 0, lookups: 0, hits: 0, merged: 0, scans: 0, indexed: 0, queueMs: 0, sqlMs: 0, failures: 0 };
  private reportTimer?: NodeJS.Timeout;
  private serial = 0;
  private closed = false;

  constructor(private readonly path: string, private readonly cacheKiB: number,
    private readonly options: { readonly?: boolean; log?: WorkflowLogger } = {}) {
    if (!options.readonly) this.stopIndex = maintainArchiveIndex(path, this.fts, options.log);
  }

  metrics() {
    const { hits, merged, lookups } = this.stats;
    return { ...this.stats, hitRate: hits / (lookups || 1), mergeRate: merged / (lookups || 1),
      entries: this.cache.size, bytes: this.bytes, pending: this.pending.size };
  }

  private report(): void {
    this.reportTimer = undefined;
    try { this.options.log?.info('archive-search', this.metrics()); } catch {}
  }

  private drop(key: string, entry: Cached): void {
    this.cache.delete(key);
    this.bytes -= entry.bytes;
  }

  private remember(key: string, job: Pending, data: string[]): void {
    if (this.options.readonly || this.versions.get(job.group) !== job.version) return;
    const bytes = key.length * 2 + data.reduce((total, value) => total + 2 * value.length + 24, 0);
    if (bytes > CACHE_BYTES) return;
    for (const [old, entry] of this.cache) {
      if (this.cache.size < CACHE_ENTRIES && this.bytes + bytes <= CACHE_BYTES) break;
      this.drop(old, entry);
    }
    this.cache.set(key, { version: job.version, expires: performance.now() + CACHE_TTL_MS, bytes, data });
    this.bytes += bytes;
  }

  invalidate(row?: { workflowId: string; kind: RecordKind }): void {
    if (!row) {
      this.versions.clear();
      this.cache.clear();
      this.bytes = 0;
      return;
    }
    const group = JSON.stringify([row.workflowId, row.kind]);
    const version = this.versions.get(group);
    if (version === undefined) return;
    this.versions.delete(group);
    for (const [key, entry] of this.cache) if (entry.version === version) this.drop(key, entry);
  }

  async search<Result>(workflowId: string, kind: RecordKind, terms: readonly string[], limit: number,
    collect: (rows: unknown[]) => Result): Promise<Result> {
    const group = JSON.stringify([workflowId, kind]);
    const deadline = performance.now() + SEARCH_TIMEOUT_MS;
    const normalized = [...new Set(terms)].sort();
    const params = [workflowId, kind, ...normalized, limit];
    const sql = archiveSearchSql(normalized.length);
    const match = kind === 'post' || kind === 'workItem' ? archiveMatch(normalized) : undefined;
    const indexedSql = match ? archiveSearchSql(normalized.length, true) : undefined;
    if (this.closed) throw new Error('Archive search reader is closed');
    this.stats.requests++;
    if (this.options.log && !this.reportTimer) this.reportTimer = setTimeout(() => this.report(), 60_000).unref();
    for (;;) {
      this.stats.lookups++;
      const version = this.versions.get(group) ?? ++this.serial;
      this.versions.set(group, version);
      const key = JSON.stringify([version, params]);
      const remaining = deadline - performance.now();
      if (remaining <= 0) throw new Error('Archive search timed out');
      const cached = this.cache.get(key);
      if (cached) {
        if (cached.expires > performance.now()) {
          this.stats.hits++;
          this.cache.delete(key);
          this.cache.set(key, cached);
          return collect(cached.data.map(value => JSON.parse(value)));
        }
        this.drop(key, cached);
      }
      const existing = this.pending.get(key);
      if (existing) this.stats.merged++;
      const data = await (existing?.promise ?? this.enqueue(key, { workflowId, group, version, sql, params, match, indexedSql }, remaining));
      if (this.closed) throw new Error('Archive search reader is closed');
      if (this.versions.get(group) === version) return collect(data.map(value => JSON.parse(value)));
    }
  }

  private enqueue(key: string, scan: Scan, timeout: number): Promise<string[]> {
    if (this.pending.size >= MAX_PENDING || [...this.pending.values()].filter(job => job.workflowId === scan.workflowId).length >= MAX_PER_WORKFLOW) {
      throw new Error('Archive search queue is full');
    }
    let resolve!: Pending['resolve'], reject!: Pending['reject'];
    const promise = new Promise<string[]>((accept, fail) => { resolve = accept; reject = fail; });
    const timer = setTimeout(() => this.expire(key), timeout);
    this.pending.set(key, { ...scan, queuedAt: performance.now(), promise, resolve, reject, timer });
    if (this.pending.size === 1) this.dispatch();
    return promise;
  }

  private expire(key: string): void {
    const job = this.pending.get(key);
    if (!job) return;
    this.pending.delete(key);
    this.stats.failures++;
    job.reject(new Error('Archive search timed out'));
    if (this.active !== key || !this.worker) return;
    this.active = undefined;
    const worker = this.worker;
    this.worker = undefined;
    this.terminating = true;
    worker.once('exit', () => { this.terminating = false; this.dispatch(); });
    void worker.terminate();
  }

  private dispatch(): void {
    if (this.terminating) return;
    let next: [string, Pending] | undefined;
    const waiting = new Set<string>();
    for (const [key, job] of this.pending) {
      if (this.versions.get(job.group) !== job.version) {
        this.pending.delete(key);
        clearTimeout(job.timer);
        job.resolve([]);
        continue;
      }
      waiting.add(job.workflowId);
      if (!next || (this.served.get(job.workflowId) ?? 0) < (this.served.get(next[1].workflowId) ?? 0)) next = [key, job];
    }
    for (const workflow of this.served.keys()) if (!waiting.has(workflow)) this.served.delete(workflow);
    if (!next) { this.worker?.unref(); return; }
    const [key, job] = next;
    this.active = key;
    this.served.set(job.workflowId, ++this.stats.scans);
    this.stats.queueMs += performance.now() - job.queuedAt;
    try {
      const worker = this.worker ??= this.open();
      worker.ref();
      worker.postMessage({ sql: job.sql, params: job.params, match: job.match, indexedSql: job.indexedSql });
    } catch (error) { this.stop(error as Error); }
  }

  private open(): Worker {
    const worker = new Worker(SOURCE, { eval: true, workerData: { path: this.path, cacheKiB: this.cacheKiB,
      ready: ARCHIVE_INDEX_USABLE, fts: this.fts,
      module: createRequire(import.meta.url).resolve('better-sqlite3') } });
    worker.on('message', (reply: { data: string[]; sqlMs: number; indexed: boolean } | { error: string }) => {
      if (worker !== this.worker || !this.active) return;
      const key = this.active, job = this.pending.get(key)!;
      this.active = undefined;
      this.pending.delete(key);
      clearTimeout(job.timer);
      if ('error' in reply) { this.stats.failures++; job.reject(new Error(reply.error)); }
      else {
        this.stats.sqlMs += reply.sqlMs;
        if (reply.indexed) this.stats.indexed++;
        this.remember(key, job, reply.data);
        job.resolve(reply.data);
      }
      this.dispatch();
    });
    worker.once('error', error => { if (worker === this.worker) this.stop(error); });
    worker.once('exit', code => { if (worker === this.worker) this.stop(new Error(`Archive search reader exited (${code})`)); });
    return worker;
  }

  private stop(error: Error): void {
    const worker = this.worker;
    this.worker = undefined;
    this.active = undefined;
    this.served.clear();
    this.stats.failures += this.pending.size;
    if (worker) void worker.terminate();
    for (const job of this.pending.values()) { clearTimeout(job.timer); job.reject(error); }
    this.pending.clear();
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.stopIndex?.();
    this.stop(new Error('Archive search reader is closed'));
    if (this.reportTimer) { clearTimeout(this.reportTimer); this.report(); }
    this.invalidate();
  }
}
