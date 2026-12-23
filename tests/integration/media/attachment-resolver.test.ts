import { readFile, readdir, rm, stat, utimes } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { basename, join } from 'node:path';
import { createHash } from 'node:crypto';
import { mkdir, mkdtemp, writeFile } from 'node:fs/promises';
import { afterEach, describe, expect, it } from 'vitest';
import { newRunHostKey, removeRunHost } from '../../../src/agent/run-host';
import { isolateRunHosts } from '../../helpers/run-hosts';
import { gcMediaCache, MediaCache, MediaLease } from '../../../src/media/cache.js';

const cleanups: Array<() => Promise<void>> = [];

describe('hash media attachment resolver', () => {
  afterEach(async () => {
    await Promise.all(cleanups.splice(0).map((cleanup) => cleanup()));
  });

  it('downloads message resources into content-hash paths without original names or file keys', async () => {
    const root = await tempDir();
    const bytes = Buffer.from('image-bytes');
    const cache = new MediaCache(fakeChannel(bytes), root);

    const [attachment] = await cache.resolve([
      {
        messageId: 'om_1',
        resource: {
          type: 'image',
          fileKey: 'img_secret_key',
          fileName: 'private name.png',
        } as never,
      },
    ]);

    const hash = createHash('sha256').update(bytes).digest('hex');
    expect(attachment).toMatchObject({
      absPath: join(root, `${hash}.png`),
      path: join(root, `${hash}.png`),
      hash,
      mime: 'image/png',
      sourceMessageId: 'om_1',
      sourceFileKey: 'img_secret_key',
      originalName: 'private name.png',
      decision: 'accepted',
    });
    expect(basename(attachment!.absPath)).not.toContain('img_secret_key');
    expect(basename(attachment!.absPath)).not.toContain('private');
    expect(await readFile(attachment!.absPath, 'utf8')).toBe('image-bytes');
  });

  it('hashes downloaded resources without reading the full file into memory', async () => {
    const source = await readFile(new URL('../../../src/media/cache.ts', import.meta.url), 'utf8');

    expect(source).not.toContain('readFile(tmpPath)');
    expect(source).toContain('createReadStream(path)');
  });

  it('garbage-collects old cache files by TTL', async () => {
    const root = await tempDir();
    const oldPath = join(root, 'old.bin');
    const freshPath = join(root, 'fresh.bin');
    await writeFile(oldPath, 'old');
    await writeFile(freshPath, 'fresh');
    const oldTime = new Date(Date.now() - 10_000);
    await utimes(oldPath, oldTime, oldTime);

    await gcMediaCache(1_000, root);

    const files = await readdir(root);
    expect(files).toEqual(['fresh.bin']);
    expect((await stat(freshPath)).isFile()).toBe(true);
  });

  it('enforces cacheMaxBytes without deleting files from the current resolution', async () => {
    const root = await tempDir();
    const oldPath = join(root, 'old.bin');
    await writeFile(oldPath, 'old-cache-entry');
    const oldTime = new Date(Date.now() - 10_000);
    await utimes(oldPath, oldTime, oldTime);

    const bytes = Buffer.from('fresh-image');
    const cache = new MediaCache(fakeChannel(bytes), root);
    const [attachment] = await cache.resolve(
      [
        {
          messageId: 'om_1',
          resource: { type: 'image', fileKey: 'img_secret_key' } as never,
        },
      ],
      { cacheMaxBytes: bytes.length },
    );

    await expect(stat(oldPath)).rejects.toMatchObject({ code: 'ENOENT' });
    await expect(stat(attachment!.absPath)).resolves.toMatchObject({ size: bytes.length });
  });

  it('keeps identical paths leased across cache instances until the last holder releases', async () => {
    const root = await tempDir();
    const first = new MediaLease();
    const second = new MediaLease();
    const item = { messageId: 'om', resource: { type: 'image' as const, fileKey: 'img' } };
    const cache = () => new MediaCache(fakeChannel(Buffer.from('aaaaaaaa')), root);
    const [file] = await cache().resolve([item], {}, first);
    await cache().resolve([item], {}, second);
    await utimes(file!.absPath, 1, 1);
    first.release();
    first.release();
    await gcMediaCache(1000, root);
    expect(await readFile(file!.absPath, 'utf8')).toBe('aaaaaaaa');
    second.release();
    await gcMediaCache(1000, root);
    await expect(stat(file!.absPath)).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it('protects an agent’s original cache path across disconnect until its host exits', async () => {
    const root = await tempDir();
    const hosts = await tempDir();
    cleanups.push(isolateRunHosts(join(hosts, 'private')));
    const key = newRunHostKey();
    const dir = join(process.env.LARK_RUN_HOST_DIR!, key);
    const item = { messageId: 'om', resource: { type: 'image' as const, fileKey: 'img' } };
    const lease = new MediaLease(key);
    const media = new MediaCache(fakeChannel(Buffer.from('aaaaaaaa')), root);
    const [file] = await media.resolve([item], {}, lease);
    await mkdir(dir, { recursive: true });
    await writeFile(join(dir, 'host.json'), JSON.stringify({ childPid: process.pid }));
    lease.release();
    await utimes(file!.absPath, 1, 1);
    await new MediaCache(fakeChannel(Buffer.from('bbbbbbbb')), root).resolve([item], { cacheMaxBytes: 10 });
    await gcMediaCache(1000, root);
    expect(await readFile(file!.absPath, 'utf8')).toBe('aaaaaaaa');
    await writeFile(join(dir, 'exit.json'), JSON.stringify({ code: 0, signal: null }));
    await gcMediaCache(1000, root);
    await expect(stat(file!.absPath)).rejects.toMatchObject({ code: 'ENOENT' });
    removeRunHost(key);
  });

  it('protects a partial download from concurrent capacity and age collection', async () => {
    const root = await tempDir();
    let started!: (path: string) => void;
    const partial = new Promise<string>(resolve => { started = resolve; });
    let finish!: () => void;
    const gate = new Promise<void>(resolve => { finish = resolve; });
    const slow = new MediaCache({
      async downloadResourceToFile(_id: string, _key: string, _type: string, path: string) {
        await writeFile(path, 'aaaaaaaa');
        await utimes(path, 1, 1);
        started(path);
        await gate;
        return { contentType: 'image/png' };
      },
    } as never, root);
    const item = { messageId: 'om', resource: { type: 'image' as const, fileKey: 'img' } };
    const pending = slow.resolve([item]);
    const path = await partial;
    try {
      await new MediaCache(fakeChannel(Buffer.from('bbbbbbbb')), root).resolve([item], { cacheMaxBytes: 10 });
      await gcMediaCache(1000, root);
      expect(await readFile(path, 'utf8')).toBe('aaaaaaaa');
    } finally {
      finish();
      await pending;
    }
    expect((await pending)[0]?.decision).toBe('accepted');
  });

  it('preserves failed slots without using the accepted quota and retries with a clean app download', async () => {
    const root = await tempDir();
    const cache = new MediaCache({
      async downloadResourceToFile(_id: string, key: string, _type: string, path: string) {
        await writeFile(path, 'tenant', { flag: 'wx' });
        if (key === 'bad') throw new Error('tenant failed');
        return { contentType: 'image/png' };
      },
    } as never, root, {
      async downloadResource(_id, _key, _type, path) {
        await writeFile(path, 'partial');
        throw new Error('user failed');
      },
    });
    const items = ['bad', 'good'].map(fileKey => ({
      messageId: 'om_' + fileKey, resource: { type: 'image' as const, fileKey },
    }));
    const [bad, good] = await cache.resolve(items, { maxCount: 1 });
    expect(bad).toMatchObject({
      kind: 'image', decision: 'rejected', rejectionReason: 'download-failed', sourceMessageId: 'om_bad',
    });
    expect(good?.decision).toBe('accepted');
    expect(await readFile(good!.absPath, 'utf8')).toBe('tenant');
    expect(await readdir(root)).toEqual([basename(good!.absPath)]);
  });

  it('removes current files that attachment policy rejects', async () => {
    const root = await tempDir();
    const bytes = Buffer.from('oversized-image');
    const cache = new MediaCache(fakeChannel(bytes), root);

    const [attachment] = await cache.resolve(
      [
        {
          messageId: 'om_1',
          resource: { type: 'image', fileKey: 'img_secret_key' } as never,
        },
      ],
      { imageMaxBytes: bytes.length - 1, cacheMaxBytes: bytes.length - 1 },
    );

    expect(attachment).toMatchObject({
      decision: 'rejected',
      rejectionReason: 'image-too-large',
    });
    await expect(stat(attachment!.absPath)).rejects.toMatchObject({ code: 'ENOENT' });
  });
});

function fakeChannel(bytes: Buffer) {
  return {
    async downloadResourceToFile(
      _messageId: string,
      _fileKey: string,
      _type: string,
      destPath: string,
    ) {
      await writeFile(destPath, bytes);
      return { contentType: 'image/png', bytesWritten: bytes.length };
    },
  } as never;
}

async function tempDir(): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), 'attachment-resolver-test-'));
  cleanups.push(() => rm(dir, { recursive: true, force: true }));
  return dir;
}
