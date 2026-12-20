import { expect, test } from "bun:test";
import type { MeetingNotesSnapshot } from "../src/bindings.meetings";
import { requestMeetingNotesRetry } from "../src/components/meetings/optimisticCommand";

test("retry restores the failed snapshot and finishing badge after an error or rejection", async () => {
  for (const reject of [false, true]) {
    const failed: MeetingNotesSnapshot = {
      meeting_id: 4,
      state: "failed",
      progress_label: null,
      progress_step: null,
      progress_total: null,
      elapsed_secs: 0,
      estimate_secs: null,
      time_to_notes_secs: null,
      failure_reason: "transcription_failed",
      notepad_text: "",
      lines: [],
      oversized_count: 0,
    };
    let snapshot: MeetingNotesSnapshot | null = failed;
    let finishing: number[] = [];
    await requestMeetingNotesRetry(
      4,
      failed,
      "",
      (update) => {
        snapshot = typeof update === "function" ? update(snapshot) : update;
      },
      (update) => {
        finishing = typeof update === "function" ? update(finishing) : update;
      },
      async () => {
        expect(snapshot?.state).toBe("running");
        expect(finishing).toEqual([4]);
        if (reject) throw new Error("synthetic rejection");
        return { status: "error", error: "synthetic refusal" };
      },
    );
    expect(snapshot).toEqual(failed);
    expect(finishing).toEqual([]);
  }
});
