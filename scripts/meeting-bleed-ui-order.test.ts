import { describe, expect, test } from "bun:test";
import type { MeetingSegmentView } from "../src/bindings.meetings";
import {
  compareSegmentsByTimeline,
  mergeOrderedSegments,
  removeOrderedSegments,
  segmentKey,
} from "../src/components/meetings/LiveTranscriptSection";

function seg(
  channel: "me" | "others",
  start_ms: number,
  end_ms: number,
  text: string,
  id?: number,
): MeetingSegmentView {
  return {
    ...(id != null ? { id } : {}),
    meeting_id: 1,
    channel,
    start_ms,
    end_ms,
    text,
  };
}

describe("meeting live transcript ordering and segmentKey", () => {
  test("segmentKey distinguishes simultaneous me and others segments without DB id", () => {
    const meSeg = seg("me", 117_500, 121_400, "My line");
    const othersSeg = seg("others", 117_500, 121_400, "Remote line");
    expect(segmentKey(meSeg)).toBe("me:117500:121400");
    expect(segmentKey(othersSeg)).toBe("others:117500:121400");
    expect(segmentKey(meSeg)).not.toBe(segmentKey(othersSeg));
    expect(segmentKey(seg("me", 117_500, 121_400, "Stored", 99))).toBe("99");
  });

  test("mergeOrderedSegments sorts out-of-order arrivals by (start_ms, channel, end_ms)", () => {
    const lateOthers = seg("others", 15_000, 20_000, "Later remote");
    const earlyOthers = seg("others", 10_000, 14_000, "Earlier remote");
    const sameStartMe = seg("me", 10_000, 13_500, "Simultaneous me");

    const merged = mergeOrderedSegments(
      [lateOthers],
      [earlyOthers, sameStartMe],
    );
    expect(merged.map((s) => `${s.channel}@${s.start_ms}`)).toEqual([
      "me@10000",
      "others@10000",
      "others@15000",
    ]);
  });

  test("mergeOrderedSegments deduplicates identical channel+bounds while preserving simultaneous tracks", () => {
    const liveMe = seg("me", 5_000, 8_000, "Hello");
    const storedMe = seg("me", 5_000, 8_000, "Hello", 12);
    const liveOthers = seg("others", 5_000, 8_000, "Hi there");

    const merged = mergeOrderedSegments([liveMe], [storedMe, liveOthers]);
    expect(merged).toHaveLength(2);
    expect(merged[0].channel).toBe("me");
    expect(merged[0].id).toBe(12);
    expect(merged[1].channel).toBe("others");
  });

  test("compareSegmentsByTimeline tie-breaks deterministically on channel then end_ms", () => {
    const list = [
      seg("others", 1_000, 3_000, "b"),
      seg("me", 1_000, 4_000, "a2"),
      seg("me", 1_000, 2_000, "a1"),
    ];
    list.sort(compareSegmentsByTimeline);
    expect(list.map((s) => s.text)).toEqual(["a1", "a2", "b"]);
  });

  test("removeOrderedSegments drops retro-deleted bleed rows without touching other rows or meetings", () => {
    const retroMe = seg("me", 26_500, 30_000, "Echoed line", 42);
    const matchingOthers = seg("others", 26_200, 32_000, "Remote line", 43);
    const realMe = seg("me", 40_000, 44_000, "Real user line", 44);
    const otherMeetingMe: MeetingSegmentView = {
      ...retroMe,
      meeting_id: 2,
    };

    const next = removeOrderedSegments(
      [retroMe, matchingOthers, realMe, otherMeetingMe],
      1,
      [{ channel: "me", start_ms: 26_500, end_ms: 30_000 }],
    );
    expect(next).toEqual([matchingOthers, realMe, otherMeetingMe]);
  });
});
