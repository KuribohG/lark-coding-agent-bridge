import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  deleteUnit: vi.fn(async () => {}),
  daemonReload: vi.fn(),
  deleteTask: vi.fn(),
}));

vi.mock('../../../src/daemon/systemd', () => ({
  deleteUnit: mocks.deleteUnit,
  daemonReload: mocks.daemonReload,
}));

vi.mock('../../../src/daemon/schtasks', () => ({
  deleteTask: mocks.deleteTask,
}));

const { getServiceAdapter } = await import('../../../src/daemon/service-adapter');

const realPlatform = process.platform;

function forcePlatform(platform: NodeJS.Platform): void {
  Object.defineProperty(process, 'platform', { value: platform, configurable: true });
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  forcePlatform(realPlatform);
});

describe('service adapter definition deletion', () => {
  it('surfaces a systemd daemon-reload failure after deleting the unit file', async () => {
    forcePlatform('linux');
    mocks.daemonReload.mockReturnValue({ ok: false, stderr: 'daemon reload denied', stdout: '' });
    const adapter = getServiceAdapter('codex-dev', ['run', '--profile', 'codex-dev'])!;

    await expect(adapter.deleteFile()).rejects.toThrow('daemon reload denied');
    expect(mocks.deleteUnit).toHaveBeenCalledWith('codex-dev');
    expect(mocks.daemonReload).toHaveBeenCalledOnce();
  });

  it('surfaces a Windows task deletion failure', async () => {
    forcePlatform('win32');
    mocks.deleteTask.mockResolvedValue({ ok: false, stderr: 'task delete denied', stdout: '' });
    const adapter = getServiceAdapter('codex-dev', ['run', '--profile', 'codex-dev'])!;

    await expect(adapter.deleteFile()).rejects.toThrow('task delete denied');
    expect(mocks.deleteTask).toHaveBeenCalledWith('codex-dev');
  });
});
