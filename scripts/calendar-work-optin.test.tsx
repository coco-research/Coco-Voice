import { describe, expect, test } from "bun:test";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import i18next from "i18next";
import { I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";
import { CalendarPickerView } from "../src/components/settings/CalendarPicker";

const i18n = i18next.createInstance();
await i18n.use(initReactI18next).init({
  lng: "en",
  resources: { en: { translation: en } },
  interpolation: { escapeValue: false },
});

describe("B3a / W46: per-calendar work calendar opt-in switch", () => {
  test("work calendar shows opt-in switch OFF by default and Reading stays on this Mac when turned ON", () => {
    const toggled: Array<{ id: string; enabled: boolean }> = [];

    const offHtml = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <CalendarPickerView
          choices={[
            {
              id: "personal-1",
              title: "[Test] Product syncs",
              account: "Local",
              blocked: null,
              is_work: false,
              work_opt_in: false,
            },
            {
              id: "work-1",
              title: "[Test] Work Exchange",
              account: "Exchange",
              blocked: "work",
              is_work: true,
              work_opt_in: false,
            },
          ]}
          selected={[]}
          onToggle={() => {}}
          onToggleWorkOptIn={(id, enabled) => {
            toggled.push({ id, enabled });
          }}
        />
      </I18nextProvider>,
    );

    expect(offHtml).toContain("Use this work calendar for meeting names");
    expect(offHtml).toContain("Blocked by default until turned on");
    expect(offHtml).toContain('data-testid="work-calendar-optin-work-1"');
    expect(offHtml).not.toContain("checked=");

    const onHtml = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <CalendarPickerView
          choices={[
            {
              id: "personal-1",
              title: "[Test] Product syncs",
              account: "Local",
              blocked: null,
              is_work: false,
              work_opt_in: false,
            },
            {
              id: "work-1",
              title: "[Test] Work Exchange",
              account: "Exchange",
              blocked: null,
              is_work: true,
              work_opt_in: true,
            },
          ]}
          selected={["work-1"]}
          onToggle={() => {}}
          onToggleWorkOptIn={(id, enabled) => {
            toggled.push({ id, enabled });
          }}
        />
      </I18nextProvider>,
    );

    expect(onHtml).toContain("Use this work calendar for meeting names");
    expect(onHtml).toContain("Reading stays on this Mac");
    expect(onHtml).toContain("1 chosen.");
    expect(onHtml).toContain("checked=");
    expect(toggled).toEqual([]);
  });
});
