import { spawn } from 'node:child_process';
import { afterEach, expect, it, vi } from 'vitest';
import { GivMounts } from '../src/engine/workspace-giv';
import { nodeProcesses } from '../src/engine/workspace-process';

afterEach(() => { vi.unstubAllEnvs(); });

// Exercise the CLI/JSON boundary without mounting a repository or requiring a particular giv version.
async function runTap(fields: Record<string, unknown>, exitCode = 0) {
  const report = {
    ok: true, config_source: 'tap.toml', total: 0, passed: 0, cached: 0, flaky: 0, failed: 0,
    duration_ms: 1, builds: [], targets: [], ...fields,
  };
  vi.stubEnv('WORKFLOW_GIV_COMMAND', process.execPath);
  const mounts = new GivMounts(process.cwd(), {
    ...nodeProcesses,
    spawn: (command, args, options) => {
      expect(args.slice(0, 2)).toEqual(['tap', 'run']);
      return spawn(command, ['-e', `console.log(${JSON.stringify(JSON.stringify(report))}); process.exitCode = ${exitCode}`], options);
    },
  });
  const place = { mount: process.cwd(), repo: 'repo', control: 'control' };
  Object.assign(mounts, { served: (_ws: unknown, work: (p: typeof place) => unknown) => work(place) });
  return mounts.tapRun({ workflowId: 'wf', id: 'ws', commonDir: 'git' }, {}, new AbortController().signal);
}

it.each([
  { status: 'fail' },
  { status: 'pass', exit_code: 7 },
])('rejects a legacy TAP success with a failed build %j even without targets', async build => {
  const { report, command } = await runTap({ builds: [{ name: 'compile', ...build }] });
  expect(report?.ok).toBe(false);
  expect(command.code).not.toBe(0);
  expect(command.stdout).toContain('FAIL 0 target(s)');
  expect(command.stderr).toContain('compile');
});

it('rejects a failed build alongside a passing target', async () => {
  const { report, command } = await runTap({
    builds: [{ name: 'compile', status: 'fail', exit_code: 7 }],
    total: 1, passed: 1, targets: [{ name: 'unit', status: 'pass', exit_code: 0 }],
  });
  expect(report?.ok).toBe(false);
  expect(command.code).not.toBe(0);
  expect(command.stdout).toContain('[PASS] unit');
});

it('does not override CLI and target failures with a successful JSON flag', async () => {
  for (const result of [
    await runTap({}, 9),
    await runTap({ failed: 1 }),
    await runTap({ targets: [{ name: 'smoke', status: 'build_failed', exit_code: 1 }] }),
  ]) {
    expect(result.report?.ok).toBe(false);
    expect(result.command.code).not.toBe(0);
  }
});

it('accepts an empty selection with a successful build', async () => {
  const { report, command } = await runTap({ builds: [{ status: 'pass', exit_code: 0 }] });
  expect(report?.ok).toBe(true);
  expect(command.code).toBe(0);
  expect(command.stdout).toContain('PASS 0 target(s)');
});
