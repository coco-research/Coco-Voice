import type { Dispatch, SetStateAction } from "react";
import type { MeetingNotesSnapshot, Result } from "../../bindings.meetings";

export type OptimisticActionOutcome<T> = { ok: true; data: T } | { ok: false };

export async function runOptimisticCommand<T, E = string>(
  apply: () => void,
  run: () => Promise<Result<T, E>>,
  undo: () => void,
): Promise<OptimisticActionOutcome<T>> {
  apply();
  try {
    const res = await run();
    if (res.status === "ok") {
      return { ok: true, data: res.data };
    }
  } catch {
    // Undo optimistic update below on unexpected rejection.
  }
  undo();
  return { ok: false };
}

export async function requestMeetingNotesRetry(
  meetingId: number,
  previous: MeetingNotesSnapshot | null,
  notepadText: string,
  setSnapshot: Dispatch<SetStateAction<MeetingNotesSnapshot | null>>,
  setFinishing: Dispatch<SetStateAction<number[]>>,
  retry: (id: number) => Promise<Result<MeetingNotesSnapshot, string>>,
): Promise<void> {
  const optimistic: MeetingNotesSnapshot = {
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
  const result = await runOptimisticCommand(
    () => {
      setFinishing((ids) =>
        ids.includes(meetingId) ? ids : [...ids, meetingId],
      );
      setSnapshot(optimistic);
    },
    () => retry(meetingId),
    () => {
      setFinishing((ids) => ids.filter((id) => id !== meetingId));
      setSnapshot((current) => (current === optimistic ? previous : current));
    },
  );
  if (result.ok) {
    setSnapshot((current) => (current === optimistic ? result.data : current));
  }
}
