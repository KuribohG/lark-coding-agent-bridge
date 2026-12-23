import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { expect, it } from 'vitest';
import { GivMounts } from '../src/engine/workspace-giv';
import { nodeProcesses } from '../src/engine/workspace-process';

it.each(['strict', 'permissive'])('refuses a %s legacy daemon without falling back to unsafe export', async mode => {
  const directory = await mkdtemp(join(tmpdir(), 'giv-v2-'));
  const control = join(directory, 'ctl');
  const client = new GivMounts(directory, nodeProcesses);
  const owner = { id: 'w', workflowId: 'workflow', commonDir: join(directory, 'repo.git') };
  const mount = dirname(client.path(owner));
  const calls: Record<string, unknown>[] = [];
  const server = createServer(socket => {
    let pending = '';
    socket.setEncoding('utf8');
    socket.on('data', chunk => {
      pending += chunk;
      if (!pending.includes('\n')) return;
      const req = JSON.parse(pending);
      calls.push(req);
      const answer = mode === 'strict' && req.op !== 'export_git'
        ? { ok: false, error: 'unknown op export_git_v2' }
        : { ok: true, lfs_copied: 0, export: { to_oid: req.commit } };
      socket.end(JSON.stringify(answer) + '\n');
    });
  });
  try {
    await mkdir(dirname(mount), { recursive: true });
    await writeFile(mount + '.json', JSON.stringify({ control, workerControl: control, repo: directory, state: directory }));
    await new Promise<void>((resolve, reject) => server.once('error', reject).listen(control, resolve));
    const signal = new AbortController().signal;
    const head = 'a'.repeat(40);
    await expect(client.exportObjects(owner, head, signal)).rejects.toThrow(/export_git_v2/);
    await expect(client.exportCommit(owner, head, 'refs/heads/main', signal)).rejects.toThrow(/export_git_v2/);
    expect(calls).toEqual([
      { op: 'export_git_v2', git_path: owner.commonDir, commit: head, objects_only: true },
      { op: 'export_git_v2', git_path: owner.commonDir, commit: head, dst_ref: 'refs/heads/main' },
    ]);
  } finally {
    client.close();
    await new Promise<void>(resolve => server.close(() => resolve()));
    await rm(directory, { recursive: true, force: true });
  }
});
