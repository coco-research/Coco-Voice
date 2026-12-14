import type { Dispatch, SetStateAction } from "react";
import type {
  MeetingNotesSnapshot,
  MeetingStatus,
  Result,
} from "../../bindings.meetings";

export type OptimisticActionOutcome<T> = { ok: true; data: T } | { ok: false };

const SAFE_ERROR_CODE_RE = /^[A-Za-z][A-Za-z0-9_.-]{0,63}$/;

export function safeMeetingErrorCode(err: unknown): string {
  if (typeof err === "string") {
    const trimmed = err.trim();
    if (SAFE_ERROR_CODE_RE.test(trimmed)) return trimmed;
    const colonIdx = trimmed.indexOf(":");
    if (colonIdx > 0) {
      const prefix = trimmed.slice(0, colonIdx).trim();
      if (SAFE_ERROR_CODE_RE.test(prefix)) return prefix;
    }
    return "command_error";
  }
  if (err && typeof err === "object") {
    const code = (err as { code?: unknown }).code;
    if (typeof code === "string" && SAFE_ERROR_CODE_RE.test(code.trim())) {
      return code.trim();
    }
    const name = (err as { name?: unknown }).name;
    if (typeof name === "string" && SAFE_ERROR_CODE_RE.test(name.trim())) {
      return name.trim();
    }
  }
  return "command_error";
}

export function buildOptimisticNotesSnapshot(
  meetingId: number,
  previous: MeetingNotesSnapshot | null,
  notepadText: string,
): MeetingNotesSnapshot {
  return {
    meeting_id: meetingId,
    state: "running",
    progress_label: previous?.progress_label ?? null,
    progress_step: 1,
    progress_total: 1,
    elapsed_secs: 0,
    estimate_secs: null,
    time_to_notes_secs: null,
    failure_reason: null,
    notepad_text: notepadText,
    lines: previous?.lines ?? [],
    oversized_count: previous?.oversized_count ?? 0,
  };
}

export async function runOptimisticCommand<T, E = string>(
  apply: () => void,
  run: () => Promise<Result<T, E>>,
  undo: () => void,
  onFailure?: (error: unknown) => void,
): Promise<OptimisticActionOutcome<T>> {
  apply();
  let failure: unknown;
  try {
    const res = await run();
    if (res.status === "ok") {
      return { ok: true, data: res.data };
    }
    failure = res.error;
  } catch (err) {
    failure = err;
  }
  undo();
  onFailure?.(failure);
  return { ok: false };
}

export async function runMeetingNotesRetry(
  meetingId: number,
  previous: MeetingNotesSnapshot | null,
  notepadText: string,
  setSnapshot: Dispatch<SetStateAction<MeetingNotesSnapshot | null>>,
  retry: (id: number) => Promise<Result<MeetingNotesSnapshot, string>>,
  hooks?: {
    onStart?: () => void;
    onRevert?: () => void;
    onError?: (errorCode: string) => void;
    onFinally?: () => void;
  },
): Promise<void> {
  const optimistic = buildOptimisticNotesSnapshot(
    meetingId,
    previous,
    notepadText,
  );
  try {
    const result = await runOptimisticCommand(
      () => {
        hooks?.onStart?.();
        setSnapshot(optimistic);
      },
      () => retry(meetingId),
      () => {
        hooks?.onRevert?.();
        setSnapshot((current) => (current === optimistic ? previous : current));
      },
      (failure) => {
        const code = safeMeetingErrorCode(failure);
        console.error("[meetings] retry_notes_failed", code);
        hooks?.onError?.(code);
      },
    );
    if (result.ok) {
      setSnapshot((current) =>
        current === optimistic ? result.data : current,
      );
    }
  } finally {
    hooks?.onFinally?.();
  }
}

export function requestMeetingNotesRetry(
  meetingId: number,
  previous: MeetingNotesSnapshot | null,
  notepadText: string,
  setSnapshot: Dispatch<SetStateAction<MeetingNotesSnapshot | null>>,
  setFinishing: Dispatch<SetStateAction<number[]>>,
  retry: (id: number) => Promise<Result<MeetingNotesSnapshot, string>>,
  onError?: (errorCode: string) => void,
): Promise<void> {
  return runMeetingNotesRetry(
    meetingId,
    previous,
    notepadText,
    setSnapshot,
    retry,
    {
      onStart: () =>
        setFinishing((ids) =>
          ids.includes(meetingId) ? ids : [...ids, meetingId],
        ),
      onRevert: () =>
        setFinishing((ids) => ids.filter((id) => id !== meetingId)),
      onError,
    },
  );
}

async function runMeetingCommand<T>(
  tag: string,
  run: () => Promise<Result<T, string>>,
  onOk: (data: T) => void,
  onError: (errorCode: string) => void,
): Promise<boolean> {
  let failure: unknown;
  try {
    const res = await run();
    if (res.status === "ok") {
      onOk(res.data);
      return true;
    }
    failure = res.error;
  } catch (err) {
    failure = err;
  }
  const code = safeMeetingErrorCode(failure);
  console.error(tag, code);
  onError(code);
  return false;
}

export async function appendMeetingAudioWithConsent(
  meetingId: number,
  requestConsent: (id: number) => Promise<Result<number, string>>,
  confirmAppend: (
    id: number,
    token: number,
  ) => Promise<Result<MeetingStatus, string>>,
  onError: (errorCode: string) => void,
): Promise<boolean> {
  let token: number | undefined;
  const consented = await runMeetingCommand(
    "[meetings] append_audio_consent_failed",
    () => requestConsent(meetingId),
    (nextToken) => {
      token = nextToken;
    },
    onError,
  );
  if (!consented || token === undefined) {
    return false;
  }
  const consentToken = token;
  return runMeetingCommand(
    "[meetings] append_audio_failed",
    () => confirmAppend(meetingId, consentToken),
    () => {},
    onError,
  );
}

export function appendActiveMeetingAudio(
  meetingId: number,
  appendCmd: (id: number) => Promise<Result<MeetingStatus, string>>,
  onOk: (nextStatus: MeetingStatus) => void,
  onError: (errorCode: string) => void,
): Promise<boolean> {
  return runMeetingCommand(
    "[meetings] append_audio_failed",
    () => appendCmd(meetingId),
    onOk,
    onError,
  );
}
