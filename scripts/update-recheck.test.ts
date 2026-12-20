import { beforeAll, describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import en from "../src/i18n/locales/en/translation.json";
import { UPDATE_RECHECK_INTERVAL_MS } from "../src/components/update-checker/updateRecheck";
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

test("the online disclosure names the scheduled update interval", () => {
  const hours = UPDATE_RECHECK_INTERVAL_MS / 3_600_000;
  const intervalCopy = (locale: typeof en) => [
    locale.settings.online.githubWhen,
    locale.v022.about.everyLaunchTitle,
    locale.v022.about.everyLaunchDesc,
  ];
  for (const text of intervalCopy(en)) {
    expect(text).toContain(`${hours} hours`);
  }
  expect(en.settings.online.githubLeaves).not.toContain("if you install");

  const locales = new URL("../src/i18n/locales/", import.meta.url);
  for (const entry of readdirSync(locales, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    const locale: typeof en = JSON.parse(
      readFileSync(new URL(`${entry.name}/translation.json`, locales), "utf8"),
    );
    const localizedHours = new Intl.NumberFormat(entry.name).format(hours);
    for (const text of intervalCopy(locale)) {
      expect(
        text.includes(String(hours)) || text.includes(localizedHours),
      ).toBe(true);
    }
  }
});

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

  test("default timers use the global receiver for setup and cleanup", () => {
    const clock = fakeTimers();
    const { setInterval, clearInterval } = globalThis;
    let calls = 0;
    try {
      Object.assign(globalThis, {
        setInterval(this: unknown, next: () => void, ms: number) {
          if (this !== globalThis) throw new TypeError("Illegal invocation");
          return clock.timers.setInterval(next, ms);
        },
        clearInterval(this: unknown, timer: typeof clock.handle) {
          if (this !== globalThis) throw new TypeError("Illegal invocation");
          clock.timers.clearInterval(timer);
        },
      });

      const stop = recheck.startUpdateRechecks(
        () => calls++,
        () => true,
      );
      clock.tick();
      stop();
      clock.tick();
      expect(clock.delay).toBe(21_600_000);
      expect(clock.cleared).toBe(clock.handle);
      expect(calls).toBe(1);
    } finally {
      Object.assign(globalThis, { setInterval, clearInterval });
    }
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
