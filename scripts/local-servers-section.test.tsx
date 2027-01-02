import { describe, expect, mock, test } from "bun:test";
import React from "react";
import i18next, { type i18n as I18nInstance } from "i18next";
import { I18nContext, initReactI18next } from "react-i18next";
import { renderToStaticMarkup } from "react-dom/server";
import en from "../src/i18n/locales/en/translation.json";
import type { LocalServerStatus } from "../src/bindings";

let discoveredServers: LocalServerStatus[] = [];
let cleanupCalls: Array<[string, string]> = [];
let notesCalls: Array<[string, string]> = [];
let clearNotesCalls = 0;

mock.module("../src/bindings", () => ({
  commands: {
    discoverLocalServers: async () => ({
      status: "ok",
      data: discoveredServers,
    }),
    selectLocalServerModel: async (baseUrl: string, model: string) => {
      cleanupCalls.push([baseUrl, model]);
      return { status: "ok", data: null };
    },
    selectLocalNotesServerModel: async (baseUrl: string, model: string) => {
      notesCalls.push([baseUrl, model]);
      return { status: "ok", data: null };
    },
    clearLocalNotesServerModel: async () => {
      clearNotesCalls += 1;
      return { status: "ok", data: null };
    },
    getAvailableModels: async () => ({ status: "ok", data: [] }),
    getModelInfo: async () => ({ status: "ok", data: null }),
    getAppSettings: async () => ({ status: "ok", data: {} }),
  },
}));

