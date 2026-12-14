import { describe, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import i18next from "i18next";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { I18nextProvider, initReactI18next } from "react-i18next";

const enPath = join(
  import.meta.dir,
  "..",
  "src",
  "i18n",
  "locales",
  "en",
  "translation.json",
);
const en = JSON.parse(readFileSync(enPath, "utf8")) as {
  meetings: {
    consent: {
      announcement: string;
      announcementAgentOn: string;
      copyAnnouncement: string;
    };
    storage: {
      addAudioButton: string;
    };
    agent: {
      activeBeforeCaptureNotice: string;
    };
  };
};

let mockedAgentAccessEnabled = false;

mock.module("../src/hooks/useSettings", () => ({
  useSettings: () => ({
    settings: { agent_access_enabled: mockedAgentAccessEnabled },
    isLoading: false,
    isUpdating: () => false,
    audioDevices: [],
    outputDevices: [],
    audioFeedbackEnabled: false,
    postProcessModelOptions: {},
    updateSetting: async () => {},
    resetSetting: async () => {},
    refreshSettings: async () => {},
    refreshAudioDevices: async () => {},
    refreshOutputDevices: async () => {},
    updateBinding: async () => {},
    resetBinding: async () => {},
    getSetting: () => undefined,
    setPostProcessProvider: async () => {},
    updatePostProcessBaseUrl: async () => {},
  }),
}));

mock.module("../src/bindings.meetings", () => ({
  commands: {
    agentAccessState: async () => ({
      status: "ok",
      data: {
        enabled: mockedAgentAccessEnabled,
        allow_live_meeting: true,
        allow_past_meetings: true,
        allow_todos: false,
        recent_reads: [],
      },
    }),
  },
}));

const i18n = i18next.createInstance();
await i18n
  .use(initReactI18next)
  .init({ lng: "en", resources: { en: { translation: en } } });

const { ConsentDialog } =
  await import("../src/components/meetings/MeetingEntryPanels");
const { AddAudioControl } =
  await import("../src/components/meetings/MeetingHistoryExtras");

interface HookSlot {
  kind: "state" | "ref" | "effect" | "memo" | "callback";
  value?: unknown;
  deps?: unknown[];
  pendingEffect?: () => (() => void) | void;
  cleanup?: (() => void) | void;
}

interface MountedHarness {
  render: (el: React.ReactElement) => React.ReactNode;
  findElements: (
    pred: (el: React.ReactElement) => boolean,
  ) => React.ReactElement[];
  toMarkup: () => string;
  flush: () => void;
}

function createHarness(): MountedHarness {
  const internals = (
    React as unknown as {
      __SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED: {
        ReactCurrentDispatcher: { current: unknown };
      };
    }
  ).__SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED;

  const nodes = new Map<
    string,
    { type: (...a: unknown[]) => React.ReactNode; hooks: HookSlot[] }
  >();
  const pendingEffects: Array<{ slot: HookSlot }> = [];
  let dirty = false;
  let rootEl: React.ReactElement | null = null;
  let currentTree: React.ReactNode = null;

  const depsChanged = (prev?: unknown[], next?: unknown[]) => {
    if (!prev || !next) return true;
    if (prev.length !== next.length) return true;
    return prev.some((v, i) => !Object.is(v, next[i]));
  };

  const renderNode = (
    node: React.ReactNode,
    keyPath: string,
  ): React.ReactNode => {
    if (node == null || typeof node === "boolean") return node;
    if (typeof node === "string" || typeof node === "number") return node;
    if (Array.isArray(node)) {
      return node.map((child, idx) => renderNode(child, `${keyPath}[${idx}]`));
    }
    if (!React.isValidElement(node)) return node;
    const t = node.type;
    if (t === React.Fragment) {
      return renderNode(
        (node.props as { children?: React.ReactNode })?.children,
        `${keyPath}.frag`,
      );
    }
    if (typeof t === "object" && t !== null && "_context" in t) {
      const ctx = (t as { _context: { _currentValue: unknown } })._context;
      const prevVal = ctx._currentValue;
      ctx._currentValue = (node.props as { value: unknown }).value;
      try {
        return renderNode(
          (node.props as { children?: React.ReactNode })?.children,
          `${keyPath}.ctx`,
        );
      } finally {
        ctx._currentValue = prevVal;
      }
    }
    if (typeof t === "string") {
      const p = node.props as { children?: React.ReactNode };
      if (p?.children === undefined) return node;
      const rendered = renderNode(p.children, `${keyPath}.${t}`);
      return Array.isArray(rendered)
        ? React.cloneElement(node, undefined, ...rendered)
        : React.cloneElement(node, undefined, rendered);
    }
    if (typeof t === "function") {
      const fn = t as (p: unknown) => React.ReactNode;
      const nodeKey = `${keyPath}:${fn.name || "fn"}`;
      let stateNode = nodes.get(nodeKey);
      if (!stateNode || stateNode.type !== fn) {
        stateNode = { type: fn, hooks: [] };
        nodes.set(nodeKey, stateNode);
      }
      let hookIdx = 0;
      const dispatcher = {
        useState<T>(
          init: T | (() => T),
        ): [T, (next: T | ((p: T) => T)) => void] {
          const i = hookIdx++;
          let slot = stateNode!.hooks[i];
          if (!slot) {
            slot = {
              kind: "state",
              value: typeof init === "function" ? (init as () => T)() : init,
            };
            stateNode!.hooks[i] = slot;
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
          let slot = stateNode!.hooks[i];
          if (!slot) {
            slot = { kind: "ref", value: { current: init } };
            stateNode!.hooks[i] = slot;
          }
          return slot.value as { current: T };
        },
        useEffect(cb: () => (() => void) | void, deps?: unknown[]) {
          const i = hookIdx++;
          let slot = stateNode!.hooks[i];
          if (!slot) {
            slot = { kind: "effect", deps, pendingEffect: cb };
            stateNode!.hooks[i] = slot;
            pendingEffects.push({ slot });
          } else if (depsChanged(slot.deps, deps)) {
            slot.deps = deps;
            slot.pendingEffect = cb;
            pendingEffects.push({ slot });
          }
        },
        useMemo<T>(factory: () => T, deps?: unknown[]): T {
          const i = hookIdx++;
          let slot = stateNode!.hooks[i];
          if (!slot || depsChanged(slot.deps, deps)) {
            slot = { kind: "memo", value: factory(), deps };
            stateNode!.hooks[i] = slot;
          }
          return slot.value as T;
        },
        useCallback<T>(fnArg: T, deps?: unknown[]): T {
          const i = hookIdx++;
          let slot = stateNode!.hooks[i];
          if (!slot || depsChanged(slot.deps, deps)) {
            slot = { kind: "callback", value: fnArg, deps };
            stateNode!.hooks[i] = slot;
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
      const prev = internals.ReactCurrentDispatcher.current;
      internals.ReactCurrentDispatcher.current = dispatcher;
      try {
        return renderNode(fn(node.props), nodeKey);
      } finally {
        internals.ReactCurrentDispatcher.current = prev;
      }
    }
    return node;
  };

  const flush = () => {
    if (!rootEl) return;
    for (let pass = 0; pass < 8; pass++) {
      dirty = false;
      currentTree = renderNode(rootEl, "root");
      const effects = pendingEffects.splice(0, pendingEffects.length);
      for (const item of effects) {
        if (typeof item.slot.cleanup === "function") item.slot.cleanup();
        const fn = item.slot.pendingEffect;
        item.slot.pendingEffect = undefined;
        if (fn) item.slot.cleanup = fn();
      }
      if (!dirty && pendingEffects.length === 0) break;
    }
  };

  const findIn = (
    node: React.ReactNode,
    pred: (el: React.ReactElement) => boolean,
    out: React.ReactElement[],
  ) => {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) {
      for (const child of node) findIn(child, pred, out);
      return;
    }
    if (React.isValidElement(node)) {
      if (pred(node)) out.push(node);
      const children = (node.props as { children?: React.ReactNode })?.children;
      if (children !== undefined) findIn(children, pred, out);
    }
  };

  return {
    render(el: React.ReactElement) {
      rootEl = el;
      flush();
      return currentTree;
    },
    findElements(pred) {
      const out: React.ReactElement[] = [];
      findIn(currentTree, pred, out);
      return out;
    },
    toMarkup() {
      return renderToStaticMarkup(<>{currentTree}</>).replaceAll("&#x27;", "'");
    },
    flush,
  };
}

function textOf(node: React.ReactNode): string {
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(textOf).join("");
  if (React.isValidElement(node)) {
    return textOf((node.props as { children?: React.ReactNode })?.children);
  }
  return "";
}

describe("Consent announcement reflects agent access state", () => {
  test("ConsentDialog shows and copies announcement vs announcementAgentOn from en translation", () => {
    const offAnnouncement = en.meetings.consent.announcement;
    const onAnnouncement = en.meetings.consent.announcementAgentOn;
    expect(offAnnouncement.length).toBeGreaterThan(10);
    expect(onAnnouncement.length).toBeGreaterThan(10);
    expect(onAnnouncement).not.toBe(offAnnouncement);

    for (const [enabled, expectedText] of [
      [false, offAnnouncement],
      [true, onAnnouncement],
    ] as const) {
      const copied: string[] = [];
      const h = createHarness();
      h.render(
        <I18nextProvider i18n={i18n}>
          <ConsentDialog
            open={true}
            agentAccessEnabled={enabled}
            onConfirmStart={() => {}}
            onCancel={() => {}}
            onCopyAnnouncement={(txt) => copied.push(txt)}
          />
        </I18nextProvider>,
      );

      const html = h.toMarkup();
      expect(html).toContain(expectedText);

      const [copyBtn] = h.findElements(
        (el) =>
          el.type === "button" &&
          textOf(el).includes(en.meetings.consent.copyAnnouncement),
      );
      expect(copyBtn).toBeDefined();
      (copyBtn.props as { onClick: () => void }).onClick();
      expect(copied).toEqual([expectedText]);
    }
  });

  test("AddAudioControl passes live agent access state into ConsentDialog", () => {
    mockedAgentAccessEnabled = true;
    const hOn = createHarness();
    hOn.render(
      <I18nextProvider i18n={i18n}>
        <AddAudioControl onConfirmAppendAudio={() => {}} />
      </I18nextProvider>,
    );

    const [openOnBtn] = hOn.findElements(
      (el) =>
        el.type === "button" &&
        textOf(el).includes(en.meetings.storage.addAudioButton),
    );
    expect(openOnBtn).toBeDefined();
    (openOnBtn.props as { onClick: () => void }).onClick();
    hOn.flush();

    const htmlOn = hOn.toMarkup();
    expect(htmlOn).toContain(en.meetings.consent.announcementAgentOn);
    expect(htmlOn).toContain('data-testid="agent-access-active-notice"');
    expect(htmlOn).toContain(en.meetings.agent.activeBeforeCaptureNotice);

    mockedAgentAccessEnabled = false;
    const hOff = createHarness();
    hOff.render(
      <I18nextProvider i18n={i18n}>
        <AddAudioControl onConfirmAppendAudio={() => {}} />
      </I18nextProvider>,
    );

    const [openOffBtn] = hOff.findElements(
      (el) =>
        el.type === "button" &&
        textOf(el).includes(en.meetings.storage.addAudioButton),
    );
    expect(openOffBtn).toBeDefined();
    (openOffBtn.props as { onClick: () => void }).onClick();
    hOff.flush();

    const htmlOff = hOff.toMarkup();
    expect(htmlOff).toContain(en.meetings.consent.announcement);
    expect(htmlOff).not.toContain('data-testid="agent-access-active-notice"');
  });
});
