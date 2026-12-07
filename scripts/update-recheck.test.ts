import { beforeAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { useUpdateStore } from "../src/stores/updateStore";

function fakeTimers() {
  const handle = {} as ReturnType<typeof setInterval>;
  let callback: (() => void) | undefined;
  let delay = 0;
  let cleared: typeof handle | undefined;
  return {
    handle,
    get delay() {
      return delay;
    },
    get cleared() {
      return cleared;
    },
    tick: () => callback?.(),
    timers: {
      setInterval(next: () => void, ms: number) {
        callback = next;
        delay = ms;
        return handle;
      },
      clearInterval(value: typeof handle) {
        cleared = value;
        if (value === handle) callback = undefined;
      },
    },
  };
}

const idle = {
  updateChecksEnabled: true,
  readyVersion: null,
  pendingUpdate: null,
  isInstalling: false,
};

test("the updater stops scheduled rechecks in the settings effect cleanup", () => {
  const source = readFileSync(
    new URL(
      "../src/components/update-checker/UpdateChecker.tsx",
      import.meta.url,
    ),
    "utf8",
  );
  expect(source).toMatch(
    /const (\w+) = startUpdateRechecks\([\s\S]*?return \(\) => \{[\s\S]*?\b\1\(\);[\s\S]*?\}, \[settingsLoaded, updateChecksEnabled\]\)/,
  );
});

describe("scheduled update checks", () => {
  let recheck: typeof import("../src/components/update-checker/updateRecheck");
  beforeAll(async () => {
    recheck = await import("../src/components/update-checker/updateRecheck");
  });

  test("runs once on each eligible tick without running immediately", () => {
    const clock = fakeTimers();
    let calls = 0;
    const stop = recheck.startUpdateRechecks(
      () => calls++,
      () => true,
      10,
      clock.timers,
    );
    expect(calls).toBe(0);
    clock.tick();
    clock.tick();
    expect(calls).toBe(2);
    expect(clock.delay).toBe(10);
    stop();
  });

  test("stop clears its timer and prevents later ticks", () => {
    const clock = fakeTimers();
    let calls = 0;
    const stop = recheck.startUpdateRechecks(
      () => calls++,
      () => true,
      undefined,
      clock.timers,
    );
    stop();
    clock.tick();
    expect(clock.cleared).toBe(clock.handle);
    expect(calls).toBe(0);
  });

  test("skips when update checks are disabled", () => {
    expect(
      recheck.shouldRecheckNow({ ...idle, updateChecksEnabled: false }, false),
    ).toBe(false);
  });

  test("skips a ready, pending, installing or busy update", () => {
    expect(recheck.shouldRecheckNow(idle, false)).toBe(true);
    expect(recheck.shouldRecheckNow(idle, true)).toBe(false);
    expect(
      recheck.shouldRecheckNow({ ...idle, readyVersion: "0.27.0" }, false),
    ).toBe(false);
    expect(
      recheck.shouldRecheckNow({ ...idle, pendingUpdate: {} }, false),
    ).toBe(false);
    expect(
      recheck.shouldRecheckNow({ ...idle, isInstalling: true }, false),
    ).toBe(false);
  });

  test("reads the current store on every tick", () => {
    const clock = fakeTimers();
    const previous = useUpdateStore.getState();
    let calls = 0;
    useUpdateStore.setState(idle);
    const stop = recheck.startUpdateRechecks(
      () => calls++,
      () => recheck.shouldRecheckNow(useUpdateStore.getState(), false),
      undefined,
      clock.timers,
    );
    try {
      clock.tick();
      useUpdateStore.setState({ readyVersion: "0.27.0" });
      clock.tick();
      useUpdateStore.setState({
        readyVersion: null,
        updateChecksEnabled: false,
      });
      clock.tick();
      expect(calls).toBe(1);
      useUpdateStore.setState({ updateChecksEnabled: true });
      clock.tick();
      expect(calls).toBe(2);
    } finally {
      stop();
      useUpdateStore.setState(previous);
    }
  });

  test("uses a six-hour default interval", () => {
    const clock = fakeTimers();
    const stop = recheck.startUpdateRechecks(
      () => {},
      () => true,
      undefined,
      clock.timers,
    );
    expect(recheck.UPDATE_RECHECK_INTERVAL_MS).toBe(21_600_000);
    expect(clock.delay).toBe(21_600_000);
    stop();
  });
});
