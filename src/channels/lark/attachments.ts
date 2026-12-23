import type { MediaLease } from '../../media/cache';
import type { RunHandle } from '../../runtime/active-runs';

// A steered image can be read well after the transport acknowledges the input.
// Bind it to the exact run, even when the next run reuses the same scope.
export const runMedia = new WeakMap<RunHandle, MediaLease>();
