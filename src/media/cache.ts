import { createHash } from 'node:crypto';
import { appendFileSync, createReadStream, readFileSync } from 'node:fs';
import { mkdir, readdir, rename, rm, stat } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import type { LarkChannel, ResourceDescriptor } from '@larksuite/channel';
import { activeRunHostFileDirs, runHostFilesDir } from '../agent/run-host';
import { paths } from '../config/paths';
import { log } from '../core/logger';
import {
  normalizeAttachments,
  safeExtensionForMime,
  type AttachmentCandidate,
  type AttachmentKind,
  type AttachmentPolicyOptions,
  type NormalizedAttachment,
} from './attachment';

export type LocalAttachment = NormalizedAttachment;

export interface MediaResolveOptions extends Partial<AttachmentPolicyOptions> {
  cacheMaxBytes?: number;
}

export interface ResourceRequest {
  messageId: string;
  resource: ResourceDescriptor;
}

/**
 * User-identity downloader (see `channels/lark/user-read.ts`). Structural so
 * the media layer doesn't depend on the Lark channel layer.
 */
export interface MediaUserReads {
  downloadResource(
    messageId: string,
    fileKey: string,
    type: 'image' | 'file',
    destPath: string,
  ): Promise<{ contentType?: string }>;
}

// A replacement channel can share a cache with a turn still draining on the old one.
const readers = new Map<string, number>();
const removing = new Map<string, Promise<void>>();

const HOST_MEDIA = 'media-paths.jsonl';
let hostedReleases = 0;

export class MediaLease {
  private readonly paths = new Set<string>();
  private closed = false;

  constructor(private readonly hostKey?: string) {}

  hold(path: string): Promise<void> | undefined {
    if (this.closed || this.paths.has(path)) return;
    // The host can keep using the exact prompt path after shutdown, even
    // when a replacement channel cannot download the resource again.
    if (this.hostKey) {
      appendFileSync(join(runHostFilesDir(this.hostKey), HOST_MEDIA), `${JSON.stringify(path)}\n`, { mode: 0o600 });
    }
    this.paths.add(path);
    readers.set(path, (readers.get(path) ?? 0) + 1);
    // Eviction may already have started. Wait before looking up or publishing
    // a cache hit so the old unlink cannot remove the newly leased file.
    return removing.get(path);
  }

  release(): void {
    if (this.hostKey && this.paths.size) hostedReleases++;
    this.closed = true;
    for (const path of this.paths) {
      const count = readers.get(path)!;
      if (count === 1) readers.delete(path);
      else readers.set(path, count - 1);
    }
    this.paths.clear();
  }
}

// Snapshot host leases lazily once per collection pass. Refresh if a local
// lease handed ownership to its host while the collector awaited another file.
function evictionPass() {
  let observed = -1;
  const hosted = new Set<string>();
  let uncertain = false;
  return async (path: string): Promise<boolean> => {
    if (uncertain || readers.has(path) || removing.has(path)) return false;
    if (observed !== hostedReleases) {
      observed = hostedReleases;
      try {
        for (const dir of activeRunHostFileDirs()) {
          let lines: string;
          try { lines = readFileSync(join(dir, HOST_MEDIA), 'utf8'); }
          catch (error) {
            if ((error as NodeJS.ErrnoException).code === 'ENOENT') continue;
            throw error;
          }
          for (const line of lines.split('\n')) if (line) hosted.add(JSON.parse(line) as string);
        }
      } catch (error) {
        uncertain = true;
        log.fail('media', error, { step: 'read-host-leases' });
        return false;
      }
    }
    if (hosted.has(path)) return false;
    const deletion = rm(path, { force: true });
    removing.set(path, deletion);
    try {
      await deletion;
      return true;
    } finally {
      removing.delete(path);
    }
  };
}

export class MediaCache {
  private readonly channel: LarkChannel;
  private readonly rootDir: string;
  private readonly userReads?: MediaUserReads;

  constructor(channel: LarkChannel, rootDir: string = paths.mediaDir, userReads?: MediaUserReads) {
    this.channel = channel;
    this.rootDir = resolve(rootDir);
    this.userReads = userReads;
  }

