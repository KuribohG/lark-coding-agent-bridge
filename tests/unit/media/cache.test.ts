import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { MediaCache } from '../../../src/media/cache';

const dirs: string[] = [];

afterEach(async () => {
  await Promise.all(dirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
});

describe('MediaCache', () => {
  it('keeps an accepted attachment when an identical rejected attachment shares its cache path', async () => {
    const root = await mkdtemp(join(tmpdir(), 'media-cache-'));
    dirs.push(root);
    const channel = {
      async downloadResourceToFile(_messageId: string, _fileKey: string, _type: string, destPath: string) {
        await writeFile(destPath, 'same contents');
        return { contentType: 'text/plain' };
      },
    };
    const cache = new MediaCache(channel as never, root);

    const attachments = await cache.resolve([
      { messageId: 'm1', resource: { type: 'file', fileKey: 'f1', fileName: 'one.txt' } },
      { messageId: 'm2', resource: { type: 'file', fileKey: 'f2', fileName: 'two.txt' } },
    ], { maxCount: 1 });

    expect(attachments.map((attachment) => attachment.decision)).toEqual(['accepted', 'rejected']);
    expect(attachments[1]!.rejectionReason).toBe('too-many-attachments');
    expect(attachments[0]!.absPath).toBe(attachments[1]!.absPath);
    expect(await readFile(attachments[0]!.absPath, 'utf8')).toBe('same contents');
  });
});
