import { create } from "zustand";
import { subscribeWithSelector } from "zustand/middleware";
import { produce } from "immer";
import { listen } from "@tauri-apps/api/event";
import {
  commands,
  type DownloadFailureCause,
  type ModelDownloadFailed,
  type ModelInfo,
} from "@/bindings";
import { toast } from "sonner";
import { useSettingsStore } from "./settingsStore";

/** Default on-device cleanup / meeting notes model id (matches `settings.rs`). */
export const LOCAL_LLM_DEFAULT_MODEL_ID =
  "unsloth/Qwen3-4B-Instruct-2507-GGUF/Qwen3-4B-Instruct-2507-Q4_K_M.gguf";

async function fetchLocalCleanupModelInfo(): Promise<ModelInfo | null> {
  if (typeof commands.getModelInfo !== "function") {
    return null;
  }
  const configured =
    useSettingsStore
      .getState()
      .settings?.post_process_models?.local_llm?.trim() || "";
  const candidates =
    configured && configured !== LOCAL_LLM_DEFAULT_MODEL_ID
      ? [configured, LOCAL_LLM_DEFAULT_MODEL_ID]
      : [LOCAL_LLM_DEFAULT_MODEL_ID];
  for (const id of candidates) {
    try {
      const res = await commands.getModelInfo(id);
      if (
        res.status === "ok" &&
        res.data &&
        res.data.engine_type === "LlamaCpp"
      ) {
        return res.data;
      }
    } catch {
      // Try next candidate or leave null.
    }
  }
  return null;
}

interface DownloadProgress {
  model_id: string;
  downloaded: number;
  total: number;
  percentage: number;
}

interface DownloadStats {
  startTime: number;
  lastUpdate: number;
  totalDownloaded: number;
  speed: number; // MB/s
}

// Using Record instead of Set/Map for Immer compatibility
interface ModelsStore {
  models: ModelInfo[];
  localCleanupModel: ModelInfo | null;
  currentModel: string;
  downloadingModels: Record<string, true>;
  verifyingModels: Record<string, true>;
  extractingModels: Record<string, true>;
  downloadProgress: Record<string, DownloadProgress>;
  downloadStats: Record<string, DownloadStats>;
  downloadFailures: Record<string, DownloadFailureCause>;
  loading: boolean;
  error: string | null;
  initialized: boolean;
  isRescanning: boolean;
  // A take is being captured; the model picker stays locked until it ends.
  isRecording: boolean;
  // First-run download screen renders its own inline error card instead of a raw toast.
  suppressFailureToast: boolean;

  // Actions
  setSuppressFailureToast: (suppress: boolean) => void;
  initialize: () => Promise<void>;
  loadModels: () => Promise<void>;
  loadLocalCleanupModel: () => Promise<void>;
  loadCurrentModel: () => Promise<void>;
  rescanLocalModels: () => Promise<void>;
  selectModel: (modelId: string) => Promise<boolean>;
  downloadModel: (modelId: string) => Promise<boolean>;
  cancelDownload: (modelId: string) => Promise<boolean>;
  deleteModel: (modelId: string) => Promise<boolean>;
  getModelInfo: (modelId: string) => ModelInfo | undefined;
  isModelDownloading: (modelId: string) => boolean;
  isModelVerifying: (modelId: string) => boolean;
  isModelExtracting: (modelId: string) => boolean;
  getDownloadProgress: (modelId: string) => DownloadProgress | undefined;

  // Internal setters
  setModels: (models: ModelInfo[]) => void;
  setLocalCleanupModel: (model: ModelInfo | null) => void;
  setCurrentModel: (modelId: string) => void;
  setError: (error: string | null) => void;
  setLoading: (loading: boolean) => void;
}

