import { describe, expect, mock, test } from "bun:test";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import i18next, { type i18n as I18nInstance } from "i18next";
import { I18nContext, I18nextProvider, initReactI18next } from "react-i18next";
import en from "../src/i18n/locales/en/translation.json";
import type { DownloadFailureCause, ModelInfo } from "../src/bindings";

const DEFAULT_CLEANUP_ID =
  "unsloth/Qwen3-4B-Instruct-2507-GGUF/Qwen3-4B-Instruct-2507-Q4_K_M.gguf";
const LEGACY_QWEN3_4B_ID = "Qwen/Qwen3-4B-GGUF/Qwen3-4B-Q4_K_M.gguf";

function makeModel(overrides: Partial<ModelInfo> = {}): ModelInfo {
  return {
    id: "handy-computer/parakeet-ultra-gguf/parakeet-ultra-Q8_0.gguf",
    name: "Parakeet Ultra",
    description: "Fast local speech model",
    filename: "parakeet-ultra-Q8_0.gguf",
    source: "Local",
    size_mb: 706,
    is_downloaded: true,
    is_downloading: false,
    partial_size: 0,
    is_directory: false,
    engine_type: "TranscribeCpp",
    accuracy_score: 0.9,
    speed_score: 0.9,
    supports_translation: false,
    is_recommended: true,
    measured_best: null,
    supported_languages: ["en"],
    supports_language_selection: true,
    is_custom: false,
    supports_streaming: false,
    supports_language_detection: true,
    ...overrides,
  };
}

const SPEECH_ONLY_MODELS: ModelInfo[] = [
  makeModel({
    id: "handy-computer/parakeet-ultra-gguf/parakeet-ultra-Q8_0.gguf",
    name: "Parakeet Ultra",
    engine_type: "TranscribeCpp",
    is_downloaded: true,
  }),
  makeModel({
    id: "handy-computer/Qwen3-ASR-0.6B-gguf/Qwen3-ASR-0.6B-Q8_0.gguf",
    name: "Qwen3-ASR 0.6B",
    engine_type: "TranscribeCpp",
    is_downloaded: false,
  }),
];

const QWEN_CLEANUP_UNDOWNLOADED: ModelInfo = makeModel({
  id: DEFAULT_CLEANUP_ID,
  name: "Qwen3 4B Instruct (Aug 2025)",
  description: "On-device clean-up and meeting notes",
  filename: "Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
  size_mb: 2382,
  is_downloaded: false,
  engine_type: "LlamaCpp",
});

const LEGACY_QWEN_CLEANUP_DOWNLOADED: ModelInfo = makeModel({
  id: LEGACY_QWEN3_4B_ID,
  name: "Qwen3 4B (Apr 2025)",
  description: "Previous default on-device clean-up and meeting notes model",
  filename: "Qwen3-4B-Q4_K_M.gguf",
  size_mb: 2382,
  is_downloaded: true,
  engine_type: "LlamaCpp",
});

let mockGetModelInfoImpl: (
  id: string,
) => Promise<{ status: "ok"; data: ModelInfo | null }> = async (id) => ({
  status: "ok",
  data: id === DEFAULT_CLEANUP_ID ? QWEN_CLEANUP_UNDOWNLOADED : null,
});

let mockDownloadModelImpl: (
  id: string,
) => Promise<
  { status: "ok"; data: null } | { status: "error"; error: string }
> = async () => ({ status: "ok", data: null });

mock.module("../src/bindings", () => ({
  commands: {
    getAvailableModels: async () => ({
      status: "ok",
      data: SPEECH_ONLY_MODELS,
    }),
    getModelInfo: async (id: string) => mockGetModelInfoImpl(id),
    downloadModel: async (id: string) => mockDownloadModelImpl(id),
    cancelDownload: async () => ({ status: "ok", data: null }),
    deleteModel: async () => ({ status: "ok", data: null }),
    getCurrentModel: async () => ({
      status: "ok",
      data: SPEECH_ONLY_MODELS[0].id,
    }),
    setActiveModel: async () => ({ status: "ok", data: null }),
    rescanLocalModels: async () => ({ status: "ok", data: null }),
    isRecording: async () => false,
    getAppSettings: async () => ({ status: "ok", data: {} }),
  },
}));

