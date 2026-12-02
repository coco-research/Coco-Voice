import { describe, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import i18next from "i18next";
import { I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";
import { AgentAccessActiveNotice } from "../src/components/meetings/AgentAccessActiveNotice";

const i18n = i18next.createInstance();
await i18n
  .use(initReactI18next)
  .init({ lng: "en", resources: { en: { translation: en } } });

mock.module("../src/components/whats-new/releaseNotes", () => ({
  findReleaseNoteToShow: () => null,
  findLatestReleaseNote: () => null,
}));
mock.module("../src/i18n", () => ({
  default: i18n,
  SUPPORTED_LANGUAGES: [{ code: "en", name: "English", nativeName: "English" }],
  syncLanguageFromSettings: async () => {},
  getLanguageDirection: () => "ltr",
  isRTLLanguage: () => false,
}));

const { Sidebar: MainSidebar } = await import("../src/components/Sidebar");
const { ShellContent } = await import("../src/components/layout/ShellContent");
const { SHELL_ROUTES: NAV_SHELL_ROUTES } =
  await import("../src/components/layout/shellNavigation");
const {
  renderShellSection,
  SHELL_ROUTES: ROUTE_SHELL_ROUTES,
  Sidebar: RoutesSidebar,
} = await import("../src/components/layout/shellRoutes");

const wrap = (node: React.ReactNode) =>
  renderToStaticMarkup(<I18nextProvider i18n={i18n}>{node}</I18nextProvider>);

describe("Agent access page is restored with V1-V4 copy and default-off guards", () => {
  test("both route tables include meetings-agent", () => {
    const navIds = NAV_SHELL_ROUTES.map((r) => r.id as string);
    const routeIds = ROUTE_SHELL_ROUTES.map((r) => r.id as string);
    expect(navIds).toContain("meetings-agent");
    expect(routeIds).toContain("meetings-agent");
  });

  test("rendered sidebars show the Agent access button and meetings-agent nav id", () => {
    const mainSidebarHtml = wrap(
      <MainSidebar
        activeSection="home"
        onSectionChange={() => {}}
        showMeetings={true}
      />,
    );
    expect(mainSidebarHtml).toContain('data-nav-id="meetings-agent"');
    expect(mainSidebarHtml).toContain(en.sidebar.agentAccess);

    const routesSidebarHtml = wrap(
      <RoutesSidebar activeSection="home" onSectionChange={() => {}} />,
    );
    expect(routesSidebarHtml).toContain('data-nav-id="meetings-agent"');
    expect(routesSidebarHtml).toContain(en.sidebar.agentAccess);
  });

  test("meetings-agent renders page-5-agent-access default-off with V1-V4 wording", () => {
    const g = globalThis as { window?: unknown };
    const prev = Object.getOwnPropertyDescriptor(globalThis, "window");
    g.window = { __TAURI_OS_PLUGIN_INTERNALS__: { os_type: "macos" } };
    try {
      const html = wrap(renderShellSection("meetings-agent", null));
      expect(html).toContain('data-testid="page-5-agent-access"');
      expect(html).toContain(
        "Your agent may send them to its own cloud service",
      );
      expect(html).not.toContain("Nothing leaves this Mac through Coco Voice.");
      expect(html).toContain(
        'data-testid="agent-switch-todos" aria-disabled="true"',
      );
      const switches = html.match(/<input[^>]*type="checkbox"[^>]*>/g) ?? [];
      expect(switches[0]).not.toContain("checked");
      expect(
        wrap(<AgentAccessActiveNotice />).replaceAll("&#x27;", "'"),
      ).toContain("your AI agent can read this meeting as it's transcribed.");
      const docPath = join(import.meta.dir, "..", "docs/agent-access.md");
      expect(readFileSync(docPath, "utf8")).toContain(
        "Check your organisation's rules before letting an AI agent read work meetings.",
      );
    } finally {
      if (prev) Object.defineProperty(globalThis, "window", prev);
      else delete g.window;
    }
  });
});
