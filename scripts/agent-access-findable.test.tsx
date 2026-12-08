import { expect, mock, test } from "bun:test";
import i18next from "i18next";
import { renderToStaticMarkup } from "react-dom/server";
import { I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";

const i18n = i18next.createInstance();
await i18n
  .use(initReactI18next)
  .init({ lng: "en", resources: { en: { translation: en } } });

mock.module("../src/i18n", () => ({
  default: i18n,
  SUPPORTED_LANGUAGES: [{ code: "en", name: "English", nativeName: "English" }],
  syncLanguageFromSettings: async () => {},
  getLanguageDirection: () => "ltr",
  isRTLLanguage: () => false,
}));
mock.module("../src/components/whats-new/releaseNotes", () => ({
  findReleaseNoteToShow: () => null,
  findLatestReleaseNote: () => null,
}));
mock.module("../src/components/meetings/gate", () => ({
  SPEAKER_SPLIT_ENABLED: false,
  useMeetingsUi: () => ({}),
  useSpeakerSplitSection: () => null,
  buildSpeakerNameMapFromSlots: () => ({}),
}));

const { Sidebar } = await import("../src/components/layout/shellRoutes");
const { AgentsCanAskCard } =
  await import("../src/components/settings/AgentsCanAskCard");
const { useSettingsStore } = await import("../src/stores/settingsStore");

test("Settings names the Agent access page when Meetings is turned off", () => {
  const previousWindow = Object.getOwnPropertyDescriptor(globalThis, "window");
  const previousSettings = useSettingsStore.getState().settings;
  const initial = useSettingsStore.getInitialState();
  const previousInitialSettings = initial.settings;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: {
      __TAURI_OS_PLUGIN_INTERNALS__: {
        platform: "macos",
        version: "15.1.0",
        os_type: "macos",
      },
    },
  });
  try {
    const settings = {
      ...previousSettings,
      meetings_enabled: false,
    } as NonNullable<typeof previousSettings>;
    useSettingsStore.setState({ settings });
    initial.settings = settings;

    const html = renderToStaticMarkup(
      <I18nextProvider i18n={i18n}>
        <Sidebar activeSection="home" onSectionChange={() => {}} />
        <AgentsCanAskCard />
      </I18nextProvider>,
    );
    expect(html).toContain('data-nav-id="meetings-agent"');
    expect(html).toContain(
      `${en.meetings.sidebar} → ${en.sidebar.agentAccess}`,
    );
  } finally {
    useSettingsStore.setState({ settings: previousSettings });
    initial.settings = previousInitialSettings;
    if (previousWindow) {
      Object.defineProperty(globalThis, "window", previousWindow);
    } else {
      Reflect.deleteProperty(globalThis, "window");
    }
  }
});
