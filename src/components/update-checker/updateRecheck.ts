export const UPDATE_RECHECK_INTERVAL_MS = 6 * 60 * 60 * 1000;

type RecheckTimers = {
  setInterval: (
    callback: () => void,
    intervalMs: number,
  ) => ReturnType<typeof setInterval>;
  clearInterval: (timer: ReturnType<typeof setInterval>) => void;
};

const DEFAULT_RECHECK_TIMERS: RecheckTimers = {
  setInterval: (callback, intervalMs) =>
    globalThis.setInterval(callback, intervalMs),
  clearInterval: (timer) => globalThis.clearInterval(timer),
};

export function startUpdateRechecks(
  run: () => void,
  shouldRun: () => boolean,
  intervalMs = UPDATE_RECHECK_INTERVAL_MS,
  timers: RecheckTimers = DEFAULT_RECHECK_TIMERS,
): () => void {
  const timer = timers.setInterval(() => {
    if (shouldRun()) run();
  }, intervalMs);
  return () => timers.clearInterval(timer);
}

export function shouldRecheckNow(
  state: {
    updateChecksEnabled: boolean;
    readyVersion: string | null;
    pendingUpdate: object | null;
    isInstalling: boolean;
  },
  busy: boolean,
): boolean {
  return (
    state.updateChecksEnabled &&
    !state.readyVersion &&
    !state.pendingUpdate &&
    !state.isInstalling &&
    !busy
  );
}
