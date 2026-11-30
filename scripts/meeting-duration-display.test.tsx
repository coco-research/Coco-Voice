import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import i18next from "i18next";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";
import {
  formatDurationMinutes,
  formatMeetingDateAndDuration,
  MeetingsListSection,
} from "../src/components/meetings/MeetingsList";
import { formatFolderMeetingDate } from "../src/components/meetings/FoldersAndTemplatesView";

const i18n = i18next.createInstance();
await i18n.use(initReactI18next).init({
  lng: "en",
  interpolation: { escapeValue: false },
  resources: { en: { translation: en } },
});

describe("B3b meeting duration display (< 1 min for under 60 s)", () => {
  test("formatDurationMinutes returns 0 under 60 s and rounded minutes at 60 s+", () => {
    expect(formatDurationMinutes(1_000, null)).toBeNull();
    expect(formatDurationMinutes(1_000, 999)).toBeNull();
    expect(formatDurationMinutes(1_000, 1_000)).toBe(0);
    expect(formatDurationMinutes(1_000, 1_015)).toBe(0);
    expect(formatDurationMinutes(1_000, 1_059)).toBe(0);
    expect(formatDurationMinutes(1_000, 1_060)).toBe(1);
    expect(formatDurationMinutes(1_000, 1_089)).toBe(1);
    expect(formatDurationMinutes(1_000, 1_090)).toBe(2);
    expect(formatDurationMinutes(1_000, 2_800)).toBe(30);
  });

  test("MeetingsListSection and Folders format under-60s recordings as '< 1 min'", () => {
    const start = 1_761_580_800;
    const t = i18n.t.bind(i18n);
    expect(
      formatMeetingDateAndDuration("Mon 27 Oct", start, start + 42, t),
    ).toBe("Mon 27 Oct · < 1 min");
    expect(
      formatMeetingDateAndDuration("Mon 27 Oct", start, start + 60, t),
    ).toBe("Mon 27 Oct · 1 min");
    expect(formatMeetingDateAndDuration("Mon 27 Oct", start, null, t)).toBe(
      "Mon 27 Oct",
    );

    expect(formatFolderMeetingDate(start, start + 35, "en")).toContain(
      "< 1 min",
    );
    expect(formatFolderMeetingDate(start, start + 65, "en")).toContain("1 min");
    expect(formatFolderMeetingDate(start, start + 65, "en")).not.toContain(
      "< 1 min",
    );

    const html = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <MeetingsListSection
          items={[
            {
              id: 1,
              title: "Q4 Architecture Review",
              started_at: start,
              ended_at: start + 42,
              notes_ready: false,
            },
            {
              id: 2,
              title: "Sprint Planning",
              started_at: start,
              ended_at: start + 180,
              notes_ready: true,
            },
          ]}
          query=""
          loading={false}
          confirmingId={null}
          busyDeleteId={null}
          audioLeftWarning={false}
          errorKey={null}
          onQueryChange={() => {}}
          onExport={() => {}}
          onRequestDelete={() => {}}
          onCancelDelete={() => {}}
          onConfirmDelete={() => {}}
        />
      </I18nextProvider>,
    );

    expect(html).toContain("Q4 Architecture Review");
    expect(html).toContain("&lt; 1 min");
    expect(html).toContain("Sprint Planning");
    expect(html).toContain("3 min");
  });

  test("every locale defines meetings.list.dateAndUnderOneMin", () => {
    const localesDir = join(import.meta.dir, "..", "src", "i18n", "locales");
    const langs = readdirSync(localesDir, { withFileTypes: true })
      .filter((d) => d.isDirectory())
      .map((d) => d.name);
    expect(langs.length).toBeGreaterThanOrEqual(22);
    for (const lang of langs) {
      const json = JSON.parse(
        readFileSync(join(localesDir, lang, "translation.json"), "utf8"),
      ) as { meetings?: { list?: { dateAndUnderOneMin?: string } } };
      const value = json.meetings?.list?.dateAndUnderOneMin;
      expect(typeof value).toBe("string");
      expect(value).toContain("{{date}}");
      expect(value).toContain("< 1");
    }
  });
});