mock.module("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

mock.module("sonner", () => ({
  toast: { error: () => {}, success: () => {} },
}));

const { LOCAL_LLM_DEFAULT_MODEL_ID, useModelStore } =
  await import("../src/stores/modelStore");
const { useSettingsStore } = await import("../src/stores/settingsStore");
const { ModelsSettings } =
  await import("../src/components/settings/models/ModelsSettings");
const { LocalLlmModelRow } =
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

function renderTree<T>(i18n: I18nInstance, fn: () => T): T {
  const internals = (
    React as unknown as {
      __SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED: {
        ReactCurrentDispatcher: { current: unknown };
      };
    }
  ).__SECRET_INTERNALS_DO_NOT_USE_OR_YOU_WILL_BE_FIRED.ReactCurrentDispatcher;
  const prevDispatcher = internals.current;
  internals.current = {
    useState: <S,>(init: S | (() => S)) => [
      typeof init === "function" ? (init as () => S)() : init,
      () => {},
    ],
    useRef: <R,>(init: R) => ({ current: init }),
    useEffect: () => {},
    useLayoutEffect: () => {},
    useMemo: <M,>(factory: () => M) => factory(),
    useCallback: <F,>(cb: F) => cb,
    useDebugValue: () => {},
    useContext: (ctx: unknown) =>
      ctx === I18nContext
        ? { i18n }
        : (ctx as { _currentValue?: unknown })._currentValue,
    useSyncExternalStore: (_sub: unknown, getSnapshot: () => unknown) =>
      getSnapshot(),
  };
  try {
    return fn();
  } finally {
    internals.current = prevDispatcher;
  }
}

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

function withStores<T>(
  settingsPatch: Record<string, unknown>,
  modelPatch: Partial<ReturnType<typeof useModelStore.getState>>,
  fn: () => T,
): T {
  const prevSettings = { ...useSettingsStore.getState() };
  const prevModels = { ...useModelStore.getState() };

  const nextSettings = {
    isLoading: false,
    settings: {
      ...(prevSettings.settings ?? {}),
      ...settingsPatch,
    } as never,
  };
  const nextModels = {
    loading: false,
    models: SPEECH_ONLY_MODELS,
    localCleanupModel: null,
    currentModel: SPEECH_ONLY_MODELS[0].id,
    downloadingModels: {},
    verifyingModels: {},
    extractingModels: {},
    downloadProgress: {},
    downloadStats: {},
    downloadFailures: {},
    error: null,
    ...modelPatch,
  };

  Object.assign(useSettingsStore.getInitialState(), nextSettings);
  useSettingsStore.setState(nextSettings);
  Object.assign(useModelStore.getInitialState(), nextModels);
  useModelStore.setState(nextModels as never);

  try {
    return fn();
  } finally {
    Object.assign(useSettingsStore.getInitialState(), prevSettings);
    useSettingsStore.setState(prevSettings);
    Object.assign(useModelStore.getInitialState(), prevModels);
    useModelStore.setState(prevModels);
  }
}

describe("B1: cleanup model download & failure/retry on Models and Local rows (#216)", () => {
  test("loadModels keeps models speech-only and fetches localCleanupModel via getModelInfo", async () => {
    mockGetModelInfoImpl = async (id) => ({
      status: "ok",
      data:
        id === LOCAL_LLM_DEFAULT_MODEL_ID ? QWEN_CLEANUP_UNDOWNLOADED : null,
    });
    const prev = { ...useModelStore.getState() };
    try {
      await useModelStore.getState().loadModels();
      const state = useModelStore.getState();
      expect(state.models.length).toBe(2);
      expect(state.models.every((m) => m.engine_type !== "LlamaCpp")).toBe(
        true,
      );
      expect(state.localCleanupModel?.id).toBe(LOCAL_LLM_DEFAULT_MODEL_ID);
      expect(state.localCleanupModel?.engine_type).toBe("LlamaCpp");
      expect(state.getModelInfo(LOCAL_LLM_DEFAULT_MODEL_ID)?.id).toBe(
        LOCAL_LLM_DEFAULT_MODEL_ID,
      );
    } finally {
      Object.assign(useModelStore.getInitialState(), prev);
      useModelStore.setState(prev);
    }
  });

  test("ModelsSettings renders enabled Download, progress, failure+Try again, Use/Delete, and In use with speech-only models", async () => {
    const i18n = await makeI18n();
    const calls: string[] = [];

    // 1. Undownloaded cleanup model (models has ZERO LlamaCpp entries): Download is ENABLED and invokes downloadModel.
    const undownloadedHtml = withStores(
      { post_process_enabled: false, post_process_provider_id: "local_llm" },
      {
        models: SPEECH_ONLY_MODELS,
        localCleanupModel: QWEN_CLEANUP_UNDOWNLOADED,
        downloadModel: async (id: string) => {
          calls.push(id);
          return true;
        },
      },
      () => {
        const html = renderToStaticMarkup(
          <I18nextProvider i18n={i18n}>
            <ModelsSettings />
          </I18nextProvider>,
        );
        const tree = renderTree(i18n, () =>
          (ModelsSettings as (p: Record<string, never>) => Elem)({}),
        );
        const sec = findElement(
          tree,
          (el) => el.props["data-testid"] === "local-cleanup-models-section",
        );
        const btn = findElement(
          sec,
          (el) => el.type === "button" && el.props.children === "Download",
        );
        expect(btn).not.toBeNull();
        expect(btn?.props.disabled).toBe(false);
        (btn?.props.onClick as (() => void) | undefined)?.();
        return html;
      },
    );
    expect(calls).toEqual([DEFAULT_CLEANUP_ID]);
    const cleanupSlice = undownloadedHtml.slice(
      undownloadedHtml.indexOf('data-testid="local-cleanup-models-section"'),
    );
    expect(cleanupSlice).toContain(">Download</button>");
    expect(cleanupSlice).not.toMatch(/<button[^>]*\sdisabled(?:=""|\s|>)/);

    // 2. Downloading state: shows percentage + Cancel.
    const downloadingHtml = withStores(
      { post_process_enabled: false, post_process_provider_id: "local_llm" },
      {
        models: SPEECH_ONLY_MODELS,
        localCleanupModel: {
          ...QWEN_CLEANUP_UNDOWNLOADED,
          is_downloading: true,
        },
        downloadingModels: { [DEFAULT_CLEANUP_ID]: true },
        downloadProgress: {
          [DEFAULT_CLEANUP_ID]: {
            model_id: DEFAULT_CLEANUP_ID,
            downloaded: 500,
            total: 1000,
            percentage: 50,
          },
        },
      },
      () =>
        renderToStaticMarkup(
          <I18nextProvider i18n={i18n}>
            <ModelsSettings />
          </I18nextProvider>,
        ),
    );
    const downloadingSlice = downloadingHtml.slice(
      downloadingHtml.indexOf('data-testid="local-cleanup-models-section"'),
    );
    expect(downloadingSlice).toContain("50%");
    expect(downloadingSlice).toContain(">Cancel</button>");

    // 3. Failure state: shows plain-word reason + working Try again button.
    const retryCalls: string[] = [];
    const failedHtml = withStores(
      { post_process_enabled: false, post_process_provider_id: "local_llm" },
      {
        models: SPEECH_ONLY_MODELS,
        localCleanupModel: QWEN_CLEANUP_UNDOWNLOADED,
        downloadFailures: { [DEFAULT_CLEANUP_ID]: "network" },
        downloadModel: async (id: string) => {
          retryCalls.push(id);
          return true;
        },
      },
      () => {
        const html = renderToStaticMarkup(
          <I18nextProvider i18n={i18n}>
            <ModelsSettings />
          </I18nextProvider>,
        );
        const tree = renderTree(i18n, () =>
          (ModelsSettings as (p: Record<string, never>) => Elem)({}),
        );
        const sec = findElement(
          tree,
          (el) => el.props["data-testid"] === "local-cleanup-models-section",
        );
        const retryBtn = findElement(
          sec,
          (el) => el.type === "button" && el.props.children === "Try again",
        );
        expect(retryBtn).not.toBeNull();
        (retryBtn?.props.onClick as (() => void) | undefined)?.();
        return html;
      },
    );
    expect(retryCalls).toEqual([DEFAULT_CLEANUP_ID]);
    const failedSlice = failedHtml.slice(
      failedHtml.indexOf('data-testid="local-cleanup-models-section"'),
    );
    expect(failedSlice).toContain('role="alert"');
    expect(failedSlice).toContain("text-red-600 dark:text-red-400");
    expect(failedSlice).toContain("Download failed: check your connection.");
    expect(failedSlice).toContain(">Try again</button>");

    // 4. Downloaded & inactive -> Use + Delete, never Download (T-c: getModelStatus sees localCleanupModel);
    //    Downloaded & active -> In use.
    const downloadedModel = {
      ...QWEN_CLEANUP_UNDOWNLOADED,
      is_downloaded: true,
    };
    const downloadedHtml = withStores(
      {
        post_process_enabled: false,
        post_process_provider_id: "apple_intelligence",
      },
      {
        models: SPEECH_ONLY_MODELS,
        localCleanupModel: downloadedModel,
      },
      () =>
        renderToStaticMarkup(
          <I18nextProvider i18n={i18n}>
            <ModelsSettings />
          </I18nextProvider>,
        ),
    );
    const downloadedSlice = downloadedHtml.slice(
      downloadedHtml.indexOf('data-testid="local-cleanup-models-section"'),
    );
    expect(downloadedSlice).toContain(">Use</button>");
    expect(downloadedSlice).toContain(">Delete</button>");
    expect(downloadedSlice).not.toContain(">Download</button>");
    expect(downloadedSlice).not.toContain('data-testid="cleanup-model-in-use"');

    const inUseHtml = withStores(
      {
        post_process_enabled: true,
        post_process_provider_id: "local_llm",
        post_process_models: { local_llm: DEFAULT_CLEANUP_ID },
      },
      {
        models: SPEECH_ONLY_MODELS,
        localCleanupModel: downloadedModel,
      },
      () =>
        renderToStaticMarkup(
          <I18nextProvider i18n={i18n}>
            <ModelsSettings />
          </I18nextProvider>,
        ),
    );
    expect(inUseHtml).toContain('data-testid="cleanup-model-in-use"');
  });

  test("LocalLlmModelRow shows plain-word failure reason + working Try again button for every cause (#216)", async () => {
    const i18n = await makeI18n();
    const cases: Array<[DownloadFailureCause, string]> = [
      ["network", "Download failed: check your connection."],
      ["disk_space", "Download failed: not enough free disk space."],
      ["checksum", "Download failed: file check did not match."],
      ["other", "Download failed."],
    ];

    for (const [cause, expectedCopy] of cases) {
      const retryCalls: string[] = [];
      const html = withStores(
        {},
        {
          localCleanupModel: QWEN_CLEANUP_UNDOWNLOADED,
          downloadFailures: { [DEFAULT_CLEANUP_ID]: cause },
          downloadModel: async (id: string) => {
            retryCalls.push(id);
            return true;
          },
        },
        () => {
          const markup = renderToStaticMarkup(
            <I18nextProvider i18n={i18n}>
              <LocalLlmModelRow modelId={DEFAULT_CLEANUP_ID} />
            </I18nextProvider>,
          );
          const tree = renderTree(i18n, () =>
            (LocalLlmModelRow as (p: { modelId: string }) => Elem)({
              modelId: DEFAULT_CLEANUP_ID,
            }),
          );
          const retryBtn = findElement(
            tree,
            (el) => el.props["data-testid"] === "local-llm-retry-button",
          );
          expect(retryBtn).not.toBeNull();
          (retryBtn?.props.onClick as (() => void) | undefined)?.();
          return markup;
        },
      );
      expect(retryCalls).toEqual([DEFAULT_CLEANUP_ID]);
      expect(html).toContain('data-testid="local-llm-download-error"');
      expect(html).toContain('role="alert"');
      expect(html).toContain("text-red-600 dark:text-red-400");
      expect(html).toContain(expectedCopy);
      expect(html).toContain('data-testid="local-llm-retry-button"');
      expect(html).toContain("Try again");
      expect(html).not.toContain("Not downloaded");
    }

    // Once downloaded, shows Ready with no failure alert.
    const readyHtml = withStores(
      {},
      {
        localCleanupModel: {
          ...QWEN_CLEANUP_UNDOWNLOADED,
          is_downloaded: true,
        },
        downloadFailures: {},
      },
      () =>
        renderToStaticMarkup(
          <I18nextProvider i18n={i18n}>
            <LocalLlmModelRow modelId={DEFAULT_CLEANUP_ID} />
          </I18nextProvider>,
        ),
    );
    expect(readyHtml).toContain("Ready");
    expect(readyHtml).not.toContain('data-testid="local-llm-download-error"');
  });

  test("downloadModel records fallback failure on error/reject without event and clears it on retry", async () => {
    const prev = { ...useModelStore.getState() };
    try {
      // 1. Backend returns error without emitting model-download-failed.
      mockDownloadModelImpl = async () => ({
        status: "error",
        error: "network offline",
      });
      const ok1 = await useModelStore
        .getState()
        .downloadModel(DEFAULT_CLEANUP_ID);
      expect(ok1).toBe(false);
      expect(
        useModelStore.getState().downloadFailures[DEFAULT_CLEANUP_ID],
      ).toBe("other");
      expect(
        DEFAULT_CLEANUP_ID in useModelStore.getState().downloadingModels,
      ).toBe(false);

      // 2. IPC throws exception without emitting event.
      mockDownloadModelImpl = async () => {
        throw new Error("ipc disconnected");
      };
      const ok2 = await useModelStore
        .getState()
        .downloadModel(DEFAULT_CLEANUP_ID);
      expect(ok2).toBe(false);
      expect(
        useModelStore.getState().downloadFailures[DEFAULT_CLEANUP_ID],
      ).toBe("other");

      // 3. Retry succeeds -> failure is cleared.
      mockDownloadModelImpl = async () => ({ status: "ok", data: null });
      const ok3 = await useModelStore
        .getState()
        .downloadModel(DEFAULT_CLEANUP_ID);
      expect(ok3).toBe(true);
      expect(
        useModelStore.getState().downloadFailures[DEFAULT_CLEANUP_ID],
      ).toBeUndefined();
    } finally {
      Object.assign(useModelStore.getInitialState(), prev);
      useModelStore.setState(prev);
    }
  });

  test("T-a: missing configured local model id falls back to default Qwen3-4B", async () => {
    const i18n = await makeI18n();
    const queriedIds: string[] = [];
    mockGetModelInfoImpl = async (id) => {
      queriedIds.push(id);
      return {
        status: "ok",
        data:
          id === LOCAL_LLM_DEFAULT_MODEL_ID ? QWEN_CLEANUP_UNDOWNLOADED : null,
      };
    };

    const prevSettings = { ...useSettingsStore.getState() };
    const prevModels = { ...useModelStore.getState() };
    try {
      const nextSettings = {
        isLoading: false,
        settings: {
          ...(prevSettings.settings ?? {}),
          post_process_enabled: false,
          post_process_provider_id: "local_llm",
          post_process_models: { local_llm: "missing/custom-model.gguf" },
        } as never,
      };
      Object.assign(useSettingsStore.getInitialState(), nextSettings);
      useSettingsStore.setState(nextSettings);
      useModelStore.setState({
        loading: false,
        models: [],
        localCleanupModel: null,
        downloadingModels: {},
        downloadProgress: {},
        downloadFailures: {},
      });

      await useModelStore.getState().loadModels();
      expect(queriedIds).toEqual([
        "missing/custom-model.gguf",
        LOCAL_LLM_DEFAULT_MODEL_ID,
      ]);
      expect(useModelStore.getState().localCleanupModel?.id).toBe(
        LOCAL_LLM_DEFAULT_MODEL_ID,
      );

      Object.assign(useModelStore.getInitialState(), useModelStore.getState());
      const html = renderToStaticMarkup(
        <I18nextProvider i18n={i18n}>
          <ModelsSettings />
        </I18nextProvider>,
      );
      const cleanupSlice = html.slice(
        html.indexOf('data-testid="local-cleanup-models-section"'),
      );
      expect(cleanupSlice).toContain("Qwen3 4B Instruct (Aug 2025)");
      expect(cleanupSlice).toContain(">Download</button>");
      expect(cleanupSlice).not.toMatch(/<button[^>]*\sdisabled(?:=""|\s|>)/);
    } finally {
      Object.assign(useSettingsStore.getInitialState(), prevSettings);
      useSettingsStore.setState(prevSettings);
      Object.assign(useModelStore.getInitialState(), prevModels);
      useModelStore.setState(prevModels);
    }
  });

  test("T-b: loadModels with cleanup model is_downloading=true shows progress instead of Download", async () => {
    const i18n = await makeI18n();
    const inFlightCleanup: ModelInfo = {
      ...QWEN_CLEANUP_UNDOWNLOADED,
      is_downloaded: false,
      is_downloading: true,
    };
    mockGetModelInfoImpl = async (id) => ({
      status: "ok",
      data: id === LOCAL_LLM_DEFAULT_MODEL_ID ? inFlightCleanup : null,
    });

    const prevSettings = { ...useSettingsStore.getState() };
    const prevModels = { ...useModelStore.getState() };
    try {
      const nextSettings = {
        isLoading: false,
        settings: {
          ...(prevSettings.settings ?? {}),
          post_process_enabled: false,
          post_process_provider_id: "local_llm",
          post_process_models: { local_llm: LOCAL_LLM_DEFAULT_MODEL_ID },
        } as never,
      };
      Object.assign(useSettingsStore.getInitialState(), nextSettings);
      useSettingsStore.setState(nextSettings);
      // Simulate reopening the app mid-download: frontend downloadingModels starts empty.
      useModelStore.setState({
        loading: false,
        models: [],
        localCleanupModel: null,
        downloadingModels: {},
        verifyingModels: {},
        extractingModels: {},
        downloadProgress: {},
        downloadFailures: {},
      });

      await useModelStore.getState().loadModels();
      expect(
        useModelStore.getState().downloadingModels[LOCAL_LLM_DEFAULT_MODEL_ID],
      ).toBe(true);

      Object.assign(useModelStore.getInitialState(), useModelStore.getState());
      const modelsHtml = renderToStaticMarkup(
        <I18nextProvider i18n={i18n}>
          <ModelsSettings />
        </I18nextProvider>,
      );
      const cleanupSlice = modelsHtml.slice(
        modelsHtml.indexOf('data-testid="local-cleanup-models-section"'),
      );
      expect(cleanupSlice).toContain("0%");
      expect(cleanupSlice).toContain(">Cancel</button>");
      expect(cleanupSlice).not.toContain(">Download</button>");

      const localRowHtml = renderToStaticMarkup(
        <I18nextProvider i18n={i18n}>
          <LocalLlmModelRow modelId={LOCAL_LLM_DEFAULT_MODEL_ID} />
        </I18nextProvider>,
      );
      expect(localRowHtml).toContain("Downloading");
      expect(localRowHtml).toContain(">Cancel</button>");
      expect(localRowHtml).not.toContain(">Download</button>");
    } finally {
      Object.assign(useSettingsStore.getInitialState(), prevSettings);
      useSettingsStore.setState(prevSettings);
      Object.assign(useModelStore.getInitialState(), prevModels);
      useModelStore.setState(prevModels);
    }
  });

  test("T-c: downloaded Qwen3-4B not in use shows Use (never Download) because getModelStatus tracks localCleanupModel", async () => {
    const i18n = await makeI18n();
    const downloadedCleanup: ModelInfo = {
      ...QWEN_CLEANUP_UNDOWNLOADED,
      is_downloaded: true,
      is_downloading: false,
    };
    const html = withStores(
      {
        post_process_enabled: false,
        post_process_provider_id: "apple_intelligence",
      },
      {
        models: SPEECH_ONLY_MODELS,
        localCleanupModel: downloadedCleanup,
        currentModel: SPEECH_ONLY_MODELS[0].id,
      },
      () =>
        renderToStaticMarkup(
          <I18nextProvider i18n={i18n}>
            <ModelsSettings />
          </I18nextProvider>,
        ),
    );
    const cleanupSlice = html.slice(
      html.indexOf('data-testid="local-cleanup-models-section"'),
    );
    expect(cleanupSlice).toContain(">Use</button>");
    expect(cleanupSlice).toContain(">Delete</button>");
    expect(cleanupSlice).not.toContain(">Download</button>");
    expect(cleanupSlice).not.toContain('data-testid="cleanup-model-in-use"');
  });

  test("T-d: existing user with saved Qwen3-4B keeps their file and selection after default changes to Qwen3-4B-Instruct-2507", async () => {
    const i18n = await makeI18n();
    const queriedIds: string[] = [];
    const downloadCalls: string[] = [];
    const prevGetInfo = mockGetModelInfoImpl;
    const prevDownload = mockDownloadModelImpl;
    mockGetModelInfoImpl = async (id) => {
      queriedIds.push(id);
      if (id === LEGACY_QWEN3_4B_ID) {
        return { status: "ok", data: LEGACY_QWEN_CLEANUP_DOWNLOADED };
      }
      if (id === LOCAL_LLM_DEFAULT_MODEL_ID) {
        return { status: "ok", data: QWEN_CLEANUP_UNDOWNLOADED };
      }
      return { status: "ok", data: null };
    };
    mockDownloadModelImpl = async (id) => {
      downloadCalls.push(id);
      return { status: "ok", data: null };
    };

    const prevSettings = { ...useSettingsStore.getState() };
    const prevModels = { ...useModelStore.getState() };
    try {
      const nextSettings = {
        isLoading: false,
        settings: {
          ...(prevSettings.settings ?? {}),
          post_process_enabled: true,
          post_process_provider_id: "local_llm",
          post_process_models: { local_llm: LEGACY_QWEN3_4B_ID },
        } as never,
      };
      Object.assign(useSettingsStore.getInitialState(), nextSettings);
      useSettingsStore.setState(nextSettings);
      useModelStore.setState({
        loading: false,
        models: [],
        localCleanupModel: null,
        downloadingModels: {},
        downloadProgress: {},
        downloadFailures: {},
      });

      await useModelStore.getState().loadModels();
      expect(queriedIds).toEqual([LEGACY_QWEN3_4B_ID]);
      expect(useModelStore.getState().localCleanupModel?.id).toBe(
        LEGACY_QWEN3_4B_ID,
      );
      expect(useModelStore.getState().localCleanupModel?.is_downloaded).toBe(
        true,
      );
      expect(downloadCalls).toEqual([]);

      Object.assign(useModelStore.getInitialState(), useModelStore.getState());
      const html = renderToStaticMarkup(
        <I18nextProvider i18n={i18n}>
          <ModelsSettings />
        </I18nextProvider>,
      );
      const cleanupSlice = html.slice(
        html.indexOf('data-testid="local-cleanup-models-section"'),
      );
      expect(cleanupSlice).toContain("Qwen3 4B (Apr 2025)");
      expect(cleanupSlice).toContain('data-testid="cleanup-model-in-use"');
      expect(cleanupSlice).not.toContain(">Download</button>");
    } finally {
      mockGetModelInfoImpl = prevGetInfo;
      mockDownloadModelImpl = prevDownload;
      Object.assign(useSettingsStore.getInitialState(), prevSettings);
      useSettingsStore.setState(prevSettings);
      Object.assign(useModelStore.getInitialState(), prevModels);
      useModelStore.setState(prevModels);
    }
  });
});
