export const MEETING_SPLIT_GRID_CLASS =
  "grid grid-cols-1 @[1080px]/page:grid-cols-[minmax(0,1fr)_minmax(0,1fr)] gap-5 items-start";

// Main page scroller (<main>) owns the notes column at >=1080px so wheel and
// PageDown do not split across nested scrollers and short windows do not clamp
// notes height. Small inline/block padding keeps focus rings on edge controls
// unclipped beside the grid track boundary.
export const MEETING_SPLIT_NOTES_SCROLL_CLASS =
  "min-w-0 @[1080px]/page:px-1 @[1080px]/page:py-0.5";

export const MEETING_SPLIT_STICKY_COLUMN_CLASS =
  "min-w-0 @[1080px]/page:sticky @[1080px]/page:top-0";

export const MEETING_SPLIT_TRANSCRIPT_SCROLL_CLASS =
  "max-h-72 @[1080px]/page:max-h-[calc(100vh-270px)]";

// Keeps paused AddAudioControl after the transcript in stacked (<1080px) DOM
// order while placing it in the left column beside the sticky transcript at >=1080px.
export const MEETING_SPLIT_LEFT_FOLLOWUP_CLASS =
  "min-w-0 @[1080px]/page:col-start-1 @[1080px]/page:px-1 @[1080px]/page:py-0.5";

export const MEETING_SPLIT_STICKY_SPAN_CLASS =
  "@[1080px]/page:col-start-2 @[1080px]/page:row-start-1 @[1080px]/page:row-span-2";