  async resolve(
    items: ResourceRequest[],
    options: MediaResolveOptions = {},
    lease?: MediaLease,
  ): Promise<LocalAttachment[]> {
    if (items.length === 0) return [];
    await mkdir(this.rootDir, { recursive: true });

    // Reserve each file as soon as it is published, including while the next
    // item downloads. Only accepted files transfer to the turn's lease.
    const resolving = new MediaLease();
    const accepted = lease ?? new MediaLease();
    const candidates: AttachmentCandidate[] = [];
    const createdPaths = new Set<string>();
    try {
      for (const item of items) {
        try {
          const resolved = await this.resolveOne(item, resolving);
          if (resolved) {
            candidates.push(resolved.candidate);
            if (resolved.created) createdPaths.add(resolved.candidate.absPath);
          }
        } catch (err) {
          log.fail('media', err, { fileKey: item.resource.fileKey });
          candidates.push({
            kind: item.resource.type, source: 'lark', sourceMessageId: item.messageId,
            sourceFileKey: item.resource.fileKey, downloadFailed: true,
            absPath: '', mime: '', hash: '', size: 0,
          });
        }
      }
      const normalized = normalizeAttachments(candidates, options);
      for (const attachment of normalized) {
        if (attachment.decision === 'accepted') accepted.hold(attachment.absPath);
      }
      resolving.release();
      await removeRejectedResolvedFiles(normalized, createdPaths);
      if (typeof options.cacheMaxBytes === 'number') {
        await enforceCacheMaxBytes(this.rootDir, options.cacheMaxBytes);
      }
      return normalized;
    } finally {
      resolving.release();
      if (!lease) accepted.release();
    }
  }

  /**
   * User identity first (it carries the IM read scopes the app may have lost),
   * then the app identity. A user-token failure of any kind is non-fatal: the
   * attachment is still attempted the old way.
   */
  private async downloadResource(
    messageId: string,
    fileKey: string,
    type: 'image' | 'file',
    destPath: string,
  ): Promise<{ contentType?: string }> {
    if (this.userReads) {
      try {
        return await this.userReads.downloadResource(messageId, fileKey, type, destPath);
      } catch (err) {
        log.warn('media', 'user-download-failed', {
          fileKey,
          err: err instanceof Error ? err.message : String(err),
        });
        // A half-written file must not be mistaken for the tenant-identity one.
        await rm(destPath, { force: true }).catch(() => undefined);
      }
    }
    return this.channel.downloadResourceToFile(messageId, fileKey, type, destPath);
  }

  private async resolveOne(item: ResourceRequest, resolving: MediaLease): Promise<{ candidate: AttachmentCandidate; created: boolean } | null> {
    const { messageId, resource: r } = item;
    if (r.type === 'sticker') {
      log.info('media', 'skip', { reason: 'sticker', fileKey: r.fileKey });
      return null;
    }
    const tmpPath = join(
      this.rootDir,
      `.tmp-${process.pid}-${Date.now()}-${Math.random().toString(36).slice(2)}`,
    );

    await resolving.hold(tmpPath);
    try {
      return await this.downloadAndPublish(messageId, r, r.type, tmpPath, resolving);
    } finally {
      await rm(tmpPath, { force: true });
    }
  }

