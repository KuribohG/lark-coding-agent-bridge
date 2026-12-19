import { access, mkdtemp, readFile, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { basename, join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { WorkspaceCheckRunner } from '../src/engine/workspace-check-runner';

const cleanup: Array<() => Promise<unknown>> = [];
afterEach(async () => {
  for (const close of cleanup.splice(0).reverse()) await close();
});
const signal = () => new AbortController().signal;
const exists = (path: string) => access(path).then(() => true, () => false);

describe('workspace check runner', () => {
  it('keeps the first failure and tail, removes successful logs, and preserves a failed command log', async () => {
    const directory = await mkdtemp(join(tmpdir(), 'workspace-checks-'));
    cleanup.push(() => rm(directory, { recursive: true, force: true }));
    const runner = new WorkspaceCheckRunner(directory);

    const commands = runner.commands([{
      argv: [
        process.execPath,
        '-e',
        "process.stdout.write('FAILED tests/contract.rs\\n'+'x'.repeat(50000)+'\\nLAST LINE');process.exit(4)",
      ],
      timeoutMs: 10_000,
    }]);
    const raw = await runner.run(process.cwd(), commands, signal(), Date.now() + 20_000, {
      CARGO_TARGET_DIR: join(directory, 'target'),
    });
    const [failed] = runner.summarize(raw);
    expect(failed).toMatchObject({ code: 4, diagnostics: ['FAILED tests/contract.rs'], log: { truncated: false } });
    expect(failed!.stdout).toContain('FAILED tests/contract.rs');
    expect(failed!.stdout).toContain('LAST LINE');
    expect(runner.failure(failed!)).toContain(failed!.log!.path);
    const complete = await readFile(failed!.log!.path, 'utf8');
    expect(complete).toContain('x'.repeat(50_000));

    const success = await runner.run(process.cwd(), runner.commands([{
      argv: [process.execPath, '-e', "process.stdout.write(process.env.CARGO_TARGET_DIR ?? '')"],
      timeoutMs: 10_000,
    }]), signal(), Date.now() + 20_000, { CARGO_TARGET_DIR: join(directory, 'target') });
    expect(success[0]).toMatchObject({ code: 0, stdout: join(directory, 'target') });
    expect(success[0]!.log).toBeUndefined();
    const logDir = join(directory, 'check-logs', (await readdir(join(directory, 'check-logs')))[0]!);
    expect(await readdir(logDir)).toEqual([basename(failed!.log!.path)]);

    for (let attempt = 0; attempt < 8; attempt++) {
      await runner.run(process.cwd(), runner.commands([{
        argv: [process.execPath, '-e', 'process.exit(1)'],
        timeoutMs: 10_000,
      }]), signal(), Date.now() + 20_000);
    }
    expect((await readdir(logDir)).length).toBeLessThanOrEqual(8);
    await runner.remove(process.cwd());
    expect(await exists(logDir)).toBe(false);
  });
});