export const useModelStore = create<ModelsStore>()(
  subscribeWithSelector((set, get) => ({
    models: [],
    localCleanupModel: null,
    currentModel: "",
    downloadingModels: {},
    verifyingModels: {},
    extractingModels: {},
    downloadProgress: {},
    downloadStats: {},
    downloadFailures: {},
    loading: true,
    error: null,
    initialized: false,
    isRescanning: false,
    isRecording: false,
    suppressFailureToast: false,

    // Internal setters
    setSuppressFailureToast: (suppressFailureToast) =>
      set({ suppressFailureToast }),
    setModels: (models) => set({ models }),
    setLocalCleanupModel: (localCleanupModel) => set({ localCleanupModel }),
    setCurrentModel: (currentModel) => set({ currentModel }),
    setError: (error) => set({ error }),
    setLoading: (loading) => set({ loading }),

    loadLocalCleanupModel: async () => {
      const cleanup = await fetchLocalCleanupModelInfo();
      set(
        produce((state) => {
          state.localCleanupModel = cleanup;
          if (cleanup?.is_downloading) {
            state.downloadingModels[cleanup.id] = true;
          }
        }),
      );
    },

    loadModels: async () => {
      try {
        const [result, cleanup] = await Promise.all([
          commands.getAvailableModels(),
          fetchLocalCleanupModelInfo(),
        ]);
        if (result.status === "ok") {
          set({ models: result.data, localCleanupModel: cleanup, error: null });

          // Sync downloading state from backend (speech models + local cleanup model).
          set(
            produce((state) => {
              const backendDownloading: Record<string, true> = {};
              result.data
                .filter((m) => m.is_downloading)
                .forEach((m) => {
                  backendDownloading[m.id] = true;
                });
              if (cleanup?.is_downloading) {
                backendDownloading[cleanup.id] = true;
              }

              // Merge: keep frontend state if downloading, add backend state
              Object.keys(backendDownloading).forEach((id) => {
                state.downloadingModels[id] = true;
              });

              // Remove models that backend says are NOT downloading AND
              // frontend doesn't have progress for (completed/cancelled)
              Object.keys(state.downloadingModels).forEach((id) => {
                if (!backendDownloading[id] && !state.downloadProgress[id]) {
                  delete state.downloadingModels[id];
                }
              });
            }),
          );
        } else {
          set({
            localCleanupModel: cleanup,
            error: `Failed to load models: ${result.error}`,
          });
        }
      } catch (err) {
        set({ error: `Failed to load models: ${err}` });
      } finally {
        set({ loading: false });
      }
    },

    loadCurrentModel: async () => {
      try {
        const result = await commands.getCurrentModel();
        if (result.status === "ok") {
          set({ currentModel: result.data });
        }
      } catch (err) {
        console.error("Failed to load current model:", err);
      }
    },

    rescanLocalModels: async () => {
      set({ isRescanning: true });
      try {
        const result = await commands.rescanLocalModels();
        if (result.status !== "ok") {
          set({ error: `Failed to rescan models: ${result.error}` });
        }
        // On success the backend emits `models-updated`, which reloads the list
        // via the listener registered in initialize().
      } catch (err) {
        set({ error: `Failed to rescan models: ${err}` });
      } finally {
        set({ isRescanning: false });
      }
    },

    selectModel: async (modelId: string) => {
      try {
        set({ error: null });
        const result = await commands.setActiveModel(modelId);
        if (result.status === "ok") {
          set({ currentModel: modelId });
          return true;
        } else {
          set({ error: `Failed to switch to model: ${result.error}` });
          return false;
        }
      } catch (err) {
        set({ error: `Failed to switch to model: ${err}` });
        return false;
      }
    },

    downloadModel: async (modelId: string) => {
      try {
        set({ error: null });
        set(
          produce((state) => {
            state.downloadingModels[modelId] = true;
            delete state.downloadFailures[modelId];
            state.downloadProgress[modelId] = {
              model_id: modelId,
              downloaded: 0,
              total: 0,
              percentage: 0,
            };
          }),
        );
        const result = await commands.downloadModel(modelId);
        if (result.status !== "ok") {
          // Fallback cleanup in case the model-download-failed event was not received
          // (e.g. listener not yet registered). Record a failure cause if none was
          // emitted so the UI shows an error + Try again instead of resetting silently.
          set(
            produce((state) => {
              delete state.downloadingModels[modelId];
              delete state.verifyingModels[modelId];
              delete state.downloadProgress[modelId];
              delete state.downloadStats[modelId];
              if (!state.downloadFailures[modelId]) {
                state.downloadFailures[modelId] = "other";
              }
              if (!state.error) {
                state.error = result.error;
              }
            }),
          );
        }
        return result.status === "ok";
      } catch (err) {
        // model-download-failed event won't fire for JS exceptions (e.g. IPC error),
        // so clean up state and record a failure cause here instead of resetting silently.
        set(
          produce((state) => {
            delete state.downloadingModels[modelId];
            delete state.verifyingModels[modelId];
            delete state.downloadProgress[modelId];
            delete state.downloadStats[modelId];
            if (!state.downloadFailures[modelId]) {
              state.downloadFailures[modelId] = "other";
            }
            state.error = String(err);
          }),
        );
        return false;
      }
    },

    cancelDownload: async (modelId: string) => {
      try {
        set({ error: null });
        const result = await commands.cancelDownload(modelId);
        if (result.status === "ok") {
          set(
            produce((state) => {
              delete state.downloadingModels[modelId];
              delete state.downloadProgress[modelId];
              delete state.downloadStats[modelId];
            }),
          );

          // Reload models to sync with backend state
          await get().loadModels();
          return true;
        } else {
          set({ error: `Failed to cancel download: ${result.error}` });
          return false;
        }
      } catch (err) {
        set({ error: `Failed to cancel download: ${err}` });
        return false;
      }
    },

    deleteModel: async (modelId: string) => {
      try {
        set({ error: null });
        const result = await commands.deleteModel(modelId);
        if (result.status === "ok") {
          await get().loadModels();
          await get().loadCurrentModel();
          return true;
        } else {
          set({ error: `Failed to delete model: ${result.error}` });
          return false;
        }
      } catch (err) {
        set({ error: `Failed to delete model: ${err}` });
        return false;
      }
    },

    getModelInfo: (modelId: string) => {
      const fromSpeech = get().models.find((model) => model.id === modelId);
      if (fromSpeech) return fromSpeech;
      const cleanup = get().localCleanupModel;
      return cleanup?.id === modelId ? cleanup : undefined;
    },

    isModelDownloading: (modelId: string) => {
      return modelId in get().downloadingModels;
    },

    isModelVerifying: (modelId: string) => {
      return modelId in get().verifyingModels;
    },

    isModelExtracting: (modelId: string) => {
      return modelId in get().extractingModels;
    },

    getDownloadProgress: (modelId: string) => {
      return get().downloadProgress[modelId];
    },

    initialize: async () => {
      if (get().initialized) return;

      const { loadModels, loadCurrentModel } = get();

      // Load initial data
      await Promise.all([loadModels(), loadCurrentModel()]);

      // Set up event listeners
      listen<DownloadProgress>("model-download-progress", (event) => {
        const progress = event.payload;
        set(
          produce((state) => {
            state.downloadProgress[progress.model_id] = progress;
          }),
        );

        // Update download stats for speed calculation
        const now = Date.now();
        set(
          produce((state) => {
            const current = state.downloadStats[progress.model_id];

            if (!current) {
              state.downloadStats[progress.model_id] = {
                startTime: now,
                lastUpdate: now,
                totalDownloaded: progress.downloaded,
                speed: 0,
              };
            } else {
              const timeDiff = (now - current.lastUpdate) / 1000;
              const bytesDiff = progress.downloaded - current.totalDownloaded;

              if (timeDiff > 0.5) {
                const currentSpeed = bytesDiff / (1024 * 1024) / timeDiff;
                const validCurrentSpeed = Math.max(0, currentSpeed);
                const smoothedSpeed =
                  current.speed > 0
                    ? current.speed * 0.8 + validCurrentSpeed * 0.2
                    : validCurrentSpeed;

                state.downloadStats[progress.model_id] = {
                  startTime: current.startTime,
                  lastUpdate: now,
                  totalDownloaded: progress.downloaded,
                  speed: Math.max(0, smoothedSpeed),
                };
              }
            }
          }),
        );
      });

      listen<string>("model-download-complete", (event) => {
        const modelId = event.payload;
        set(
          produce((state) => {
            delete state.downloadingModels[modelId];
            delete state.verifyingModels[modelId];
            delete state.downloadProgress[modelId];
            delete state.downloadStats[modelId];
          }),
        );
        get().loadModels();
      });

      listen<ModelDownloadFailed>("model-download-failed", (event) => {
        const { model_id: modelId, error, cause } = event.payload;
        set(
          produce((state) => {
            delete state.downloadingModels[modelId];
            delete state.verifyingModels[modelId];
            delete state.downloadProgress[modelId];
            delete state.downloadStats[modelId];
            state.downloadFailures[modelId] = cause;
            state.error = error;
          }),
        );
        const onboardingActive =
          get().suppressFailureToast ||
          useSettingsStore.getState().settings?.onboarding_completed === false;
        if (!onboardingActive) {
          toast.error(error);
        }
      });

      listen<string>("model-verification-started", (event) => {
        const modelId = event.payload;
        set(
          produce((state) => {
            state.verifyingModels[modelId] = true;
          }),
        );
      });

      listen<string>("model-verification-completed", (event) => {
        const modelId = event.payload;
        set(
          produce((state) => {
            delete state.verifyingModels[modelId];
          }),
        );
      });

      listen<string>("model-extraction-started", (event) => {
        const modelId = event.payload;
        set(
          produce((state) => {
            state.extractingModels[modelId] = true;
          }),
        );
      });

      listen<string>("model-extraction-completed", (event) => {
        const modelId = event.payload;
        set(
          produce((state) => {
            delete state.extractingModels[modelId];
          }),
        );
        get().loadModels();
      });

      listen<{ model_id: string; error: string }>(
        "model-extraction-failed",
        (event) => {
          const modelId = event.payload.model_id;
          set(
            produce((state) => {
              delete state.extractingModels[modelId];
              state.error = `Failed to extract model: ${event.payload.error}`;
            }),
          );
        },
      );

      listen<string>("model-download-cancelled", (event) => {
        const modelId = event.payload;
        set(
          produce((state) => {
            delete state.downloadingModels[modelId];
            delete state.verifyingModels[modelId];
            delete state.downloadProgress[modelId];
            delete state.downloadStats[modelId];
          }),
        );
      });

      listen<string>("model-deleted", () => {
        get().loadModels();
        get().loadCurrentModel();
      });

      listen("model-state-changed", () => {
        get().loadModels();
        get().loadCurrentModel();
      });

      listen("models-updated", () => {
        get().loadModels();
      });

      // An event that lands first is newer than the snapshot, so it wins.
      let recordingEventSeen = false;
      listen<boolean>("recording-state-changed", (event) => {
        recordingEventSeen = true;
        set({ isRecording: event.payload });
      }).catch((err) =>
        console.error("Failed to listen for recording state:", err),
      );
      commands
        .isRecording()
        .then((isRecording) => {
          if (!recordingEventSeen) set({ isRecording });
        })
        .catch((err) => console.error("Failed to read recording state:", err));

      set({ initialized: true });
    },
  })),
);
