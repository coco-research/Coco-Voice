import { afterEach, describe, expect, mock, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import React from "react";
import i18next from "i18next";
import { initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";
import type {
  MeetingNotesSnapshot,
  MeetingSegmentView,
  MeetingStatus,
  Result,
} from "../src/bindings.meetings";
import type { MeetingListItem } from "../src/components/meetings/MeetingsList";

const root = join(import.meta.dir, "..");
const g = globalThis as Record<string, unknown>;
const noop = () => {};
const noopAsync = async () => null;
g.document ??= { addEventListener: noop, removeEventListener: noop };
g.window ??= {
  addEventListener: noop,
  removeEventListener: noop,
  dispatchEvent: () => true,
};

const i18nInst = i18next.createInstance();
await i18nInst.use(initReactI18next).init({
  lng: "en",
  resources: { en: { translation: en } },
  interpolation: { escapeValue: false },
});

mock.module("react-i18next", () => ({
  useTranslation: () => ({
    t: (k: string, o?: unknown) =>
      i18nInst.t(k, o as Record<string, unknown>) as string,
    i18n: i18nInst,
  }),
  initReactI18next,
  Trans: ({ children }: { children?: React.ReactNode }) => children ?? null,
}));
mock.module("@tauri-apps/api/core", () => ({
  invoke: async () => [],
  transformCallback: () => 0,
  Channel: class {},
  Resource: class {},
  SERIALIZE_TO_IPC_FN: "__TAURI_TO_IPC_KEY__",
  convertFileSrc: (s: string) => s,
}));
mock.module("@tauri-apps/api/event", () => ({
  listen: async () => noop,
  emit: noopAsync,
}));
mock.module("@tauri-apps/plugin-dialog", () => ({
  save: noopAsync,
  open: noopAsync,
}));
mock.module("../src/hooks/useSettings", () => ({
  useSettings: () => ({ settings: { push_to_talk: true, bindings: {} } }),
}));
mock.module("../src/components/meetings/gate", () => ({
  SPEAKER_SPLIT_ENABLED: false,
  useMeetingsUi: () => null,
  useSpeakerSplitSection: () => null,
  buildSpeakerNameMapFromSlots: () => ({}),
}));

const MEETING: MeetingListItem = {
  id: 42,
  title: "Weekly product sync",
  started_at: 1_700_003_600,
  ended_at: 1_700_005_400,
  notes_ready: false,
};
const SEGMENTS: MeetingSegmentView[] = [
  {
    id: 1,
    meeting_id: 42,
    channel: "me",
    start_ms: 1_000,
    end_ms: 4_000,
    text: "Synthetic speaker line.",
  },
];
const FAILED_SNAPSHOT: MeetingNotesSnapshot = {
  meeting_id: 42,
  state: "failed",
  progress_label: null,
  progress_step: null,
  progress_total: null,
  elapsed_secs: 0,
  estimate_secs: null,
  time_to_notes_secs: null,
  failure_reason: "transcription_failed",
  notepad_text: "",
  lines: [],
  oversized_count: 0,
};
const makeStatus = (
  state: MeetingStatus["state"],
  meetingId: number | null,
): MeetingStatus => ({
  state,
  elapsed_secs: meetingId ? 90 : 0,
  attendees: [],
  meeting_id: meetingId,
  mic_name: null,
  warnings: [],
});
const PAUSED = makeStatus("paused", 42);
const IDLE = makeStatus("idle", null);

type Res<T> = Promise<Result<T, string>>;
const ok =
  <T,>(data: T) =>
  async () => ({ status: "ok" as const, data });
let currentStatus: MeetingStatus = IDLE;
let retryFn: (id: number) => Res<MeetingNotesSnapshot> = ok(FAILED_SNAPSHOT);
let consentFn: (id: number) => Res<number> = ok(77);
let confirmFn: (id: number, tok: number) => Res<MeetingStatus> = ok(PAUSED);
let appendFn: (id: number) => Res<MeetingStatus> = ok(PAUSED);
const calls = {
  retry: [] as number[],
  consent: [] as number[],
  confirm: [] as Array<[number, number]>,
  append: [] as number[],
};
const resetMocks = () => {
  currentStatus = IDLE;
  calls.retry = [];
  calls.consent = [];
  calls.confirm = [];
  calls.append = [];
};

mock.module("../src/bindings.meetings", () => ({
  commands: {
    meetingStatus: async () => currentStatus,
    meetingNotesSnapshot: ok(FAILED_SNAPSHOT),
    meetingSegments: ok(SEGMENTS),
    currentMeetingOffer: ok(null),
    getMeetingCustomWords: ok([]),
    setMeetingOfferVisible: ok(null),
    agentAccessState: ok({ enabled: false }),
    listMeetingSpeakers: ok([]),
    listMeetingFolders: ok([]),
    listMeetingTodos: ok([]),
    closeUpcomingMeetings: ok(null),
    saveMeetingNotepad: ok(null),
    retryMeetingNotes: (id: number) => (calls.retry.push(id), retryFn(id)),
    requestAppendMeetingConsent: (id: number) => (
      calls.consent.push(id),
      consentFn(id)
    ),
    confirmAppendMeetingAudio: (id: number, tok: number) => (
      calls.confirm.push([id, tok]),
      confirmFn(id, tok)
    ),
    appendMeetingAudio: (id: number) => (calls.append.push(id), appendFn(id)),
  },
}));

const { MeetingsList } =
  await import("../src/components/meetings/MeetingsList");
const { RecordMeetingPage } =
  await import("../src/components/meetings/RecordMeetingPage");

type Elem = React.ReactElement<Record<string, unknown>>;

function mountAppTree(rootFactory: () => React.ReactNode) {
  type Bag = {
    type: unknown;
    s: unknown[];
    r: Array<{ current: unknown }>;
    c: Array<{ fn: unknown; d?: readonly unknown[] }>;
    m: Array<{ v: unknown; d?: readonly unknown[] }>;
    e: Array<{ d?: readonly unknown[]; clean?: void | (() => void) }>;
  };
  const bags = new Map<string, Bag>();
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const rAny = React as any;
  const r18 =
    rAny.__SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED
      ?.ReactCurrentDispatcher;
  const r19 =
    rAny.__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE;
  const setDisp = (d: unknown) => (r18 ? (r18.current = d) : (r19.H = d));
  const orig = r18 ? r18.current : r19.H;
  const diff = (a?: readonly unknown[], b?: readonly unknown[]) =>
    !a || !b || a.length !== b.length || a.some((v, i) => !Object.is(v, b[i]));
  let tree: React.ReactNode = null;

  const rerender = () => {
    const alive = new Set<string>();
    const pending: Array<() => void> = [];
    const walk = (node: React.ReactNode, path: string): React.ReactNode => {
      if (node == null || typeof node !== "object") return node;
      if (Array.isArray(node))
        return node.map((c, i) => walk(c, `${path}[${i}]`));
      if (!("type" in node)) return node;
      const el = node as Elem;
      if (el.type === React.Fragment)
        return walk(el.props.children as React.ReactNode, `${path}.F`);
      if (typeof el.type === "function") {
        const k = `${path}/${(el.type as { name?: string }).name || "F"}${el.key != null ? `#${String(el.key)}` : ""}`;
        alive.add(k);
        let b = bags.get(k);
        if (!b || b.type !== el.type) {
          b?.e.forEach((x) => x?.clean?.());
          b = { type: el.type, s: [], r: [], c: [], m: [], e: [] };
          bags.set(k, b);
        }
        const cur = b;
        let si = 0,
          ri = 0,
          ci = 0,
          mi = 0,
          ei = 0;
        setDisp({
          useState: <T,>(init: T | (() => T)) => {
            const i = si++;
            if (i >= cur.s.length)
              cur.s[i] =
                typeof init === "function" ? (init as () => T)() : init;
            return [
              cur.s[i] as T,
              (n: T | ((p: T) => T)) => {
                cur.s[i] =
                  typeof n === "function"
                    ? (n as (p: T) => T)(cur.s[i] as T)
                    : n;
              },
            ];
          },
          useEffect: (
            fn: () => void | (() => void),
            d?: readonly unknown[],
          ) => {
            const i = ei++;
            if (!cur.e[i] || diff(cur.e[i].d, d))
              pending.push(() => {
                cur.e[i]?.clean?.();
                cur.e[i] = { d, clean: fn() };
              });
          },
          useRef: <T,>(init: T) => (cur.r[ri++] ??= { current: init }),
          useCallback: <T,>(fn: T, d?: readonly unknown[]) => {
            const i = ci++;
            if (!cur.c[i] || diff(cur.c[i].d, d)) cur.c[i] = { fn, d };
            return cur.c[i].fn as T;
          },
          useMemo: <T,>(fn: () => T, d?: readonly unknown[]) => {
            const i = mi++;
            if (!cur.m[i] || diff(cur.m[i].d, d)) cur.m[i] = { v: fn(), d };
            return cur.m[i].v as T;
          },
          useContext: (ctx: { _currentValue?: unknown }) => ctx._currentValue,
          useSyncExternalStore: <T,>(_s: unknown, snap: () => T) => snap(),
          useId: () => `id-${k}`,
          useTransition: () => [false, (fn: () => void) => fn()],
          useDeferredValue: <T,>(v: T) => v,
          useLayoutEffect: noop,
          useDebugValue: noop,
          useInsertionEffect: noop,
          useImperativeHandle: noop,
        });
        let out: React.ReactNode;
        try {
          out = (el.type as (p: Record<string, unknown>) => React.ReactNode)(
            el.props,
          );
        } finally {
          setDisp(orig);
        }
        return walk(out, k);
      }
      if (el.props && "children" in el.props) {
        const w = walk(
          el.props.children as React.ReactNode,
          `${path}.${String(el.type)}`,
        );
        return Array.isArray(w)
          ? React.cloneElement(el, undefined, ...w)
          : React.cloneElement(el, undefined, w);
      }
      return el;
    };
    tree = walk(rootFactory(), "r");
    for (const [k, b] of [...bags.entries()]) {
      if (!alive.has(k)) {
        b.e.forEach((x) => x?.clean?.());
        bags.delete(k);
      }
    }
    pending.forEach((run) => run());
    return tree;
  };
  const unmount = () => {
    bags.forEach((b) => b.e.forEach((x) => x?.clean?.()));
    bags.clear();
  };
  const flush = async () => {
    for (let i = 0; i < 4; i += 1) {
      await new Promise((r) => setTimeout(r, 0));
      rerender();
    }
  };
  rerender();
  return { getTree: () => tree, rerender, flush, unmount };
}

function collect(node: React.ReactNode, out: Elem[] = []): Elem[] {
  if (node == null || typeof node !== "object") return out;
  if (Array.isArray(node)) node.forEach((c) => collect(c, out));
  else if ("type" in node) {
    const el = node as Elem;
    out.push(el);
    if (el.props && "children" in el.props)
      collect(el.props.children as React.ReactNode, out);
  }
  return out;
}

const textOf = (n: React.ReactNode): string =>
  n == null || typeof n === "boolean"
    ? ""
    : typeof n === "string" || typeof n === "number"
      ? String(n)
      : Array.isArray(n)
        ? n.map(textOf).join("")
        : typeof n === "object" && "props" in n
          ? textOf((n as Elem).props.children as React.ReactNode)
          : "";

const alertsIn = (t: React.ReactNode) =>
  collect(t)
    .filter((e) => e.type === "p" && e.props.role === "alert")
    .map((e) => textOf(e).trim());

const findByTestId = (t: React.ReactNode, id: string) =>
  collect(t).find((e) => e.props["data-testid"] === id);

async function confirmAddAudio(app: ReturnType<typeof mountAppTree>) {
  const openBtn = collect(
    findByTestId(app.getTree(), "add-audio-control"),
  ).find((e) => e.type === "button" && textOf(e).includes("Add audio"));
  expect(openBtn).toBeDefined();
  (openBtn!.props.onClick as () => void)();
  app.rerender();
  const confirmBtn = collect(
    findByTestId(app.getTree(), "frame-2-consent"),
  ).find((e) => e.type === "button" && textOf(e).includes("Start recording"));
  expect(confirmBtn).toBeDefined();
  (confirmBtn!.props.onClick as () => void)();
  await app.flush();
}

async function withSession(
  factory: () => React.ReactNode,
  fn: (app: ReturnType<typeof mountAppTree>, logs: string[]) => Promise<void>,
) {
  const logs: string[] = [];
  const orig = console.error;
  console.error = (...a: unknown[]) => logs.push(a.map(String).join(" "));
  const app = mountAppTree(factory);
  try {
    await fn(app, logs);
  } finally {
    app.unmount();
    console.error = orig;
  }
}

const detailView = () => (
  <MeetingsList
    initialItems={[MEETING]}
    initialSelectedMeeting={MEETING}
    initialDetailNotes={FAILED_SNAPSHOT}
    initialDetailSegments={SEGMENTS}
  />
);

const walkSource = (dir: string): string[] =>
  readdirSync(dir).flatMap((n) => {
    const full = join(dir, n);
    return statSync(full).isDirectory()
      ? walkSource(full)
      : /\.(ts|tsx|css)$/.test(n)
        ? [full]
        : [];
  });

afterEach(resetMocks);

describe("meeting detail errors and layout cleanup", () => {
  test("retry-notes error shows meeting alert and logs code only", async () => {
    const canary = "CANARY_SECRET_TRANSCRIPT_RETRY";
    retryFn = async () => ({
      status: "error",
      error: `retry_failed: ${canary}`,
    });
    await withSession(detailView, async (app, logs) => {
      const btn = findByTestId(app.getTree(), "notes-retry-btn");
      expect(btn).toBeDefined();
      (btn!.props.onClick as () => void)();
      await app.flush();
      expect(calls.retry).toEqual([42]);
      expect(alertsIn(app.getTree())).toContain(en.meetings.notes.failed);
      expect(logs.join("\n")).toContain("retry_failed");
      expect(logs.join("\n")).not.toContain(canary);
    });
  });

  test("add-audio confirm error shows meeting alert and logs code only", async () => {
    const canary = "CANARY_SECRET_TRANSCRIPT_CONFIRM";
    consentFn = ok(77);
    confirmFn = async () => ({
      status: "error",
      error: `append_busy: ${canary}`,
    });
    await withSession(detailView, async (app, logs) => {
      await confirmAddAudio(app);
      expect(calls.consent).toEqual([42]);
      expect(calls.confirm).toEqual([[42, 77]]);
      expect(calls.append).toEqual([]);
      expect(alertsIn(app.getTree())).toContain(
        en.meetings.consent.cannotStart,
      );
      expect(logs.join("\n")).toContain("append_busy");
      expect(logs.join("\n")).not.toContain(canary);
    });
  });

  test("RecordMeetingPage onAppendAudio error shows alert and logs code only", async () => {
    const canary = "CANARY_SECRET_TRANSCRIPT_RECORD_APPEND";
    currentStatus = PAUSED;
    appendFn = async () => ({
      status: "error",
      error: `device_busy: ${canary}`,
    });
    await withSession(
      () => <RecordMeetingPage />,
      async (app, logs) => {
        await app.flush();
        await confirmAddAudio(app);
        expect(calls.append).toEqual([42]);
        expect(alertsIn(app.getTree())).toContain(
          en.meetings.consent.cannotStart,
        );
        expect(logs.join("\n")).toContain("device_busy");
        expect(logs.join("\n")).not.toContain(canary);
      },
    );
  });

  test("failed consent never calls append without a token and shows error", async () => {
    const canary = "CANARY_SECRET_TRANSCRIPT_CONSENT";
    consentFn = async () => ({
      status: "error",
      error: `consent_denied: ${canary}`,
    });
    await withSession(detailView, async (app, logs) => {
      await confirmAddAudio(app);
      expect(calls.consent).toEqual([42]);
      expect(calls.confirm).toEqual([]);
      expect(calls.append).toEqual([]);
      expect(alertsIn(app.getTree())).toContain(
        en.meetings.consent.cannotStart,
      );
      expect(logs.join("\n")).toContain("consent_denied");
      expect(logs.join("\n")).not.toContain(canary);
    });
  });

  test("rejected promises show error with no unhandled rejection", async () => {
    const canary = "CANARY_SECRET_REJECTION_TEXT";
    const unhandled: unknown[] = [];
    const onUnhandled = (r: unknown) => unhandled.push(r);
    process.on("unhandledRejection", onUnhandled);
    const reject = async (): Promise<never> => {
      throw new Error(canary);
    };
    try {
      consentFn = reject;
      await withSession(detailView, async (app, logs) => {
        await confirmAddAudio(app);
        expect(calls.confirm).toEqual([]);
        expect(calls.append).toEqual([]);
        expect(alertsIn(app.getTree())).toContain(
          en.meetings.consent.cannotStart,
        );
        expect(logs.join("\n")).not.toContain(canary);
      });

      resetMocks();
      consentFn = ok(99);
      confirmFn = reject;
      await withSession(detailView, async (app, logs) => {
        await confirmAddAudio(app);
        expect(calls.confirm).toEqual([[42, 99]]);
        expect(alertsIn(app.getTree())).toContain(
          en.meetings.consent.cannotStart,
        );
        expect(logs.join("\n")).not.toContain(canary);
      });

      resetMocks();
      currentStatus = PAUSED;
      appendFn = reject;
      await withSession(
        () => <RecordMeetingPage />,
        async (app, logs) => {
          await app.flush();
          await confirmAddAudio(app);
          expect(alertsIn(app.getTree())).toContain(
            en.meetings.consent.cannotStart,
          );
          expect(logs.join("\n")).not.toContain(canary);
        },
      );

      resetMocks();
      currentStatus = makeStatus("stopping", 42);
      retryFn = reject;
      await withSession(
        () => <RecordMeetingPage />,
        async (app, logs) => {
          await app.flush();
          (
            findByTestId(app.getTree(), "notes-retry-btn")!.props
              .onClick as () => void
          )();
          await app.flush();
          expect(alertsIn(app.getTree())).toContain(en.meetings.notes.failed);
          expect(findByTestId(app.getTree(), "notes-retry-btn")).toBeDefined();
          expect(logs.join("\n")).not.toContain(canary);
        },
      );
      expect(unhandled).toEqual([]);
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }
  });

  test("no max-w-[70ch] remains in src and both pages share scroll/sticky constants", () => {
    expect(
      walkSource(join(root, "src")).filter((f) =>
        readFileSync(f, "utf8").includes("max-w-[70ch]"),
      ),
    ).toEqual([]);
    expect(readFileSync(join(root, "src/App.css"), "utf8")).toContain(
      ".prose-measure",
    );
    for (const rel of [
      "src/components/meetings/MeetingsList.tsx",
      "src/components/meetings/RecordMeetingPage.tsx",
    ]) {
      const src = readFileSync(join(root, rel), "utf8");
      expect(src).not.toContain("calc(100vh-");
      expect(src).toContain("MEETING_SPLIT_NOTES_SCROLL_CLASS");
      expect(src).toContain("MEETING_SPLIT_TRANSCRIPT_SCROLL_CLASS");
      expect(src).toContain("MEETING_SPLIT_STICKY_COLUMN_CLASS");
    }
  });
});
