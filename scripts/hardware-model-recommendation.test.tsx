import { describe, expect, mock, test } from "bun:test";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import i18next from "i18next";
import { I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";

mock.module("../src/bindings", () => ({
  commands: {
    getAvailableModels: async () => ({ status: "ok", data: [] }),
    getModelInfo: async () => ({ status: "ok", data: null }),
    getRecommendedCleanupModel: async () => ({ status: "ok", data: null }),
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

describe("HardwareModelRecommendationNote (S5)", () => {
  test("renders recommended model, size, and 1-line reason for 64+ GB Mac and language fallback", async () => {
    const i18n = await makeI18n();
    const Note = (mod as Record<string, unknown>)
      .HardwareModelRecommendationNote as React.ComponentType<{
      recommendation?: {
        ram_gb: number | null;
        ram_class: "8gb" | "16gb" | "24_36gb" | "64plus_gb";
        model_id: string;
        display_name: string;
        size_mb: number;
        reason_key: string;
        reason_params: Record<string, string>;
        language_fallback: boolean;
      } | null;
    }>;
    expect(Note).toBeDefined();

    const macHtml = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <Note
          recommendation={{
            ram_gb: 128,
            ram_class: "64plus_gb",
            model_id:
              "unsloth/Qwen3-4B-Instruct-2507-GGUF/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
            display_name: "Qwen3 4B Instruct (Aug 2025)",
            size_mb: 2381,
            reason_key: "v022.hardwareModel.reasonHeadroom64Gb",
            reason_params: { ramGb: "128" },
            language_fallback: false,
          }}
        />
      </I18nextProvider>,
    );
    expect(macHtml).toContain('data-testid="hardware-model-recommendation"');
    expect(macHtml).toContain("Recommended for this Mac");
    expect(macHtml).toContain("Qwen3 4B Instruct (Aug 2025)");
    expect(macHtml).toContain("2.3 GB");
    expect(macHtml).toContain("128 GB");
    expect(macHtml).not.toContain("<button");

    const fallbackHtml = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <Note
          recommendation={{
            ram_gb: 8,
            ram_class: "8gb",
            model_id:
              "unsloth/Qwen3-4B-Instruct-2507-GGUF/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
            display_name: "Qwen3 4B Instruct (Aug 2025)",
            size_mb: 2381,
            reason_key: "v022.hardwareModel.reasonLanguageFallback",
            reason_params: { ramGb: "8", language: "fr", languageCount: "10" },
            language_fallback: true,
          }}
        />
      </I18nextProvider>,
    );
    expect(fallbackHtml).toContain("Multilingual pick for French.");
    expect(fallbackHtml).not.toContain("Multilingual pick for fr");
    expect(fallbackHtml).not.toContain("English and Chinese");
    expect(fallbackHtml).not.toContain("smaller models");

    const fallbackAutoHtml = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <Note
          recommendation={{
            ram_gb: 8,
            ram_class: "8gb",
            model_id:
              "unsloth/Qwen3-4B-Instruct-2507-GGUF/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
            display_name: "Qwen3 4B Instruct (Aug 2025)",
            size_mb: 2381,
            reason_key: "v022.hardwareModel.reasonLanguageFallbackAuto",
            reason_params: { ramGb: "8", languageCount: "10" },
            language_fallback: true,
          }}
        />
      </I18nextProvider>,
    );
    expect(fallbackAutoHtml).toContain(
      "Multilingual pick for auto language detection.",
    );
    expect(fallbackAutoHtml).not.toContain("English and Chinese");

    const balancedTwoLangHtml = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <Note
          recommendation={{
            ram_gb: 16,
            ram_class: "16gb",
            model_id: "example/two-lang",
            display_name: "Two Lang Model",
            size_mb: 2500,
            reason_key: "v022.hardwareModel.reasonBalanced16Gb",
            reason_params: { ramGb: "16", languageCount: "2" },
            language_fallback: false,
          }}
        />
      </I18nextProvider>,
    );
    expect(balancedTwoLangHtml).toContain("Balanced 2-language fit for 16 GB");

    const unlistedLangHtml = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <Note
          recommendation={{
            ram_gb: 16,
            ram_class: "16gb",
            model_id:
              "unsloth/Qwen3-4B-Instruct-2507-GGUF/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
            display_name: "Qwen3 4B Instruct (Aug 2025)",
            size_mb: 2381,
            reason_key: "v022.hardwareModel.reasonLanguageUnlisted",
            reason_params: { ramGb: "16", language: "hi", languageCount: "10" },
            language_fallback: true,
          }}
        />
      </I18nextProvider>,
    );
    expect(unlistedLangHtml).toContain("No checked model lists Hindi");
    expect(unlistedLangHtml).not.toContain("lists hi");
  });

  test("renders nothing when recommendation is null", async () => {
    const i18n = await makeI18n();
    const Note = (mod as Record<string, unknown>)
      .HardwareModelRecommendationNote as React.ComponentType<{
      recommendation?: null;
    }>;
    expect(Note).toBeDefined();
    const html = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <Note recommendation={null} />
      </I18nextProvider>,
    );
    expect(html).toBe("");
  });

  test("qwenDescription uses the same authoritative catalog size as HardwareModelRecommendationNote (2.3 GB)", async () => {
    const i18n = await makeI18n();
    const { formatCleanModelSize } = await import("../src/lib/utils/format");
    const size = formatCleanModelSize(2381);
    expect(size).toBe("2.3 GB");
    const desc = i18n.t("v022.models.qwenDescription", { size });
    expect(desc).toContain("2.3 GB");
    expect(desc).not.toContain("2.5 GB");
  });
});