  private async downloadAndPublish(
    messageId: string, r: ResourceDescriptor, kind: AttachmentKind, tmpPath: string, resolving: MediaLease,
  ) {
    // downloadResourceToFile hits im.v1.messageResource.get under the hood —
    // the endpoint required for resources that arrived in user messages. It
    // maps image resources to 'image' and everything else (file/audio/video)
    // to 'file'. We stream straight to disk (not via a full Buffer) because the
    // size limit is only enforced after download: a large attachment would
    // otherwise sit entirely in the JS heap before being rejected. It returns
    // the server content-type so we can pick an accurate extension, falling
    // back to defaultMime(kind) when absent.
    const resourceType = r.type === 'image' ? 'image' : 'file';
    const { contentType } = await this.downloadResource(messageId, r.fileKey, resourceType, tmpPath);

    const tmpStat = await stat(tmpPath);
    const hash = await hashFile(tmpPath);
    const mime = contentType ?? defaultMime(kind);
    const ext = safeExtensionForMime(mime);
    const absPath = join(this.rootDir, `${hash}.${ext}`);
    await resolving.hold(absPath);
    let created = false;
    try {
      await stat(absPath);
      log.info('media', 'cache-hit', { path: absPath });
    } catch {
      await rename(tmpPath, absPath);
      created = true;
    }
    const candidate: AttachmentCandidate = {
      absPath,
      kind,
      size: tmpStat.size,
      mime,
      hash,
      source: 'lark',
      sourceMessageId: messageId,
      sourceFileKey: r.fileKey,
      ...(r.fileName ? { originalName: r.fileName } : {}),
    };
    log.info('media', 'downloaded', {
      path: candidate.absPath,
      size: candidate.size,
    });
    return { candidate, created };
  }
}

/** Delete files under the media cache whose mtime is older than maxAgeMs. */
export async function gcMediaCache(
  maxAgeMs: number,
  root: string = paths.mediaDir,
): Promise<void> {
  try {
    await stat(root);
  } catch {
    return;
  }
  const cutoff = Date.now() - maxAgeMs;
  const evict = evictionPass();
  let removed = 0;
  const files = await listFiles(resolve(root));
  for (const p of files) {
    try {
      const st = await stat(p);
      if (st.isFile() && st.mtimeMs < cutoff && await evict(p)) {
        removed++;
      }
    } catch {
      /* skip */
    }
  }
  if (removed > 0) log.info('media', 'gc', { removed });
}

function defaultMime(kind: AttachmentKind): string {
  switch (kind) {
    case 'image':
      return 'image/png';
    case 'audio':
      return 'audio/ogg';
    case 'video':
      return 'video/mp4';
    default:
      return 'application/octet-stream';
  }
}

async function listFiles(root: string): Promise<string[]> {
  const out: string[] = [];
  const entries = await readdir(root, { withFileTypes: true }).catch(() => []);
  for (const entry of entries) {
    const full = join(root, entry.name);
    if (entry.isDirectory()) {
      out.push(...await listFiles(full));
    } else if (entry.isFile()) {
      out.push(full);
    }
  }
  return out;
}

async function hashFile(path: string): Promise<string> {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) {
    hash.update(chunk);
  }
  return hash.digest('hex');
}

async function enforceCacheMaxBytes(
  root: string,
  maxBytes: number,
): Promise<void> {
  if (!Number.isFinite(maxBytes) || maxBytes <= 0) return;
  const files = (await Promise.all(
    (await listFiles(root)).map(async (path) => {
      const fileStat = await stat(path).catch((err: NodeJS.ErrnoException) => {
        if (err.code !== 'ENOENT') throw err;
      });
      if (!fileStat) return;
      return { path, size: fileStat.size, mtimeMs: fileStat.mtimeMs };
    }),
  )).filter(file => file !== undefined);
  const evict = evictionPass();
  let total = files.reduce((sum, file) => sum + file.size, 0);
  for (const file of files.sort((a, b) => a.mtimeMs - b.mtimeMs)) {
    if (total <= maxBytes) break;
    if (await evict(file.path)) total -= file.size;
  }
}

async function removeRejectedResolvedFiles(
  attachments: readonly NormalizedAttachment[],
  createdPaths: ReadonlySet<string>,
): Promise<void> {
  const acceptedPaths = new Set(
    attachments
      .filter((attachment) => attachment.decision === 'accepted')
      .map((attachment) => attachment.absPath),
  );
  const rejectedNewPaths = new Set(
    attachments
      .filter((attachment) => attachment.decision !== 'accepted' && createdPaths.has(attachment.absPath))
      .map((attachment) => attachment.absPath),
  );
  await Promise.all(
    [...rejectedNewPaths]
      .filter((path) => !acceptedPaths.has(path))
      .map(evictionPass()),
  );
}
