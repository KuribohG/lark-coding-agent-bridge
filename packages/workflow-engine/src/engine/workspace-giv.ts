import type { ChildProcess } from 'node:child_process';
import { createHash } from 'node:crypto';
import { closeSync, existsSync, mkdirSync, openSync, rmSync, symlinkSync } from 'node:fs';
import { access, mkdir, readFile, rename, rm, rmdir, stat, writeFile } from 'node:fs/promises';
import { createConnection } from 'node:net';
import { tmpdir, userInfo } from 'node:os';
import { delimiter, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { workflowDigest } from './digest';
import type { WorkflowProcesses } from './ports';
import { workspaceCommand } from './workspace-process';

/** The workspace a request is about: its workflow, its ID, and the Git directory of the repository it is made from. */
type GivOwner = { workflowId: string; id: string; commonDir: string };
type Mounted = Pick<GivOwner, 'workflowId' | 'commonDir'>;
/** Where one mount is, where its pack-slab repo & workspace state live, and where its daemon listens. */
interface Place { mount: string; repo: string; state: string; control: string; workerControl: string; log: string; record: string; of: Mounted }
type Answer = {
  ok?: boolean;
  error?: string;
  workspaces?: Array<{ name: string; base: string; root?: string; readonly?: boolean }>;
  base?: string;
  root?: string;
  entries?: Array<{ path: string; kind: string }>;
  change_id?: string;
  commit_oid?: string;
  tree_oid?: string;
  head?: string;
  tree?: string;
  linear?: boolean;
  conflict?: string;
  is_ancestor?: boolean;
  merge_base?: string | null;
  kind?: string;
  count?: number;
  refs?: Record<string, string>;
  snapshot?: {
    id?: string;
    base_commit?: string;
    tree_oid?: string;
    changes?: Array<{ path?: string }>;
  };
  observations?: Array<{ id: string; tree_oid: string; snapshot_id?: string | null; target: string; status: string; duration_ms: number; recorded_at: number }>;
  export?: { to_oid?: string; exported_commits?: number; exported_objects?: number };
} & Record<string, unknown>;

const REQUEST_TIMEOUT_MS = 600_000;
const START_TIMEOUT_MS = 120_000;
const END_GRACE_MS = 5_000;
const END_KILL_MS = 2_000;
const STOP_TIMEOUT_MS = 30_000;
const WATCH_MS = 15_000;
const exists = (path: string) => access(path).then(() => true, () => false);
const pause = (ms: number) => new Promise<void>(done => { setTimeout(done, ms); });

/** The `giv` binary: WORKFLOW_GIV_COMMAND, or the one built into `bin/` beside this program. */
function command(): string {
  const named = process.env.WORKFLOW_GIV_COMMAND;
  if (named) return named;
  const built = fileURLToPath(new URL(import.meta.url.endsWith('.ts') ? '../../../../bin/giv' : '../bin/giv', import.meta.url));
  if (!existsSync(built)) throw new Error(`the giv binary is not at ${built} (it is built with the bridge where cargo is found): build packages/giv and name the binary with WORKFLOW_GIV_COMMAND`);
  return built;
}

/** Finds real `/usr/bin/git` (skipping any `giv-shim` directory already on PATH). */
function findRealGit(): string | undefined {
  if (process.env.GIV_REAL_GIT && existsSync(process.env.GIV_REAL_GIT)) return process.env.GIV_REAL_GIT;
  for (const dir of (process.env.PATH ?? '').split(delimiter).filter(Boolean)) {
    if (dir.endsWith('giv-shim') || dir.endsWith('/shim')) continue;
    const candidate = join(dir, 'git');
    if (existsSync(candidate)) return candidate;
  }
  return existsSync('/usr/bin/git') ? '/usr/bin/git' : undefined;
}

function request(control: string, body: Record<string, unknown>, signal?: AbortSignal, timeoutMs = REQUEST_TIMEOUT_MS): Promise<Answer> {
  return new Promise((done, fail) => {
    const socket = createConnection(control);
    let text = '', settled = false;
    const settle = (error?: Error, answer?: Answer) => {
      if (settled) return;
      settled = true; clearTimeout(timer); signal?.removeEventListener('abort', abort); socket.destroy();
      if (error) fail(error); else done(answer!);
    };
    const abort = () => settle(new Error('Workspace request aborted'));
    const timer = setTimeout(() => settle(new Error(`giv did not answer ${String(body.op)} in ${timeoutMs / 1000} s`)), timeoutMs);
    timer.unref(); signal?.addEventListener('abort', abort, { once: true });
    if (signal?.aborted) abort();
    socket.setEncoding('utf8');
    socket.once('connect', () => socket.write(JSON.stringify(body) + '\n'));
    socket.on('data', (chunk: string) => {
      text += chunk;
      const end = text.indexOf('\n');
      if (end < 0) return;
      try { settle(undefined, JSON.parse(text.slice(0, end)) as Answer); } catch { settle(new Error('giv answered what is not JSON')); }
    });
    socket.once('error', error => settle(error));
    socket.once('close', () => settle(new Error('giv closed the connection without an answer')));
  });
}

function listening(control: string): Promise<boolean> {
  return new Promise(done => {
    const socket = createConnection(control);
    const settle = (found: boolean) => { clearTimeout(timer); socket.destroy(); done(found); };
    const timer = setTimeout(() => settle(false), 10_000);
    timer.unref();
    socket.once('connect', () => settle(true));
    socket.once('error', () => settle(false));
  });
}

async function endDaemon(child: ChildProcess): Promise<void> {
  if (child.pid === undefined || child.exitCode !== null || child.signalCode !== null) return;
  const gone = new Promise<void>(done => child.once('exit', () => done()));
  child.kill('SIGTERM');
  if (await Promise.race([gone.then(() => true), pause(END_GRACE_MS).then(() => false)])) return;
  child.kill('SIGKILL');
  await Promise.race([gone, pause(END_KILL_MS)]);
}

async function waitForDaemon(child: ChildProcess, control: string, logPath: string, mount: string, timeoutMs = START_TIMEOUT_MS): Promise<void> {
  let ended: string | undefined;
  let exited = false;
  child.once('error', error => { ended ??= error.message; });
  child.once('exit', (code, killedBy) => { exited = true; ended ??= killedBy ? `killed by ${killedBy}` : `exit code ${code}`; });
  for (const until = Date.now() + timeoutMs; Date.now() < until; await pause(50)) {
    if (await listening(control)) return;
    if (ended !== undefined) break;
  }
  const why = ended ?? 'it did not start listening';
  if (!exited) await endDaemon(child);
  const said = (await readFile(logPath, 'utf8').catch(() => '')).trim().split('\n').slice(-6).join('\n').slice(-1200);
  throw new Error(`giv could not serve ${mount} (${why}): ${said || 'it logged nothing'}. It needs fusermount3 (package fuse3) on PATH.`);
}

const daemonEnv = (): NodeJS.ProcessEnv => ({ ...Object.fromEntries(['PATH', 'HOME', 'USER', 'LOGNAME', 'TMPDIR', 'LANG', 'LC_ALL', 'XDG_CONFIG_HOME', 'GIV_REAL_GIT', 'GIV_LATE_TIMES']
  .flatMap(name => process.env[name] === undefined ? [] : [[name, process.env[name]]])), RUST_BACKTRACE: '1' });

/**
 * Zero-`.git` CitC-style workspaces served by `giv` (`packages/giv`): each workspace is a FUSE directory whose base
 * tree is read directly from the repository's object database and `giv`'s append-only pack slab (0 loose objects),
 * with an isolated upper overlay for edits and build artifacts and a Tier-2 read-only `git` shim on worker `PATH`.
 */
export class GivMounts {
  private readonly places = new Map<string, Promise<Place>>();
  private readonly starting = new Map<string, Promise<void>>();
  private readonly stopping = new Map<string, Promise<void>>();
  private readonly users = new Map<string, number>();
  private usable?: Promise<void>;
  private watch?: NodeJS.Timeout;
  private live?: () => ReadonlySet<string>;
  private closed = false;

  constructor(
    private readonly directory: string,
    private readonly processes: WorkflowProcesses,
    private readonly stateRoot: () => string | undefined = () => undefined,
    private readonly repoRoot: () => string | undefined = () => undefined,
  ) {}

  private key(ws: Pick<GivOwner, 'commonDir'>): string { return workflowDigest(ws.commonDir).slice(0, 16); }
  private mount(ws: Mounted, directory = resolve(this.directory)): string {
    return join(directory, ws.workflowId, `giv-${this.key(ws)}`);
  }
  path(ws: GivOwner, directory?: string): string { return join(this.mount(ws, directory), ws.id); }
  private state(ws: Mounted): string {
    const root = this.stateRoot();
    return root ? join(resolve(root), ws.workflowId, `giv-${this.key(ws)}`, 'state') : `${this.mount(ws)}.state`;
  }
  private repo(ws: Mounted): string {
    const root = this.repoRoot() ?? this.stateRoot();
    return root ? join(resolve(root), ws.workflowId, `giv-${this.key(ws)}`, 'repo') : `${this.mount(ws)}.giv`;
  }

  available(): Promise<void> {
    return this.usable ??= (async () => {
      if (process.platform !== 'linux') throw new Error('they need Linux');
      const binary = command();
      if (binary.includes('/') && !await exists(binary)) throw new Error(`${binary} does not exist`);
      if (!await exists('/dev/fuse')) throw new Error('/dev/fuse is missing');
      const helpers = (process.env.PATH ?? '').split(delimiter).filter(Boolean).flatMap(dir => [join(dir, 'fusermount3'), join(dir, 'fusermount')]);
      if (!(await Promise.all(helpers.map(exists))).some(Boolean)) throw new Error('fusermount3 (package fuse3) is not on PATH');
    })().catch(error => {
      this.usable = undefined;
      throw new Error(`giv workspaces are unavailable here: ${error instanceof Error ? error.message : String(error)}`);
    });
  }

  /** Verifies that `commit` in `repoPath` satisfies giv admission rules (no submodules, tracked symlinks, or LFS/ident/eol filters). */
  async checkAdmission(repoPath: string, commit: string, signal: AbortSignal): Promise<void> {
    await this.available();
    const res = await workspaceCommand(command(), ['check-git', '--ref', commit, repoPath], repoPath, signal, 120_000, daemonEnv(), this.processes, { keep: 'tail' });
    if (res.code) throw new Error(`giv admission check failed: ${(res.stderr || res.stdout).trim().slice(0, 1200)}`);
  }

  /** Environment overlay for workers and checks running in a giv workspace (Tier-2 read-only `git` shim + `giv` CLI on PATH). */
  workerEnv(basePath = process.env.PATH ?? ''): Record<string, string> {
    const bin = command();
    const binDir = dirname(bin);
    let shimDir = process.env.WORKFLOW_GIV_SHIM_DIR;
    if (!shimDir || !existsSync(join(shimDir, 'git'))) {
      const sibling = join(binDir, 'giv-shim');
      const alt = join(binDir, 'shim');
      if (existsSync(join(sibling, 'git'))) shimDir = sibling;
      else if (existsSync(join(alt, 'git'))) shimDir = alt;
      else {
        shimDir = join(tmpdir(), `bridge-giv-${userInfo().uid}`, 'shim');
        mkdirSync(shimDir, { recursive: true, mode: 0o700 });
        const link = join(shimDir, 'git');
        try { rmSync(link, { force: true }); symlinkSync(bin, link); } catch { /* raced with another worker */ }
      }
    }
    const realGit = findRealGit();
    const prefix = [shimDir, binDir].filter(Boolean).join(delimiter);
    return {
      PATH: basePath ? `${prefix}${delimiter}${basePath}` : prefix,
      ...(realGit ? { GIV_REAL_GIT: realGit } : {}),
    };
  }

  private place(ws: Mounted): Promise<Place> {
    const mount = this.mount(ws);
    const known = this.places.get(mount);
    if (known) return known;
    const found = (async (): Promise<Place> => {
      const record = `${mount}.json`;
      let kept: { repo?: unknown; state?: unknown; control?: unknown; workerControl?: unknown } = {};
      try { kept = JSON.parse(await readFile(record, 'utf8')) as typeof kept; } catch { /* first use */ }
      let { repo, state, control, workerControl } = kept;
      if (typeof repo !== 'string' || typeof state !== 'string' || typeof control !== 'string' || typeof workerControl !== 'string') {
        const sockHash = createHash('sha256').update(mount).digest('hex').slice(0, 32);
        const sockDir = join(tmpdir(), `bridge-giv-${userInfo().uid}`);
        repo = typeof repo === 'string' ? repo : this.repo(ws);
        state = typeof state === 'string' ? state : this.state(ws);
        control = typeof control === 'string' ? control : join(sockDir, `${sockHash}.sock`);
        workerControl = typeof workerControl === 'string'
          ? workerControl
          : (control as string).endsWith('.sock')
            ? `${(control as string).slice(0, -5)}.worker.sock`
            : `${control as string}.worker`;
        await mkdir(dirname(record), { recursive: true, mode: 0o700 });
        await writeFile(`${record}.${process.pid}`, JSON.stringify({ repo, state, control, workerControl }) + '\n', { mode: 0o600 });
        await rename(`${record}.${process.pid}`, record);
      }
      return {
        mount,
        repo: repo as string,
        state: state as string,
        control: control as string,
        workerControl: workerControl as string,
        log: `${mount}.log`,
        record,
        of: { workflowId: ws.workflowId, commonDir: ws.commonDir },
      };
    })().catch(error => { this.places.delete(mount); throw error; });
    this.places.set(mount, found);
    if (!this.closed) (this.watch ??= setInterval(() => { void this.look(); }, WATCH_MS)).unref();
    return found;
  }

  private async look(): Promise<void> {
    const live = this.live?.();
    for (const [mount, found] of [...this.places]) {
      const place = await found.catch(() => undefined);
      if (!place || this.closed || this.users.has(mount) || this.stopping.has(mount) || live && !live.has(place.of.workflowId)) continue;
      if (!await exists(place.record)) { if (this.places.get(mount) === found) this.places.delete(mount); continue; }
      await this.served(place.of, async () => undefined).catch(() => undefined);
    }
  }

  know(ws: Mounted): void {
    void exists(`${this.mount(ws)}.json`).then(served => served && !this.closed ? this.place(ws) : undefined).catch(() => undefined);
  }
  tend(live: () => ReadonlySet<string>): void { this.live = live; }
  close(): void { this.closed = true; clearInterval(this.watch); }

  private async served<T>(ws: Mounted, work: (place: Place) => Promise<T>, seedCommit?: string): Promise<T> {
    let place = await this.place(ws);
    this.users.set(place.mount, (this.users.get(place.mount) ?? 0) + 1);
    try {
      const stopping = this.stopping.get(place.mount);
      if (stopping) { await stopping; place = await this.place(ws); }
      if (!await listening(place.control)) {
        let start = this.starting.get(place.mount);
        if (!start) {
          start = this.start(place, ws.commonDir, seedCommit).finally(() => { if (this.starting.get(place.mount) === start) this.starting.delete(place.mount); });
          this.starting.set(place.mount, start);
        }
        await start;
      }
      return await work(place);
    } finally {
      const left = this.users.get(place.mount)! - 1;
      if (left) this.users.set(place.mount, left); else this.users.delete(place.mount);
    }
  }

  private async start(place: Place, commonDir: string, seedCommit?: string): Promise<void> {
    await this.available();
    for (const dir of [dirname(place.mount), dirname(place.repo), dirname(place.state), dirname(place.control), dirname(place.workerControl)]) {
      await mkdir(dir, { recursive: true, mode: 0o700 });
    }
    const holds = await stat(dirname(place.control));
    if (holds.uid !== userInfo().uid || holds.mode & 0o022) throw new Error(`${dirname(place.control)} is not a directory only this user can write to`);
    if (!await exists(join(place.repo, 'config.json'))) {
      const init = await workspaceCommand(command(), ['init', '--from-git', commonDir, '--ref', seedCommit ?? 'HEAD', '--skip-admission', place.repo],
        '/', new AbortController().signal, 120_000, daemonEnv(), this.processes, { keep: 'tail' });
      if (init.code) throw new Error(`giv init failed for ${place.repo}: ${(init.stderr || init.stdout).trim().slice(0, 1200)}`);
    }
    await mkdir(place.mount, { mode: 0o700 }).catch(() => undefined);
    const log = openSync(place.log, 'a', 0o600);
    const gcInterval = process.env.WORKFLOW_GIV_GC_INTERVAL_SECS ?? '300';
    const snapTtl = process.env.WORKFLOW_GIV_SNAPSHOT_TTL_SECS ?? '86400';
    const keepSnaps = process.env.WORKFLOW_GIV_KEEP_SNAPSHOTS ?? '256';
    const compactGrace = process.env.WORKFLOW_GIV_COMPACT_GRACE_SECS ?? '3600';
    const maxRssMb = process.env.WORKFLOW_GIV_MAX_RSS_MB;
    const daemonArgs = [
      'daemon',
      '--repo', place.repo,
      '--state', place.state,
      '--control', place.control,
      '--worker-control', place.workerControl,
      '--gc-interval-secs', gcInterval,
      '--snapshot-ttl-secs', snapTtl,
      '--keep-snapshots', keepSnaps,
      '--compact-grace-secs', compactGrace,
      ...(maxRssMb ? ['--max-rss-mb', maxRssMb] : []),
      place.mount,
    ];
    let child: ChildProcess;
    try {
      child = this.processes.spawn(
        command(),
        daemonArgs,
        { cwd: '/', env: daemonEnv(), detached: true, shell: false, windowsHide: true, stdio: ['ignore', log, log] },
      );
      child.unref();
    } finally { closeSync(log); }
    await waitForDaemon(child, place.control, place.log, place.mount);
  }

  private async call(place: Place, body: Record<string, unknown>, signal?: AbortSignal): Promise<Answer> {
    const answer = await request(place.control, body, signal);
    if (answer.ok !== true) throw new Error(`giv ${String(body.op)} failed: ${String(answer.error ?? 'no reason given').slice(0, 1200)}`);
    return answer;
  }

  private async listed(place: Place, ws: GivOwner): Promise<{ name: string; base: string; root?: string } | undefined> {
    return (await this.call(place, { op: 'ws_list' })).workspaces?.find(entry => entry.name === ws.id);
  }

  async serve(ws: GivOwner): Promise<void> {
    await this.served(ws, async place => {
      if (!await this.listed(place, ws)) throw new Error(`giv has no workspace ${ws.id}; its files were under ${place.state}`);
    });
  }

  has(ws: GivOwner): Promise<boolean> { return this.served(ws, async place => Boolean(await this.listed(place, ws))); }
  used(ws: Mounted): Promise<boolean> { return exists(`${this.mount(ws)}.json`); }

  async create(ws: GivOwner, commit: string, signal: AbortSignal, readonly = false): Promise<void> {
    await this.served(ws, async place => {
      if (await this.listed(place, ws)) await this.call(place, { op: 'ws_remove', name: ws.id }, signal);
      await this.call(place, { op: 'ws_create', name: ws.id, base: commit, readonly }, signal);
    }, commit);
  }

  /** Mounts an immutable `snap_id` directly as a workspace (read-only by default, or local scratch overlay when `readonly=false`). */
  async createFromSnapshot(ws: GivOwner, snapshotId: string, signal: AbortSignal, readonly = true): Promise<void> {
    await this.served(ws, async place => {
      if (await this.listed(place, ws)) await this.call(place, { op: 'ws_remove', name: ws.id }, signal);
      await this.call(place, { op: 'ws_create', name: ws.id, snapshot: snapshotId, readonly, scratch: !readonly }, signal);
    });
  }

  /** Captures an immutable CitC-style `snap_id` for `ws` (even with uncommitted edits) and returns its shareable coordinates. */
  async snapshot(ws: GivOwner, signal: AbortSignal, label?: string): Promise<{ snapshotId: string; repoPath: string; baseCommit: string; treeOid: string; changedFiles: string[] }> {
    return this.served(ws, async place => {
      const ans = await this.call(place, { op: 'ws_snap', name: ws.id, ...(label ? { label } : {}), compute_tree: true }, signal);
      const snap = ans.snapshot;
      if (!snap?.id || !snap.base_commit || !snap.tree_oid) throw new Error(`giv ws_snap returned incomplete snapshot for ${ws.id}`);
      const changedFiles = (snap.changes ?? []).map(c => c.path).filter((p): p is string => typeof p === 'string');
      return { snapshotId: snap.id, repoPath: place.repo, baseCommit: snap.base_commit, treeOid: snap.tree_oid, changedFiles };
    });
  }

  /** Takes an instant snapshot of `ws` and builds the check environment (`GIV_REPO`, `GIV_SNAPSHOT_ID`, `GIV_TREE_OID`, `GIV_COMMIT_OID` + git shim PATH). */
  async checkEnvFor(ws: GivOwner, signal: AbortSignal, label: string): Promise<{ env: Record<string, string>; snapshotId: string; repoPath: string; baseCommit: string; treeOid: string }> {
    const snap = await this.snapshot(ws, signal, label);
    return {
      ...snap,
      env: {
        ...this.workerEnv(),
        GIV_REPO: snap.repoPath,
        GIV_SNAPSHOT_ID: snap.snapshotId,
        GIV_TREE_OID: snap.treeOid,
        GIV_COMMIT_OID: snap.baseCommit,
      },
    };
  }

  /** Atomically records a content-addressed observation in `<repo>/meta/obs/` for `(tree_oid, target)`. */
  async obsRecord(ws: GivOwner, rec: { snapshot?: string; tree?: string; target: string; status: 'pass' | 'fail'; durationMs: number; meta?: Record<string, unknown> }, signal: AbortSignal): Promise<void> {
    await this.served(ws, async place => {
      await this.call(place, {
        op: 'obs_record',
        ...(rec.snapshot ? { snapshot: rec.snapshot } : {}),
        ...(rec.tree ? { tree: rec.tree } : {}),
        target: rec.target,
        status: rec.status,
        duration_ms: Math.max(0, Math.round(rec.durationMs)),
        ...(rec.meta ? { meta: rec.meta } : {}),
      }, signal);
    });
  }

  async status(ws: GivOwner, signal: AbortSignal): Promise<{ base: string; root: string; entries: Array<{ path: string; kind: string }> }> {
    return this.served(ws, async place => {
      const ans = await this.call(place, { op: 'ws_status', name: ws.id }, signal);
      if (typeof ans.base !== 'string' || typeof ans.root !== 'string') throw new Error(`giv ws_status returned invalid base/root for ${ws.id}`);
      return { base: ans.base, root: ans.root, entries: ans.entries ?? [] };
    });
  }

  async move(ws: GivOwner, commit: string, signal: AbortSignal, cleanUntracked = false): Promise<void> {
    await this.served(ws, async place => {
      await this.call(place, { op: 'ws_sync', name: ws.id, target: commit, mode: 'reset', clean_untracked: cleanUntracked }, signal);
    });
  }

  async commit(ws: GivOwner, message: string, signal: AbortSignal, author?: string): Promise<{ changeId: string; commitOid: string; treeOid: string }> {
    return this.served(ws, async place => {
      const ans = await this.call(place, { op: 'ws_commit', name: ws.id, message, ...(author ? { author } : {}) }, signal);
      return { changeId: String(ans.change_id ?? ''), commitOid: String(ans.commit_oid ?? ''), treeOid: String(ans.tree_oid ?? '') };
    });
  }

  async exportCommit(ws: GivOwner, commit: string, dstRef: string, signal: AbortSignal): Promise<void> {
    await this.served(ws, async place => {
      await this.call(place, { op: 'export_git', git_path: ws.commonDir, commit, dst_ref: dstRef }, signal);
    });
  }

  /** Streams only missing commits/trees/blobs into `ws.commonDir/objects/pack/` via ONE Git Packfile v2 (0 loose objects, no ref update). */
  async exportObjects(ws: Mounted, commit: string, signal: AbortSignal): Promise<void> {
    await this.served(ws, async place => {
      await this.call(place, { op: 'export_git', git_path: ws.commonDir, commit, objects_only: true }, signal);
    });
  }

  async isAncestor(ws: Mounted, older: string, newer: string, signal: AbortSignal): Promise<boolean> {
    return this.served(ws, async place => {
      try {
        const ans = await this.call(place, { op: 'merge_base', a: older, b: newer, is_ancestor: true }, signal);
        return Boolean(ans.is_ancestor);
      } catch {
        return false;
      }
    });
  }

  async mergeBase(ws: Mounted, a: string, b: string, signal: AbortSignal): Promise<string | undefined> {
    return this.served(ws, async place => {
      try {
        const ans = await this.call(place, { op: 'merge_base', a, b }, signal);
        return typeof ans.merge_base === 'string' ? ans.merge_base : undefined;
      } catch {
        return undefined;
      }
    });
  }

  async hasCommit(ws: Mounted, rev: string, signal: AbortSignal): Promise<boolean> {
    return this.served(ws, async place => {
      try {
        const ans = await this.call(place, { op: 'cat_file', spec: `${rev}^{commit}` }, signal);
        return ans.kind === 'commit';
      } catch {
        return false;
      }
    });
  }

  async revListCount(ws: Mounted, base: string, head: string, signal: AbortSignal): Promise<number> {
    return this.served(ws, async place => {
      const ans = await this.call(place, { op: 'rev_list', rev: head, stop: base, count_only: true }, signal);
      return Number(ans.count ?? 0);
    });
  }

  async diffNames(ws: Mounted, revA: string, revB: string, signal: AbortSignal): Promise<string[]> {
    return this.served(ws, async place => {
      const ans = await this.call(place, { op: 'diff', rev_a: revA, rev_b: revB, mode: 'name_only' }, signal);
      return (ans.entries ?? []).map(entry => entry.path);
    });
  }

  /** Replays linear commits `base..head` onto `onto` purely inside givd's pack-only slab (0 loose objects, 0 git subprocesses). */
  async graft(ws: Mounted, onto: string, base: string, head: string, signal: AbortSignal): Promise<{ head: string } | { conflict: string } | undefined> {
    return this.served(ws, async place => {
      const ans = await this.call(place, { op: 'graft', onto, base, head }, signal);
      if (ans.linear === false) return undefined;
      if (typeof ans.conflict === 'string') return { conflict: ans.conflict };
      if (typeof ans.head === 'string') return { head: ans.head };
      throw new Error(`giv graft returned unexpected payload for ${base}..${head}`);
    });
  }

  async setRef(ws: Mounted, name: string, oid: string, signal: AbortSignal): Promise<void> {
    await this.served(ws, async place => {
      await this.call(place, { op: 'ref_set', name, oid }, signal);
    });
  }

  async deleteRef(ws: Mounted, name: string, signal: AbortSignal): Promise<void> {
    await this.served(ws, async place => {
      await this.call(place, { op: 'ref_del', name }, signal);
    });
  }

  async listRefs(ws: Mounted, signal: AbortSignal): Promise<Record<string, string>> {
    return this.served(ws, async place => {
      const ans = await this.call(place, { op: 'refs' }, signal);
      return (ans.refs as Record<string, string> | undefined) ?? {};
    });
  }

  async remove(ws: GivOwner, signal: AbortSignal): Promise<void> {
    const place = await this.served(ws, async place => {
      if (await this.listed(place, ws)) await this.call(place, { op: 'ws_remove', name: ws.id }, signal);
      return place;
    });
    await this.retire(place);
  }

  private async retire(place: Place): Promise<void> {
    if (this.users.has(place.mount) || this.stopping.has(place.mount)) return;
    const stop = (async () => {
      const left = await request(place.control, { op: 'ws_list' }, undefined, 10_000).then(answer => answer.workspaces?.length ?? 0, () => undefined);
      if (left !== 0) return;
      await request(place.control, { op: 'shutdown' }, undefined, STOP_TIMEOUT_MS).catch(() => undefined);
      for (const until = Date.now() + STOP_TIMEOUT_MS; Date.now() < until && await listening(place.control); await pause(50));
      if (await listening(place.control)) return;
      this.places.delete(place.mount);
      await rmdir(place.mount).catch(() => undefined);
      if (place.state === this.state(place.of)) await rm(place.state, { recursive: true, force: true, maxRetries: 3 }).catch(() => undefined);
      if (place.repo === this.repo(place.of)) await rm(place.repo, { recursive: true, force: true, maxRetries: 3 }).catch(() => undefined);
      const stateParent = dirname(place.state);
      if (stateParent !== dirname(place.mount)) await rmdir(stateParent).catch(() => undefined);
      const repoParent = dirname(place.repo);
      if (repoParent !== stateParent && repoParent !== dirname(place.mount)) await rmdir(repoParent).catch(() => undefined);
      for (const file of [place.record, place.log]) await rm(file, { force: true }).catch(() => undefined);
    })().finally(() => { if (this.stopping.get(place.mount) === stop) this.stopping.delete(place.mount); });
    this.stopping.set(place.mount, stop);
    await stop;
  }
}
