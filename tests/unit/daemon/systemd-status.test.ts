import { afterEach, describe, expect, it, vi } from 'vitest';
import { getServiceAdapter } from '../../../src/daemon/service-adapter';
import { spawnSync } from 'node:child_process';
import { readStatus, waitUntilInactive } from '../../../src/daemon/systemd.js';

vi.mock('node:child_process', () => ({ spawnSync: vi.fn() }));
vi.mock('node:fs', async original => ({ ...await original<typeof import('node:fs')>(), existsSync: () => false }));
const spawn = vi.mocked(spawnSync);

afterEach(() => vi.resetAllMocks());

describe('systemd structured status', () => {
  it('does not mistake transitory states, live PIDs or query failures for confirmed exit', async () => {
    const status = (stdout: string, code = 0) => ({
      status: code, stdout, stderr: '', error: undefined,
    }) as ReturnType<typeof spawnSync>;
    spawn.mockReturnValueOnce(status('ActiveState=deactivating'))
      .mockReturnValueOnce(status('ActiveState=failed\nMainPID=42'))
      .mockReturnValueOnce(status('ActiveState=inactive'));
    await expect(waitUntilInactive('bot')).resolves.toBe(true);
    expect(spawn).toHaveBeenCalledTimes(3);
    spawn.mockReturnValue(status('ActiveState=inactive', 1));
    await expect(waitUntilInactive('bot', 100)).resolves.toBe(false);
  });

  it('reads stable machine properties instead of localized status text', () => {
    spawn.mockReturnValue({
      status: 0,
      stdout: 'ActiveState=active\nMainPID=12345\nExecMainStatus=0\n',
      stderr: '',
      error: undefined,
    } as ReturnType<typeof spawnSync>);

    expect(readStatus('work')).toEqual({
      activeState: 'active',
      mainPid: 12345,
      lastExit: 0,
    });
    expect(spawn).toHaveBeenCalledWith(
      'systemctl',
      ['--user', 'show', 'lark-channel-bridge.bot.work.service', '--no-pager',
        '--property=LoadState,ActiveState,MainPID,ExecMainStatus'],
      { encoding: 'utf8' },
    );
  });
});

it.skipIf(process.platform !== 'linux')('distinguishes a deleted unit with a live process from a missing one', async () => {
  const adapter = getServiceAdapter('work')!;
  expect(adapter.fileExists()).toBe(false);
  for (const [stdout, status, state] of [
    ['LoadState=loaded\nActiveState=active\nMainPID=123', 0, 'running'],
    ['LoadState=not-found\nActiveState=inactive\nMainPID=123', 0, 'running'],
    ['LoadState=not-found\nActiveState=inactive\nMainPID=0', 0, 'missing'],
    ['LoadState=not-found\nActiveState=inactive\nMainPID=0', 1, 'unknown'],
  ] as const) {
    spawn.mockReturnValue({ status, stdout, stderr: '' } as ReturnType<typeof spawnSync>);
    await expect(adapter.status()).resolves.toMatchObject({ state });
  }
});
