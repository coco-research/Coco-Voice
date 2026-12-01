import { expect, test } from "@playwright/test";
import { mkdirSync } from "node:fs";
import { join } from "node:path";

const SHOTS_DIR = process.env.WIDE_WINDOW_SHOTS_DIR ?? "";

function initTauriMock(theme: "light" | "dark") {
  const callbacks = new Map<number, (d: unknown) => void>();
  let cbSeq = 1;
  const w = window as unknown as Record<string, unknown>;
  w.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
  w.__TAURI_OS_PLUGIN_INTERNALS__ = {
    eol: "\n",
    platform: "macos",
    version: "15.0",
    family: "unix",
    osType: "macos",
    arch: "aarch64",
  };
  const meeting = {
    id: 42,
    title: "Weekly product sync",
    started_at: 1_700_003_600,
    ended_at: 1_700_005_520,
    notes_ready: true,
    attendees: ["Me", "Priya", "Sam"],
  };
  const snapshot = {
    meeting_id: 42,
    state: "ready",
    lines: [
      {
        section: "summary",
        text: "The team agreed to ship the new notes model this week.",
        start_ms: 12_000,
      },
      {
        section: "decisions",
        text: "Ship 0.21 with the new default notes model.",
        start_ms: 40_000,
      },
    ],
    left_out: [],
    notepad_text: "Confirm window geometry across display sizes.",
    progress_step: 1,
    progress_total: 1,
    error: null,
  };
  const segments = [
    {
      id: 1,
      meeting_id: 42,
      channel: "me",
      start_ms: 12_000,
      end_ms: 18_000,
      text: "Can we put the new notes model in this week's release?",
    },
    {
      id: 2,
      meeting_id: 42,
      channel: "others",
      start_ms: 40_000,
      end_ms: 46_000,
      text: "It passed all seven meeting tests, so let's ship it.",
    },
  ];
  w.__TAURI_INTERNALS__ = {
    metadata: {
      currentWindow: { label: "main" },
      currentWebview: { label: "main", windowLabel: "main" },
    },
    transformCallback: (fn: (d: unknown) => void) => {
      const id = cbSeq++;
      callbacks.set(id, fn);
      return id;
    },
    unregisterCallback: (id: number) => callbacks.delete(id),
    runCallback: (id: number, payload: unknown) => callbacks.get(id)?.(payload),
    convertFileSrc: (s: string) => s,
    invoke: async (cmd: string) => {
      if (cmd.startsWith("plugin:event|")) return 1;
      if (cmd === "plugin:os|locale") return "en-US";
      if (cmd === "plugin:app|version") return "0.21.0";
      if (cmd.startsWith("plugin:macos-permissions|")) return true;
      if (cmd === "is_recording") return false;
      if (cmd === "get_current_model") return "";
      if (cmd === "check_custom_sounds") return { start: false, stop: false };
      if (cmd === "get_app_settings" || cmd === "get_default_settings") {
        return {
          onboarding_completed: true,
          app_theme: theme,
          meetings_enabled: true,
          meetings_beta_enabled: true,
          experimental_enabled: true,
          debug_mode: false,
          clipboard_default_notice_pending: false,
          whats_new_last_seen_version: "0.21.0",
          bindings: { transcribe: { current_binding: "Option+Space" } },
          custom_words: [],
          app_profiles: [],
        };
      }
      if (cmd === "list_meetings") return [meeting];
      if (cmd === "meeting_status")
        return {
          state: "idle",
          elapsed_secs: 0,
          attendees: [],
          meeting_id: null,
          mic_name: null,
          warnings: [],
        };
      if (cmd === "meeting_notes_snapshot") return snapshot;
      if (cmd === "meeting_segments") return segments;
      if (cmd === "meeting_retention_state")
        return {
          delete_audio_after_notes: true,
          transcript_delete_after_days: null,
        };
      return cmd.startsWith("list_") || cmd.startsWith("get_") ? [] : null;
    },
  };
}

for (const theme of ["light", "dark"] as const) {
  test(`wide-window meeting split (${theme})`, async ({ page }) => {
    await page.addInitScript(initTauriMock, theme);
    await page.setViewportSize({ width: 1512, height: 900 });
    await page.goto("/");
    await page.evaluate(
      (t) => document.documentElement.setAttribute("data-theme", t),
      theme,
    );

    await page.locator('[data-nav-id="meetings-history"]').click();
    await page.getByText("Weekly product sync").first().click();
    await expect(page.getByTestId("meeting-detail-view")).toBeVisible();
    await expect(page.getByTestId("frame-14-notes")).toBeVisible();

    const grid = page.locator('[data-testid="meeting-detail-view"] > div.grid');
    const notesInnerGrid = page.locator(
      '[data-testid="meeting-detail-view"] .\\@container\\/notes > div.grid',
    );
    const cols = () =>
      grid.evaluate(
        (el) =>
          getComputedStyle(el).gridTemplateColumns.trim().split(/\s+/).length,
      );
    const notesCols = () =>
      notesInnerGrid.evaluate(
        (el) =>
          getComputedStyle(el).gridTemplateColumns.trim().split(/\s+/).length,
      );
    const fitsViewport = () =>
      page.evaluate(
        () => document.documentElement.scrollWidth <= window.innerWidth,
      );
    const settle = () =>
      page.evaluate(
        () =>
          new Promise<void>((r) =>
            requestAnimationFrame(() => requestAnimationFrame(() => r())),
          ),
      );

    for (const [width, height] of [
      [1512, 900],
      [1440, 900],
    ] as const) {
      await page.setViewportSize({ width, height });
      await settle();
      expect(
        await page.locator("main").evaluate((el) => el.clientWidth),
      ).toBeGreaterThanOrEqual(1080);
      expect(await cols()).toBe(2);
      expect(await notesCols()).toBe(1);
      expect(await fitsViewport()).toBe(true);
      const notesBox = await page.getByTestId("frame-14-notes").boundingBox();
      const logBox = await page.getByRole("log").boundingBox();
      expect(notesBox!.x).toBeLessThan(logBox!.x);
      if (SHOTS_DIR) {
        mkdirSync(SHOTS_DIR, { recursive: true });
        await page.screenshot({
          path: join(SHOTS_DIR, `meeting-${width}x${height}-${theme}.png`),
          fullPage: false,
        });
      }
    }

    for (const [width, height] of [
      [960, 640],
      [680, 570],
    ] as const) {
      await page.setViewportSize({ width, height });
      await settle();
      expect(await cols()).toBe(1);
      expect(await fitsViewport()).toBe(true);
      if (SHOTS_DIR) {
        await page.screenshot({
          path: join(SHOTS_DIR, `meeting-${width}x${height}-${theme}.png`),
          fullPage: false,
        });
      }
    }
  });
}
