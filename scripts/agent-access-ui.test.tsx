import { describe, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import i18next from "i18next";
import { I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";
import { AgentAccessActiveNotice } from "../src/components/meetings/AgentAccessActiveNotice";
import type { MeetingsUi } from "../src/components/meetings/gate";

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
let meetingsUi: MeetingsUi | null = null;
mock.module("../src/components/meetings/gate", () => ({
  SPEAKER_SPLIT_ENABLED: false,
  useMeetingsUi: () => meetingsUi,
  useSpeakerSplitSection: () => null,
  buildSpeakerNameMapFromSlots: () => ({}),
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
const { AgentAccessView, formatAgentReadLine, normalizeAgentReadRow } =
  await import("../src/components/meetings/AgentAccessView");
const { AgentsCanAskCard } =
  await import("../src/components/settings/AgentsCanAskCard");
const { useSettingsStore } = await import("../src/stores/settingsStore");

const wrap = (node: React.ReactNode) =>
  renderToStaticMarkup(<I18nextProvider i18n={i18n}>{node}</I18nextProvider>);

test("Agent access explains live-only sharing and the separate voice switch", () => {
  const html = wrap(<AgentAccessView />);
  expect(html).toContain(
    "To share only the meeting happening now, turn off Past meetings and Decisions and to-dos.",
  );
  const subtitle = renderToStaticMarkup(
    <>{en.meetings.agent.accessAndVoiceHint}</>,
  );
  expect(html).toContain(subtitle + "</p>");
  const settingsPath =
    en.sidebar.settings + " → " + en.v022.settings.moreSettingsHeading;
  expect(settingsPath).toBe("Settings → More settings");
});

test("Agent access renders its subtitle from one translation key", async () => {
  const hint = "Synthetic combined Agent access hint.";
  const instance = i18next.createInstance();
  await instance.init({
    lng: "en",
    resources: {
      en: {
        translation: {
          ...en,
          meetings: {
            ...en.meetings,
            agent: { ...en.meetings.agent, accessAndVoiceHint: hint },
          },
        },
      },
    },
  });
  const html = renderToStaticMarkup(
    <I18nextProvider i18n={instance}>
      <AgentAccessView />
    </I18nextProvider>,
  );
  expect(html).toContain(`>${hint}</p>`);
});

test("Agent access identifies the decisions and to-dos switch and audit row", () => {
  const html = wrap(<AgentAccessView />);
  expect(html).toContain("Decisions and to-dos");
  expect(html).toContain(
    "Decisions and to-dos from your meetings, without the transcript",
  );
  const ts = 1_700_000_000;
  const row = normalizeAgentReadRow({
    id: "fixture",
    client: "Fixture agent",
    kind: "actions",
    target_title: "",
    ts,
  });
  expect(row.kind).toBe("actions");
  expect(formatAgentReadLine(row, i18n.t, ts * 1000)).toContain(
    "Fixture agent read your decisions and to-dos · ",
  );
});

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

  test("H2 & F2: clicking the master switch calls setAgentAccessEnabled(true), logs refreshSettings error, and renders returned state", async () => {
    type HookSlot = {
      kind: "state" | "ref" | "effect" | "memo" | "callback";
      value?: unknown;
      deps?: unknown[];
      cleanup?: (() => void) | void;
      pendingEffect?: () => (() => void) | void;
    };
    type CompNode = { type: Function; hooks: HookSlot[] };
    const nodes = new Map<string, CompNode>();
    const pendingEffects: Array<{ node: CompNode; slot: HookSlot }> = [];
    let dirty = false;
    const depsChanged = (a?: unknown[], b?: unknown[]) =>
      !a ||
      !b ||
      a.length !== b.length ||
      a.some((v, idx) => !Object.is(v, b[idx]));

    const internals = (
      React as unknown as {
        __SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED: {
          ReactCurrentDispatcher: { current: unknown };
        };
      }
    ).__SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED;

    function renderTree(
      node: React.ReactNode,
      pathKey: string,
    ): React.ReactNode {
      if (
        node === null ||
        node === undefined ||
        typeof node === "boolean" ||
        typeof node === "string" ||
        typeof node === "number"
      ) {
        return node;
      }
      if (Array.isArray(node)) {
        return node.map((child, idx) =>
          renderTree(child, `${pathKey}[${idx}]`),
        );
      }
      if (!React.isValidElement(node)) return node;
      const { type, props } = node;
      if (type === React.Fragment) {
        return renderTree(
          (props as { children?: React.ReactNode }).children,
          `${pathKey}/frag`,
        );
      }
      if (typeof type === "object" && type !== null && "_context" in type) {
        const ctx = (type as { _context: { _currentValue: unknown } })._context;
        const prevVal = ctx._currentValue;
        ctx._currentValue = (props as { value: unknown }).value;
        try {
          return renderTree(
            (props as { children?: React.ReactNode }).children,
            `${pathKey}/ctx`,
          );
        } finally {
          ctx._currentValue = prevVal;
        }
      }
      if (typeof type === "string") {
        const p = props as Record<string, unknown>;
        if (p.children === undefined) return node;
        return React.cloneElement(
          node,
          undefined,
          renderTree(p.children as React.ReactNode, `${pathKey}/${type}`),
        );
      }
      if (typeof type === "function") {
        const fn = type as (p: unknown) => React.ReactNode;
        const nodeKey = `${pathKey}/${fn.name || "anon"}`;
        let stateNode = nodes.get(nodeKey);
        if (!stateNode || stateNode.type !== fn) {
          stateNode = { type: fn, hooks: [] };
          nodes.set(nodeKey, stateNode);
        }
        let hookIdx = 0;
        const activeNode = stateNode;
        const dispatcher = {
          useState<T>(
            init: T | (() => T),
          ): [T, (next: T | ((p: T) => T)) => void] {
            const i = hookIdx++;
            let slot = activeNode.hooks[i];
            if (!slot) {
              slot = {
                kind: "state",
                value: typeof init === "function" ? (init as () => T)() : init,
              };
              activeNode.hooks[i] = slot;
            }
            return [
              slot.value as T,
              (next: T | ((p: T) => T)) => {
                const resolved =
                  typeof next === "function"
                    ? (next as (p: T) => T)(slot!.value as T)
                    : next;
                if (!Object.is(slot!.value, resolved)) {
                  slot!.value = resolved;
                  dirty = true;
                }
              },
            ];
          },
          useRef<T>(init: T) {
            const i = hookIdx++;
            let slot = activeNode.hooks[i];
            if (!slot) {
              slot = { kind: "ref", value: { current: init } };
              activeNode.hooks[i] = slot;
            }
            return slot.value as { current: T };
          },
          useEffect(cb: () => (() => void) | void, deps?: unknown[]) {
            const i = hookIdx++;
            let slot = activeNode.hooks[i];
            if (!slot) {
              slot = { kind: "effect", deps, pendingEffect: cb };
              activeNode.hooks[i] = slot;
              pendingEffects.push({ node: activeNode, slot });
            } else if (depsChanged(slot.deps, deps)) {
              slot.deps = deps;
              slot.pendingEffect = cb;
              pendingEffects.push({ node: activeNode, slot });
            }
          },
          useMemo<T>(factory: () => T, deps?: unknown[]): T {
            const i = hookIdx++;
            let slot = activeNode.hooks[i];
            if (!slot || depsChanged(slot.deps, deps)) {
              slot = { kind: "memo", value: factory(), deps };
              activeNode.hooks[i] = slot;
            }
            return slot.value as T;
          },
          useCallback<T>(fnArg: T, deps?: unknown[]): T {
            const i = hookIdx++;
            let slot = activeNode.hooks[i];
            if (!slot || depsChanged(slot.deps, deps)) {
              slot = { kind: "callback", value: fnArg, deps };
              activeNode.hooks[i] = slot;
            }
            return slot.value as T;
          },
          useContext<T>(ctx: React.Context<T>): T {
            return (ctx as unknown as { _currentValue: T })._currentValue;
          },
          useId(): string {
            const i = hookIdx++;
            return `:r${i}:`;
          },
          useSyncExternalStore<T>(
            _subscribe: () => () => void,
            getSnapshot: () => T,
          ): T {
            return getSnapshot();
          },
        };
        const prevDisp = internals.ReactCurrentDispatcher.current;
        internals.ReactCurrentDispatcher.current = dispatcher;
        try {
          return renderTree(fn(props), nodeKey);
        } finally {
          internals.ReactCurrentDispatcher.current = prevDisp;
        }
      }
      return node;
    }

    let currentTree: React.ReactNode = null;
    const renderRoot = (el: React.ReactElement) => {
      for (let pass = 0; pass < 8; pass++) {
        dirty = false;
        currentTree = renderTree(el, "root");
        const effects = pendingEffects.splice(0, pendingEffects.length);
        for (const item of effects) {
          if (typeof item.slot.cleanup === "function") item.slot.cleanup();
          const fn = item.slot.pendingEffect;
          item.slot.pendingEffect = undefined;
          if (fn) item.slot.cleanup = fn();
        }
        if (!dirty && pendingEffects.length === 0) break;
      }
      return currentTree;
    };

    const findElements = (
      node: React.ReactNode,
      pred: (el: React.ReactElement) => boolean,
      out: React.ReactElement[] = [],
    ) => {
      if (!node || typeof node !== "object") return out;
      if (Array.isArray(node)) {
        for (const c of node) findElements(c, pred, out);
        return out;
      }
      if (React.isValidElement(node)) {
        if (pred(node)) out.push(node);
        const children = (node.props as { children?: React.ReactNode })
          ?.children;
        if (children !== undefined) findElements(children, pred, out);
      }
      return out;
    };

    const enableCalls: boolean[] = [];
    const fakeClient = {
      agentAccessState: async () => ({
        status: "ok" as const,
        data: {
          enabled: false,
          allow_live_meeting: true,
          allow_past_meetings: true,
          allow_todos: false,
          recent_reads: [],
        },
      }),
      setAgentAccessEnabled: async (next: boolean) => {
        enableCalls.push(next);
        return {
          status: "ok" as const,
          data: {
            enabled: next,
            allow_live_meeting: true,
            allow_past_meetings: true,
            allow_todos: false,
            recent_reads: [],
          },
        };
      },
      setAgentAccessScope: async (
        allow_live_meeting: boolean,
        allow_past_meetings: boolean,
        allow_todos?: boolean,
      ) => ({
        status: "ok" as const,
        data: {
          enabled: true,
          allow_live_meeting,
          allow_past_meetings,
          allow_todos: Boolean(allow_todos),
          recent_reads: [],
        },
      }),
      mcpCommandLine: async () => "coco-voice --mcp-ask-user",
    };

    const prevStoreState = useSettingsStore.getState();
    const origRefresh = prevStoreState.refreshSettings;
    const origError = console.error;
    const loggedErrors: string[] = [];
    console.error = (...args: unknown[]) => {
      loggedErrors.push(args.map(String).join(" "));
    };
    useSettingsStore.setState({
      refreshSettings: async () => {
        throw new Error("settings refresh simulated failure");
      },
    });

    const el = (
      <I18nextProvider i18n={i18n}>
        <AgentAccessView client={fakeClient} pollIntervalMs={60_000} />
      </I18nextProvider>
    );

    try {
      const initialTree = renderRoot(el);
      await Promise.resolve();
      await Promise.resolve();
      const initialCheckboxes = findElements(
        initialTree,
        (n) => n.type === "input" && n.props.type === "checkbox",
      );
      expect(initialCheckboxes[0].props.checked).toBe(false);

      // Click master switch ON
      initialCheckboxes[0].props.onChange({ target: { checked: true } });
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();

      expect(enableCalls).toEqual([true]);
      const updatedTree = renderRoot(el);
      const updatedCheckboxes = findElements(
        updatedTree,
        (n) => n.type === "input" && n.props.type === "checkbox",
      );
      expect(updatedCheckboxes[0].props.checked).toBe(true);
      const scopeCards = findElements(
        updatedTree,
        (n) => n.props["data-testid"] === "agent-scope-card",
      );
      expect(scopeCards[0].props["aria-disabled"]).toBe(false);
      expect(
        loggedErrors.some((msg) =>
          msg.includes(
            "Failed to refresh settings after saving agent access switch",
          ),
        ),
      ).toBe(true);
    } finally {
      for (const n of nodes.values()) {
        for (const s of n.hooks) {
          if (s.kind === "effect" && typeof s.cleanup === "function")
            s.cleanup();
        }
      }
      console.error = origError;
      useSettingsStore.setState({ refreshSettings: origRefresh });
    }
  });

  test("H4: AgentsCanAskCard switches copy by Meetings build and aligns with AgentAccessView title", () => {
    const expectedWithMeetings =
      "When enabled, local coding agents on this Mac can show a short question in the pill so you can answer by voice. To let them read your meetings too, turn on Meetings → Agent access.";
    expect(en.settings.agentsCanAsk.descriptionWithMeetings).toBe(
      expectedWithMeetings,
    );
    expect(en.settings.agentsCanAsk.descriptionWithMeetings).toContain(
      `${en.meetings.sidebar} → ${en.sidebar.agentAccess}`,
    );

    const g = globalThis as { window?: unknown };
    const prevWindow = Object.getOwnPropertyDescriptor(globalThis, "window");
    const prevSettings = useSettingsStore.getState().settings;
    const prevInitialSettings = useSettingsStore.getInitialState().settings;
    const setMockSettings = (next: any) => {
      useSettingsStore.setState({ settings: next });
      (useSettingsStore.getInitialState() as { settings: unknown }).settings =
        next;
    };
    try {
      meetingsUi = {} as MeetingsUi;
      g.window = {
        __TAURI_OS_PLUGIN_INTERNALS__: {
          platform: "macos",
          version: "15.1.0",
          os_type: "macos",
        },
      };
      setMockSettings({
        ...(prevSettings ?? {}),
        meetings_enabled: true,
        agents_can_ask_enabled: false,
      });
      const visibleHtml = wrap(<AgentsCanAskCard />).replaceAll("&#x27;", "'");
      expect(visibleHtml).toContain(expectedWithMeetings);

      setMockSettings({
        ...(prevSettings ?? {}),
        meetings_enabled: false,
        agents_can_ask_enabled: false,
      });
      const disabledHtml = wrap(<AgentsCanAskCard />).replaceAll("&#x27;", "'");
      expect(disabledHtml).toContain(expectedWithMeetings);

      meetingsUi = null;
      g.window = {
        __TAURI_OS_PLUGIN_INTERNALS__: {
          platform: "windows",
          version: "10.0.22631",
          os_type: "windows",
        },
      };
      setMockSettings({
        ...(prevSettings ?? {}),
        meetings_enabled: true,
        agents_can_ask_enabled: false,
      });
      const nonMacHtml = wrap(<AgentsCanAskCard />).replaceAll("&#x27;", "'");
      expect(nonMacHtml).toContain(en.settings.agentsCanAsk.description);
      expect(nonMacHtml).not.toContain(expectedWithMeetings);

      const pageHtml = wrap(
        <AgentAccessView
          client={{
            agentAccessState: async () => ({
              status: "ok",
              data: {
                enabled: false,
                allow_live_meeting: true,
                allow_past_meetings: true,
                allow_todos: false,
                recent_reads: [],
              },
            }),
            setAgentAccessEnabled: async () => ({
              status: "ok",
              data: {
                enabled: false,
                allow_live_meeting: true,
                allow_past_meetings: true,
                allow_todos: false,
                recent_reads: [],
              },
            }),
            setAgentAccessScope: async () => ({
              status: "ok",
              data: {
                enabled: false,
                allow_live_meeting: true,
                allow_past_meetings: true,
                allow_todos: false,
                recent_reads: [],
              },
            }),
            mcpCommandLine: async () => "coco-voice --mcp-ask-user",
          }}
        />,
      );
      expect(pageHtml).toContain(`>${en.sidebar.agentAccess}</h2>`);
    } finally {
      meetingsUi = null;
      useSettingsStore.setState({ settings: prevSettings });
      (useSettingsStore.getInitialState() as { settings: unknown }).settings =
        prevInitialSettings;
      if (prevWindow) Object.defineProperty(globalThis, "window", prevWindow);
      else delete g.window;
    }
  });
});
