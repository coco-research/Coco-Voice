import { describe, expect, mock, test } from "bun:test";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import i18next from "i18next";
import { I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";

mock.module("../src/bindings", () => ({
  commands: {
    discoverLocalServers: async () => ({ status: "ok", data: [] }),
    selectLocalServerModel: async () => ({ status: "ok", data: null }),
    selectLocalNotesServerModel: async () => ({ status: "ok", data: null }),
    clearLocalNotesServerModel: async () => ({ status: "ok", data: null }),
    getAvailableModels: async () => ({ status: "ok", data: [] }),
    getModelInfo: async () => ({ status: "ok", data: null }),
  },
}));

mock.module("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

mock.module("sonner", () => ({
  toast: { error: () => {}, success: () => {} },
}));

const mod =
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

describe("LocalServersSection (L1 notes-only selection)", () => {
  test("renders enabled 'Use for notes' button for notes-only Muse Glimmer without disabled dead button", async () => {
    const i18n = await makeI18n();
    const Section = (mod as Record<string, unknown>)
      .LocalServersSection as React.ComponentType<{
      serversOverride?: Array<{
        server_id: string;
        label: string;
        base_url: string;
        reachable: boolean;
        models: Array<{
          server_id: string;
          server_label: string;
          base_url: string;
          id: string;
          cleanup_eligible: boolean;
          notes_eligible: boolean;
          supports_thinking_off: boolean;
        }>;
      }>;
    }>;
    expect(Section).toBeDefined();

    const html = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <Section
          serversOverride={[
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
                  cleanup_eligible: true,
                  notes_eligible: true,
                  supports_thinking_off: true,
                },
                {
                  server_id: "lm_studio",
                  server_label: "LM Studio / Bionic",
                  base_url: "http://127.0.0.1:1234/v1",
                  id: "muse-glimmer-1.5-30b-assistant",
                  cleanup_eligible: false,
                  notes_eligible: true,
                  supports_thinking_off: false,
                },
              ],
            },
          ]}
        />
      </I18nextProvider>,
    );

    expect(html).toContain("muse-glimmer-1.5-30b-assistant");
    expect(html).toContain("Notes only");
    expect(html).toContain(
      'data-testid="use-for-notes-muse-glimmer-1.5-30b-assistant"',
    );
    expect(html).toContain("Use for notes");
    expect(html).not.toMatch(/\sdisabled(?:=|>|\s)/);
  });
});
