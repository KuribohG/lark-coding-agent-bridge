import type { LocalAttachment, MediaLease } from '../../media/cache';
import type { RunHandle } from '../../runtime/active-runs';

// A steered image can be read well after the transport acknowledges the input.
// Bind it to the exact run, even when the next run reuses the same scope.
export const runMedia = new WeakMap<RunHandle, MediaLease>();

export function downloadFailureNotice(attachments: LocalAttachment[]): string | undefined {
  const count = attachments.filter(item => item.downloadFailed).length;
  return count ? `有 ${count} 个附件下载失败，模型无法读取这些附件。请重新发送失败的附件。` : undefined;
}