mock.module("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

mock.module("sonner", () => ({
  toast: { error: () => {}, success: () => {} },
}));

const { useSettingsStore } = await import("../src/stores/settingsStore");
const { LocalServersSection } =
  await import("../src/components/settings/post-processing/PostProcessingSettings");

async function makeI18n() {
  const inst = i18next.createInstance();
  await inst.use(initReactI18next).init({
    lng: "en",
    resources: { en: { translation: en } },
    interpolation: { escapeValue: false },
  });
  return inst;
}

type Elem = React.ReactElement<Record<string, unknown>>;

function findElement(
  node: unknown,
  predicate: (el: Elem) => boolean,
): Elem | null {
  if (!node || typeof node !== "object") return null;
  if (Array.isArray(node)) {
    for (const item of node) {
      const hit = findElement(item, predicate);
      if (hit) return hit;
    }
    return null;
  }
  if (React.isValidElement<Record<string, unknown>>(node)) {
    if (predicate(node)) return node;
    return findElement(node.props.children, predicate);
  }
  return null;
}

/** Minimal React hook harness to drive LocalServersSection's useEffect + discoverLocalServers without serversOverride. */
function mountLocalServers(i18n: I18nInstance) {
  const states: unknown[] = [];
  const refs: Array<{ current: unknown }> = [];
  const effects: Array<{ deps?: readonly unknown[] }> = [];
  const callbacks: Array<{ fn: unknown; deps?: readonly unknown[] }> = [];
  let stateCursor = 0;
  let refCursor = 0;
  let effectCursor = 0;
  let cbCursor = 0;

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const reactAny = React as any;
  const r18 =
    reactAny.__SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED
      ?.ReactCurrentDispatcher;
  const r19 =
    reactAny.__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE;
  const getDisp = () => (r18 ? r18.current : r19.H);
  const setDisp = (d: unknown) => {
    if (r18) r18.current = d;
    else r19.H = d;
  };
  const origDispatcher = getDisp();

  const depsChanged = (
    prev?: readonly unknown[],
    next?: readonly unknown[],
  ) => {
    if (!prev || !next || prev.length !== next.length) return true;
    return next.some((v, i) => !Object.is(prev[i], v));
  };

  let tree: React.ReactNode = null;
  const render = () => {
    stateCursor = 0;
    refCursor = 0;
    effectCursor = 0;
    cbCursor = 0;
    const pendingEffects: Array<{
      idx: number;
      fn: () => void | (() => void);
      deps?: readonly unknown[];
    }> = [];
    setDisp({
      useState<T>(init: T | (() => T)): [T, (next: T | ((p: T) => T)) => void] {
        const idx = stateCursor++;
        if (idx >= states.length) {
          states[idx] = typeof init === "function" ? (init as () => T)() : init;
        }
        return [
          states[idx] as T,
          (next: T | ((p: T) => T)) => {
            states[idx] =
              typeof next === "function"
                ? (next as (p: T) => T)(states[idx] as T)
                : next;
          },
        ];
      },
      useEffect(fn: () => void | (() => void), deps?: readonly unknown[]) {
        const idx = effectCursor++;
        const prev = effects[idx];
        if (!prev || depsChanged(prev.deps, deps)) {
          pendingEffects.push({ idx, fn, deps });
        }
      },
      useLayoutEffect() {},
      useRef<T>(init: T) {
        const idx = refCursor++;
        if (idx >= refs.length) refs[idx] = { current: init };
        return refs[idx];
      },
      useCallback<T>(fn: T, deps?: readonly unknown[]) {
        const idx = cbCursor++;
        const prev = callbacks[idx];
        if (!prev || depsChanged(prev.deps, deps)) {
          callbacks[idx] = { fn, deps };
        }
        return callbacks[idx].fn as T;
      },
      useMemo<T>(fn: () => T) {
        return fn();
      },
      useContext(ctx: unknown) {
        return ctx === I18nContext
          ? { i18n }
          : (ctx as { _currentValue?: unknown })._currentValue;
      },
      useSyncExternalStore<T>(_sub: unknown, getSnap: () => T): T {
        return getSnap();
      },
      useDebugValue() {},
    });
    try {
      tree = (LocalServersSection as (props: Record<string, never>) => Elem)(
        {},
      );
    } finally {
      setDisp(origDispatcher);
    }
    for (const eff of pendingEffects) {
      effects[eff.idx] = { deps: eff.deps };
      eff.fn();
    }
    return tree;
  };

  return {
    render,
    html: () => renderToStaticMarkup(tree as React.ReactElement),
    getTree: () => tree,
  };
}

function setSettings(patch: Record<string, unknown>) {
  const prev = useSettingsStore.getState();
  const next = {
    isLoading: false,
    refreshSettings: async () => {},
    settings: {
      post_process_provider_id: "local_llm",
      post_process_providers: [
        {
          id: "custom",
          label: "Custom",
          base_url: "http://127.0.0.1:1234/v1",
        },
      ],
      post_process_models: {},
      meeting_notes_local_server_url: null,
      meeting_notes_local_server_model: null,
      ...patch,
    } as never,
  };
  Object.assign(useSettingsStore.getInitialState(), next);
  useSettingsStore.setState(next);
  return () => {
    Object.assign(useSettingsStore.getInitialState(), prev);
    useSettingsStore.setState(prev);
  };
}

describe("LocalServersSection (Marcus design round)", () => {
  test("loads via discoverLocalServers, shows metadata, independent clean-up/notes actions, and disabled clean-up with reason for notes-only model", async () => {
    const i18n = await makeI18n();
    cleanupCalls = [];
    notesCalls = [];
    clearNotesCalls = 0;
    discoveredServers = [
      {
        server_id: "lm_studio",
        label: "LM Studio / Bionic",
        base_url: "http://127.0.0.1:1234/v1",
        reachable: true,
        models: [
          {
            server_id: "lm_studio",
            server_label: "LM Studio / Bionic",
            base_url: "http://127.0.0.1:1234/v1",
            id: "qwen/qwen4-35b-a3b",
            size_bytes: 21_474_836_480,
            cleanup_eligible: true,
            notes_eligible: true,
            supports_thinking_off: true,
          },
          {
            server_id: "lm_studio",
            server_label: "LM Studio / Bionic",
            base_url: "http://127.0.0.1:1234/v1",
            id: "muse-glimmer-1.5-30b-assistant",
            size_bytes: null,
            cleanup_eligible: false,
            notes_eligible: true,
            supports_thinking_off: false,
          },
        ],
      },
    ];

    const restore = setSettings({});
    try {
      const view = mountLocalServers(i18n);
      view.render();
      await Promise.resolve();
      await Promise.resolve();
      view.render();

      const html = view.html();
      // Name, capability, size, and reachability on every row.
      expect(html).toContain("qwen/qwen4-35b-a3b");
      expect(html).toContain("Clean-up &amp; notes");
      expect(html).toContain("20 GB");
      expect(html).toContain("Reachable");

      expect(html).toContain("muse-glimmer-1.5-30b-assistant");
      expect(html).toContain("Notes only");
      expect(html).toContain("Size not reported");

      // Notes-only model shows clean-up action switched off with reason, and notes action enabled.
      const museCleanupBtn = findElement(
        view.getTree(),
        (el) =>
          el.props["data-testid"] ===
          "use-for-cleanup-muse-glimmer-1.5-30b-assistant",
      );
      expect(museCleanupBtn).not.toBeNull();
      expect(museCleanupBtn?.props.disabled).toBe(true);
      expect(html).toContain("Thinking stays on. Notes only.");

      const museNotesBtn = findElement(
        view.getTree(),
        (el) =>
          el.props["data-testid"] ===
          "use-for-notes-muse-glimmer-1.5-30b-assistant",
      );
      expect(museNotesBtn).not.toBeNull();
      expect(museNotesBtn?.props.disabled).toBe(false);

      // Clicking "Use for clean-up" calls ONLY selectLocalServerModel.
      const qwenCleanupBtn = findElement(
        view.getTree(),
        (el) =>
          el.props["data-testid"] === "use-for-cleanup-qwen/qwen4-35b-a3b",
      );
      expect(qwenCleanupBtn).not.toBeNull();
      expect(qwenCleanupBtn?.props.disabled).toBe(false);
      (qwenCleanupBtn?.props.onClick as () => void)();
      await Promise.resolve();
      expect(cleanupCalls).toEqual([
        ["http://127.0.0.1:1234/v1", "qwen/qwen4-35b-a3b"],
      ]);
      expect(notesCalls).toEqual([]);

      // Clean-up selected does NOT mark Notes selected.
      restore();
      const restoreCleanupOnly = setSettings({
        post_process_provider_id: "custom",
        post_process_models: { custom: "qwen/qwen4-35b-a3b" },
      });
      try {
        view.render();
        const afterCleanupHtml = view.html();
        expect(afterCleanupHtml).toContain("Clean-up selected");
        expect(afterCleanupHtml).not.toContain("Notes selected");

        // Clicking "Use for notes" on Muse Glimmer calls ONLY selectLocalNotesServerModel.
        const museNotesBtn2 = findElement(
          view.getTree(),
          (el) =>
            el.props["data-testid"] ===
            "use-for-notes-muse-glimmer-1.5-30b-assistant",
        );
        (museNotesBtn2?.props.onClick as () => void)();
        await Promise.resolve();
        expect(notesCalls).toEqual([
          ["http://127.0.0.1:1234/v1", "muse-glimmer-1.5-30b-assistant"],
        ]);
        expect(cleanupCalls.length).toBe(1);
      } finally {
        restoreCleanupOnly();
      }

      // Independent selected states coexist across different models.
      const restoreBoth = setSettings({
        post_process_provider_id: "custom",
        post_process_models: { custom: "qwen/qwen4-35b-a3b" },
        meeting_notes_local_server_url: "http://127.0.0.1:1234/v1",
        meeting_notes_local_server_model: "muse-glimmer-1.5-30b-assistant",
      });
      try {
        view.render();
        const bothHtml = view.html();
        expect(bothHtml).toContain(
          'data-testid="cleanup-selected-qwen/qwen4-35b-a3b"',
        );
        expect(bothHtml).toContain("Clean-up selected");
        expect(bothHtml).toContain(
          'data-testid="notes-selected-muse-glimmer-1.5-30b-assistant"',
        );
        expect(bothHtml).toContain("Notes selected");
        expect(bothHtml).toContain("Use in-app model");

        const resetBtn = findElement(
          view.getTree(),
          (el) =>
            el.props["data-testid"] ===
            "clear-notes-muse-glimmer-1.5-30b-assistant",
        );
        (resetBtn?.props.onClick as () => void)();
        await Promise.resolve();
        expect(clearNotesCalls).toBe(1);
      } finally {
        restoreBoth();
      }
    } finally {
      restore();
    }
  });

  test("shows saved offline model as Not reachable while keeping its selection and uses exact fallback copy", async () => {
    const i18n = await makeI18n();
    discoveredServers = [
      {
        server_id: "lm_studio",
        label: "LM Studio / Bionic",
        base_url: "http://127.0.0.1:1234/v1",
        reachable: false,
        models: [],
      },
    ];
    const restore = setSettings({
      meeting_notes_local_server_url: "http://127.0.0.1:1234/v1",
      meeting_notes_local_server_model: "muse-glimmer-1.5-30b-assistant",
    });
    try {
      const view = mountLocalServers(i18n);
      view.render();
      await Promise.resolve();
      await Promise.resolve();
      view.render();

      const html = view.html();
      expect(html).toContain("muse-glimmer-1.5-30b-assistant");
      expect(html).toContain("Not reachable");
      expect(html).toContain("Notes selected");
      expect(html).toContain("Use in-app model");
      expect(en.v022.localServers.notesFallbackNotice).toBe(
        "Using on-device model for this note",
      );
    } finally {
      restore();
    }
  });

  test("hides notes action and shows Clean-up only when backend marks notes_eligible false (Windows/Linux)", async () => {
    const i18n = await makeI18n();
    discoveredServers = [
      {
        server_id: "lm_studio",
        label: "LM Studio / Bionic",
        base_url: "http://127.0.0.1:1234/v1",
        reachable: true,
        models: [
          {
            server_id: "lm_studio",
            server_label: "LM Studio / Bionic",
            base_url: "http://127.0.0.1:1234/v1",
            id: "qwen/qwen4-35b-a3b",
            size_bytes: 21_474_836_480,
            cleanup_eligible: true,
            notes_eligible: false,
            supports_thinking_off: true,
          },
        ],
      },
    ];
    const restore = setSettings({});
    try {
      const view = mountLocalServers(i18n);
      view.render();
      await Promise.resolve();
      await Promise.resolve();
      view.render();

      const html = view.html();
      expect(html).toContain("Local servers on this computer");
      expect(html).not.toContain("Local servers on this Mac");
      expect(html).toContain("Clean-up only");
      expect(html).toContain("Use for clean-up");
      expect(html).not.toContain("Use for notes");
      expect(html).not.toContain("Clean-up &amp; notes");
    } finally {
      restore();
    }
  });
});
