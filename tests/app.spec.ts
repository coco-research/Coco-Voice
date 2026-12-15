import { test, expect } from "@playwright/test";

test.describe("Coco Voice App", () => {
  test("dev server responds", async ({ page }) => {
    // Just verify the dev server is running and responds
    const response = await page.goto("/");
    expect(response?.status()).toBe(200);
  });

  test("page has html structure", async ({ page }) => {
    await page.goto("/");

    // Verify basic HTML structure exists
    const html = await page.content();
    expect(html).toContain("<html");
    expect(html).toContain("<body");
  });

  test("keeps the app mounted with update checks enabled", async ({ page }) => {
    const pageErrors: string[] = [];
    page.on("pageerror", (error) => pageErrors.push(error.message));

    // Mock desktop IPC only. Chromium must supply the real interval methods.
    await page.addInitScript(() => {
      let id = 0;
      const settings = {
        onboarding_completed: true,
        update_checks_enabled: true,
        app_language: "en",
        show_whats_new_on_update: false,
        bindings: {},
      };
      const replies: Record<string, unknown> = {
        get_app_settings: settings,
        get_default_settings: settings,
        get_available_models: [],
        get_current_model: "",
        get_available_microphones: [],
        get_available_output_devices: [],
        check_custom_sounds: { start: false, stop: false },
        get_history_entries: { entries: [], has_more: false },
        list_meetings: [],
        "plugin:app|version": "0.28.0",
        "plugin:updater|check": null,
      };
      Object.assign(window, {
        __TAURI_OS_PLUGIN_INTERNALS__: { platform: "linux", os_type: "linux" },
        __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
        __TAURI_INTERNALS__: {
          metadata: {
            currentWindow: { label: "main" },
            currentWebview: { label: "main", windowLabel: "main" },
          },
          transformCallback: () => ++id,
          unregisterCallback: () => {},
          invoke: async (cmd: string, args?: { event?: string }) => {
            if (cmd === "plugin:event|listen") {
              // UpdateChecker registers this listener only after timer setup.
              if (args?.event === "check-for-updates") {
                document.documentElement.dataset.updateListener = "ready";
              }
              return ++id;
            }
            return replies[cmd] ?? null;
          },
        },
      });
    });

    await page.goto("/");
    const shell = page.locator('html[data-update-listener="ready"] #root main');
    await expect.poll(() => pageErrors[0] ?? shell.count()).toBe(1);
    await expect(shell).toBeVisible();
    await expect(page.locator("#root")).not.toBeEmpty();
    expect(pageErrors).toEqual([]);
  });
});
