import type { ChildProcess } from 'node:child_process';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { spawnProcessSync } from '../../../src/platform/spawn';
import { captureAgentGroup, getProcessTreeController, terminateChild } from '../../../src/platform/terminate';

vi.mock('../../../src/platform/spawn', () => ({ spawnProcessSync: vi.fn() }));
afterEach(() => { vi.restoreAllMocks(); vi.clearAllMocks(); });

function child(exitCode: number | null = null) {
  return { pid: 12345, exitCode, signalCode: null, kill: vi.fn(() => true) } as unknown as ChildProcess;
}

describe('child process termination', () => {
  it('exposes process-tree capabilities without claiming Job Object containment', () => {
    expect(getProcessTreeController('win32')).toMatchObject({
      strategy: 'windows-taskkill',
      ownsDescendantsAfterBridgeExit: false,
    });
    expect(getProcessTreeController('linux')).toMatchObject({
      strategy: 'posix-signals',
      ownsDescendantsAfterBridgeExit: false,
    });
  });

  it('kills the Windows tree before the cmd shim can exit', () => {
    vi.spyOn(process, 'platform', 'get').mockReturnValue('win32');
    vi.mocked(spawnProcessSync).mockReturnValue({ status: 0 } as ReturnType<typeof spawnProcessSync>);
    const proc = child();
    expect(terminateChild(proc)).toBe(true);
    expect(spawnProcessSync).toHaveBeenCalledWith('taskkill.exe', ['/PID', '12345', '/T', '/F'],
      expect.objectContaining({ timeout: 5000, windowsHide: true }));
    expect(proc.kill).not.toHaveBeenCalled();
  });

  it('does not kill a stale PID or claim a failed taskkill succeeded', () => {
    vi.spyOn(process, 'platform', 'get').mockReturnValue('win32');
    expect(terminateChild(child(0))).toBe(false);
    expect(spawnProcessSync).not.toHaveBeenCalled();
    vi.mocked(spawnProcessSync).mockReturnValue({ status: 1 } as ReturnType<typeof spawnProcessSync>);
    expect(terminateChild(child())).toBe(false);
  });

  it.each([
    ['77 1 42 S original', true],
    ['77 1 42 S reused', false],
    ['77 1 99 S original', false],
    ['77 1 42 Z original', false],
    ['', false],
  ] as const)('requires a live member of the original group before escalation (%s)', (after, expected) => {
    vi.spyOn(process, 'platform', 'get').mockReturnValue('darwin');
    const kill = vi.spyOn(process, 'kill').mockReturnValue(true);
    const ps = (stdout: string) => ({ status: 0, stdout } as ReturnType<typeof spawnProcessSync>);
    vi.mocked(spawnProcessSync)
      .mockReturnValueOnce(ps('42 123 42 S leader\n77 42 42 S original'))
      .mockReturnValueOnce(ps(after));
    const group = captureAgentGroup(42, 123);
    expect(group?.killSurvivors()).toBe(expected);
    expect(kill.mock.calls).toEqual(expected ? [[-42, 'SIGKILL']] : []);
  });

  it('ignores a recorded group that does not belong to the host', () => {
    vi.spyOn(process, 'platform', 'get').mockReturnValue('darwin');
    vi.mocked(spawnProcessSync).mockReturnValue({
      status: 0, stdout: '42 999 42 S leader\n77 42 42 S task',
    } as ReturnType<typeof spawnProcessSync>);
    expect(captureAgentGroup(42, 123)).toBeUndefined();
  });

  it('preserves POSIX signal delivery', () => {
    vi.spyOn(process, 'platform', 'get').mockReturnValue('linux');
    const proc = child();
    expect(terminateChild(proc, 'SIGTERM')).toBe(true);
    expect(proc.kill).toHaveBeenCalledWith('SIGTERM');
    expect(spawnProcessSync).not.toHaveBeenCalled();
  });
});
