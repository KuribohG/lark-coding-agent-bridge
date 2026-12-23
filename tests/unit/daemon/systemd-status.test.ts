import { afterEach, describe, expect, it, vi } from 'vitest';
import { spawnSync } from 'node:child_process';
import { readStatus, waitUntilInactive } from '../../../src/daemon/systemd.js';

vi.mock('node:child_process', () => ({ spawnSync: vi.fn() }));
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
        '--property=ActiveState,MainPID,ExecMainStatus'],
      { encoding: 'utf8' },
    );
  });
});
