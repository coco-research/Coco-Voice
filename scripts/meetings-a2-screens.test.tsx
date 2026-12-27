import { describe, expect, spyOn, test } from "bun:test";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import i18next from "i18next";
import { I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";
import { commands as meetingsCommands } from "../src/bindings.meetings";
import {
  CatchUpCard,
  filterCitedNoteLines,
  MeetingNotesSection,
  scrollTranscriptToSegment,
} from "../src/components/meetings/MeetingNotesPanel";
import {
  FoldersAndTemplatesSection,
  sanitizeFlatFolderName,
} from "../src/components/meetings/FoldersAndTemplatesView";
import { MeetingsRetention } from "../src/components/settings/MeetingsRetention";

const i18n = i18next.createInstance();
void i18n
  .use(initReactI18next)
  .init({ lng: "en", resources: { en: { translation: en } } });
const wrap = (node: React.ReactNode) =>
  renderToStaticMarkup(<I18nextProvider i18n={i18n}>{node}</I18nextProvider>);

describe("A2 Meetings screens (Frames 5, 11, 14, 15, 16 + Catch up)", () => {
  test("retained notes open without a fabricated transcript jump", () => {
    const html = wrap(
      <MeetingNotesSection
        recording={false}
        notepadDraft=""
        segments={[]}
        snapshot={{
          meeting_id: 1,
          state: "ready",
          progress_label: null,
          elapsed_secs: 0,
          notepad_text: "",
          oversized_count: 0,
          notes_without_transcript: true,
          lines: [
            {
              kind: "summary",
              text: "Kept summary",
              owner: null,
              start_ms: null,
              from_notepad: false,
            },
          ],
        }}
        onNotepadChange={() => {}}
        onJumpToSegment={() => {}}
        onRetry={() => {}}
      />,
    );
    expect(html).toContain("Kept summary");
    expect(html).not.toContain("Go to ");
    expect(html).not.toContain("notes-cite-rule");
  });

  test("drops uncited note lines, renders Summary/Decisions/Action items/Open questions, Left out, and scrollTranscriptToSegment", () => {
    const cited = filterCitedNoteLines([
      {
        kind: "summary",
        text: "Launch scope is locked.",
        owner: null,
        start_ms: 41_000,
        from_notepad: true,
      },
      {
        kind: "decisions",
        text: "Uncited hallucination must never render.",
        owner: null,
        start_ms: null,
        from_notepad: false,
      },
    ]);
    expect(cited.length).toBe(1);

    let scrolledSelector = "";
    const ok = scrollTranscriptToSegment(
      {
        querySelector: (sel) => {
          scrolledSelector = sel;
          return { scrollIntoView: () => {} };
        },
      },
      41_000,
    );
    expect(ok).toBe(true);
    expect(scrolledSelector).toBe('[data-start-ms="41000"]');

    const html = wrap(
      <MeetingNotesSection
        recording={false}
        notepadDraft="Ship empty state copy"
        snapshot={{
          meeting_id: 12,
          state: "ready",
          progress_label: null,
          elapsed_secs: 9,
          time_to_notes_secs: 8,
          notepad_text: "Ship empty state copy",
          oversized_count: 0,
          lines: [
            {
              kind: "summary",
              text: "Agreed on empty state copy.",
              owner: null,
              start_ms: 41_000,
              from_notepad: true,
            },
            {
              kind: "actions",
              text: "Send updated draft by Thursday.",
              owner: "Dana",
              start_ms: 588_000,
              from_notepad: false,
            },
            {
              kind: "questions",
              text: "Should export include timestamps?",
              owner: null,
              start_ms: 760_000,
              from_notepad: false,
            },
            {
              kind: "summary",
              text: "No-source line",
              owner: null,
              start_ms: null,
              from_notepad: false,
            },
          ],
          left_out: [
            {
              category: "small_talk",
              start_ms: 5_000,
              speaker: "Me",
              text: "Weekend weather check-in.",
            },
            {
              category: "uncovered",
              start_ms: 310_000,
              speaker: "Dana",
              text: "Maybe revisit keyboard themes later.",
            },
          ],
        }}
        onNotepadChange={() => {}}
        onJumpToSegment={() => {}}
        onRetry={() => {}}
      />,
    );
    expect(html).toContain("Your notes");
    expect(html).toContain("Summary");
    expect(html).toContain("Action items");
    expect(html).toContain("Open questions");
    expect(html).toContain("your note");
    expect(html).toContain("[00:41]");
    expect(html).toContain("[09:48]");
    expect(html).not.toContain("Ready in 8 s");
    expect(html).not.toContain("No-source line");
    expect(html).toContain("Left out");
    const leftOutHtml = wrap(
      <MeetingNotesSection
        recording={false}
        notepadDraft="Ship empty state copy"
        initialView="left_out"
        snapshot={{
          meeting_id: 14,
          state: "ready",
          progress_label: null,
          elapsed_secs: 8,
          time_to_notes_secs: 8,
          notepad_text: "Ship empty state copy",
          oversized_count: 0,
          lines: [],
          left_out: [
            {
              category: "small_talk",
              start_ms: 5_000,
              speaker: "Me",
              text: "Weekend weather check-in.",
            },
            {
              category: "uncovered",
              start_ms: 310_000,
              speaker: "Dana",
              text: "Maybe revisit keyboard themes later.",
            },
          ],
        }}
        onNotepadChange={() => {}}
        onJumpToSegment={() => {}}
        onRetry={() => {}}
      />,
    );
    expect(leftOutHtml).toContain("Treated as small talk");
    expect(leftOutHtml).toContain("Not covered by any note");
    expect(leftOutHtml).toContain("Show in transcript");
  });

  test("renders Frame 16 Notes so far, Finishing notes progress, failure Retry, Catch up, and flat Folders & templates", () => {
    const runningHtml = wrap(
      <MeetingNotesSection
        recording={false}
        notepadDraft=""
        snapshot={{
          meeting_id: 14,
          state: "running",
          progress_label: null,
          progress_step: 2,
          progress_total: 4,
          elapsed_secs: 6,
          notepad_text: "",
          lines: [],
          oversized_count: 0,
        }}
        onNotepadChange={() => {}}
        onJumpToSegment={() => {}}
        onRetry={() => {}}
      />,
    );
    expect(runningHtml).toContain("Finishing notes: 6 s");

    const failedHtml = wrap(
      <MeetingNotesSection
        recording={false}
        notepadDraft="Safe note"
        snapshot={{
          meeting_id: 14,
          state: "failed",
          progress_label: null,
          elapsed_secs: 6,
          notepad_text: "Safe note",
          lines: [],
          oversized_count: 0,
        }}
        onNotepadChange={() => {}}
        onJumpToSegment={() => {}}
        onRetry={() => {}}
      />,
    );
    expect(failedHtml).toContain(
      "Notes couldn&#x27;t be made. Your transcript and notes are safe.",
    );
    expect(failedHtml).toContain("Transcript");
    expect(failedHtml).toContain("Your notes");
    expect(failedHtml).toContain("grid-cols-2");
    expect(failedHtml).toContain("Retry");

    const catchUpHtml = wrap(
      <CatchUpCard
        open={true}
        lines={[
          {
            kind: "summary",
            text: "Moved rollout date to Friday.",
            owner: null,
            start_ms: 120_000,
            from_notepad: false,
          },
        ]}
        onRequestCatchUp={() => {}}
        onJumpToSegment={() => {}}
      />,
    );
    expect(catchUpHtml).toContain("What did I miss?");
    expect(catchUpHtml).toContain("Last 5 minutes");
    expect(catchUpHtml).toContain("[02:00]");

    expect(sanitizeFlatFolderName("Customers/Enterprise/Q4")).toBe(
      "Customers Enterprise Q4",
    );
    const foldersHtml = wrap(
      <FoldersAndTemplatesSection
        folders={[
          {
            id: "customers",
            name: "Customers",
            open: true,
            meetings: [],
          },
        ]}
        templates={[
          {
            id: "one-to-one",
            name: "One-to-one",
            sections: [
              "Updates",
              "Decisions",
              "Action items",
              "Open questions",
            ],
          },
          {
            id: "customer-call",
            name: "Customer call",
            sections: [
              "Their needs",
              "Decisions",
              "Action items",
              "Follow-ups",
            ],
          },
        ]}
        selectedTemplateId="one-to-one"
        onToggleFolder={() => {}}
        onAddFolder={() => {}}
        onSelectTemplate={() => {}}
      />,
    );
    expect(foldersHtml).toContain("Customers");
    expect(foldersHtml).toContain("One-to-one");
    expect(foldersHtml).toContain("Customer call");
    expect(foldersHtml).toContain("Edit templates");
  });

  const mountMeetingsRetention = () => {
    type Elem = React.ReactElement<Record<string, unknown>>;
    type Slot = {
      v?: unknown;
      d?: readonly unknown[];
      clean?: void | (() => void);
    };
    type Bag = {
      type: unknown;
      s: unknown[];
      r: Array<{ current: unknown }>;
      m: Slot[];
      e: Slot[];
    };
    const PROVIDER_TYPE = Symbol.for("react.provider");
    const bags = new Map<string, Bag>();
    const contexts = new Map<unknown, unknown>();
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const rAny = React as any;
    const r18 =
      rAny.__SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED
        ?.ReactCurrentDispatcher;
    const r19 =
      rAny.__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE;
    const setDisp = (d: unknown) => (r18 ? (r18.current = d) : (r19.H = d));
    const origDisp = r18 ? r18.current : r19.H;
    const diff = (a?: readonly unknown[], b?: readonly unknown[]) =>
      !a ||
      !b ||
      a.length !== b.length ||
      a.some((v, i) => !Object.is(v, b[i]));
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
        if (
          typeof el.type === "object" &&
          el.type !== null &&
          (el.type as { $$typeof?: unknown }).$$typeof === PROVIDER_TYPE
        ) {
          const ctx = (el.type as { _context?: unknown })._context;
          const had = contexts.has(ctx);
          const prev = contexts.get(ctx);
          contexts.set(ctx, el.props.value);
          try {
            return walk(el.props.children as React.ReactNode, `${path}.P`);
          } finally {
            if (had) contexts.set(ctx, prev);
            else contexts.delete(ctx);
          }
        }
        if (typeof el.type === "function") {
          const k = `${path}/${(el.type as { name?: string }).name || "F"}${el.key != null ? `#${String(el.key)}` : ""}`;
          alive.add(k);
          let b = bags.get(k);
          if (!b || b.type !== el.type) {
            b?.e.forEach((x) => x?.clean?.());
            b = { type: el.type, s: [], r: [], m: [], e: [] };
            bags.set(k, b);
          }
          const cur = b;
          let [si, ri, mi, ei] = [0, 0, 0, 0];
          const memo = <T,>(fn: () => T, d?: readonly unknown[]) => {
            const i = mi++;
            if (!cur.m[i] || diff(cur.m[i].d, d)) cur.m[i] = { v: fn(), d };
            return cur.m[i].v as T;
          };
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
            useCallback: <T,>(fn: T, d?: readonly unknown[]) =>
              memo(() => fn, d),
            useMemo: memo,
            useContext: (ctx: { _currentValue?: unknown }) =>
              contexts.has(ctx) ? contexts.get(ctx) : ctx._currentValue,
            useSyncExternalStore: <T,>(_s: unknown, snap: () => T) => snap(),
            useId: () => `id-${k}`,
          });
          let out: React.ReactNode;
          try {
            out = (el.type as (p: Record<string, unknown>) => React.ReactNode)(
              el.props,
            );
          } finally {
            setDisp(origDisp);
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
      tree = walk(
        <I18nextProvider i18n={i18n}>
          <MeetingsRetention />
        </I18nextProvider>,
        "r",
      );
      for (const [k, b] of [...bags.entries()]) {
        if (!alive.has(k)) {
          b.e.forEach((x) => x?.clean?.());
          bags.delete(k);
        }
      }
      pending.forEach((run) => run());
    };
    const flush = async () => {
      for (let i = 0; i < 4; i += 1) {
        await new Promise((r) => setTimeout(r, 0));
        rerender();
      }
    };
    const collect = (node: React.ReactNode, out: Elem[] = []): Elem[] => {
      if (node == null || typeof node !== "object") return out;
      if (Array.isArray(node)) node.forEach((c) => collect(c, out));
      else if ("type" in node) {
        const el = node as Elem;
        out.push(el);
        if (el.props && "children" in el.props)
          collect(el.props.children as React.ReactNode, out);
      }
      return out;
    };
    const timerSelect = () =>
      collect(tree).find(
        (e) =>
          e.type === "select" &&
          e.props["aria-label"] === "Delete transcripts after",
      );
    const pickTimer = async (value: string) => {
      (
        timerSelect()!.props.onChange as (e: {
          target: { value: string };
        }) => void
      )({ target: { value } });
      await flush();
    };
    const alerts = () =>
      collect(tree)
        .filter((e) => e.type === "p" && e.props.role === "alert")
        .map((e) =>
          renderToStaticMarkup(e)
            .replace(/<[^>]+>/g, "")
            .trim(),
        );
    const cleanup = () => {
      bags.forEach((b) => b.e.forEach((x) => x?.clean?.()));
      bags.clear();
    };
    return { rerender, flush, timerSelect, pickTimer, alerts, cleanup };
  };

  test("re-enables the transcript timer and shows an error when the command rejects", async () => {
    const view = mountMeetingsRetention();
    const stateSpy = spyOn(
      meetingsCommands,
      "meetingRetentionState",
    ).mockResolvedValue({
      delete_audio_after_notes: true,
      transcript_delete_after_days: null,
    });
    const changeSpy = spyOn(
      meetingsCommands,
      "changeTranscriptDeleteDaysSetting",
    ).mockRejectedValue(new Error("ipc failure"));
    try {
      view.rerender();
      await view.flush();
      expect(view.timerSelect()?.props.disabled).toBe(false);
      await view.pickTimer("30");
      expect(changeSpy).toHaveBeenCalledWith(30);
      expect(view.timerSelect()?.props.disabled).toBe(false);
      expect(view.timerSelect()?.props.value).toBe("off");
      expect(view.alerts()).toContain("Could not update meeting retention.");
    } finally {
      view.cleanup();
      stateSpy.mockRestore();
      changeSpy.mockRestore();
    }
  });

  test("re-enables the transcript timer and shows an error when the initial state load rejects", async () => {
    const view = mountMeetingsRetention();
    const stateSpy = spyOn(
      meetingsCommands,
      "meetingRetentionState",
    ).mockRejectedValue(new Error("ipc load failure"));
    const changeSpy = spyOn(
      meetingsCommands,
      "changeTranscriptDeleteDaysSetting",
    ).mockResolvedValue({
      status: "ok",
      data: {
        delete_audio_after_notes: true,
        transcript_delete_after_days: 30,
      },
    });
    try {
      view.rerender();
      await view.flush();
      expect(view.timerSelect()?.props.disabled).toBe(false);
      expect(view.alerts()).toContain("Could not update meeting retention.");
      await view.pickTimer("30");
      expect(changeSpy).toHaveBeenCalledWith(30);
      expect(view.timerSelect()?.props.disabled).toBe(false);
      expect(view.timerSelect()?.props.value).toBe("30");
    } finally {
      view.cleanup();
      stateSpy.mockRestore();
      changeSpy.mockRestore();
    }
  });
});
