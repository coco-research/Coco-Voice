import { describe, expect, mock, test } from "bun:test";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import i18next from "i18next";
import { initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";
import type {
  MeetingNotesSnapshot,
  MeetingSegmentView,
} from "../src/bindings.meetings";
import type { MeetingListItem } from "../src/components/meetings/MeetingsList";

const i18nInst = i18next.createInstance();
await i18nInst.use(initReactI18next).init({
  lng: "en",
  resources: { en: { translation: en } },
  interpolation: { escapeValue: false },
});

const noop = async () => null;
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
  convertFileSrc: (s: string) => s,
}));
mock.module("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
  emit: noop,
}));
mock.module("@tauri-apps/plugin-dialog", () => ({
  save: noop,
  open: noop,
  ask: async () => false,
  confirm: async () => false,
  message: noop,
}));

const { MeetingsList } =
  await import("../src/components/meetings/MeetingsList");
const { RecordMeetingSection } =
  await import("../src/components/meetings/RecordMeetingPage");

const MEETING: MeetingListItem = {
  id: 42,
  title: "Weekly product sync",
  started_at: 1_700_003_600,
  ended_at: 1_700_005_400,
  notes_ready: true,
};
const SEGMENTS: MeetingSegmentView[] = [
  {
    id: 1,
    meeting_id: 42,
    channel: "me",
    start_ms: 12_000,
    end_ms: 16_000,
    text: "Ship the updated notes layout.",
  },
];
const SNAPSHOT: MeetingNotesSnapshot = {
  meeting_id: 42,
  state: "ready",
  lines: [
    { section: "summary", text: "Shipped wide layout.", start_ms: 12_000 },
  ],
  left_out: [],
  notepad_text: "Check breakpoints",
  progress_step: 1,
  progress_total: 1,
  error: null,
};

function assertSplitLayout(html: string) {
  expect(html).toContain(
    "@[1080px]/page:grid-cols-[minmax(0,1fr)_minmax(0,1fr)]",
  );
  expect(html).toContain("@[1080px]/page:max-h-[calc(100vh-220px)]");
  expect(html).toContain("@[1080px]/page:overflow-y-auto");
  expect(html).toContain("@[1080px]/page:max-h-[calc(100vh-270px)]");
  expect(html).not.toContain("@[1280px]/page");
  expect(html).toContain("@container/notes");
  expect(html).toContain("@[640px]/notes:grid-cols-2");
  expect(html).toContain("prose-measure");
  const notesPos = html.indexOf('data-testid="frame-14-notes"');
  expect(notesPos).toBeGreaterThan(-1);
  expect(html.indexOf('role="log"')).toBeGreaterThan(notesPos);
}

describe("wide-window meeting two-column layout", () => {
  test("MeetingsList detail view renders notes before transcript", () => {
    const html = renderToStaticMarkup(
      <MeetingsList
        initialItems={[MEETING]}
        initialSelectedMeeting={MEETING}
        initialDetailNotes={SNAPSHOT}
        initialDetailSegments={SEGMENTS}
      />,
    );
    expect(html).toContain('data-testid="meeting-detail-view"');
    assertSplitLayout(html);
  });

  test("RecordMeetingPage active session renders notes before transcript", () => {
    const fn = () => {};
    const html = renderToStaticMarkup(
      <RecordMeetingSection
        offerEnabled={true}
        offer={null}
        consentOpen={false}
        status={{
          state: "stopping",
          elapsed_secs: 900,
          meeting_id: 42,
          mic_name: null,
          warnings: [],
        }}
        segments={SEGMENTS}
        meetingWords={[]}
        notesSnapshot={SNAPSHOT}
        keepFinishedSession={true}
        onNotepadChange={fn}
        onToggleOffer={fn}
        onOpenConsent={fn}
        onConfirmStart={fn}
        onCancelConsent={fn}
        onDismissOffer={fn}
        onStopMeeting={fn}
        onAddMeetingWord={fn}
        onRemoveMeetingWord={fn}
      />,
    );
    expect(html).toContain('data-testid="page-2-record-meeting"');
    assertSplitLayout(html);
  });
});
