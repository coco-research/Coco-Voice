export const MEETING_SPLIT_GRID_CLASS =
  "grid grid-cols-1 @[1080px]/page:grid-cols-[minmax(0,1fr)_minmax(0,1fr)] gap-5 items-start";

// 220px leaves room for the page header, back/status bar, and optional alert
// banners across both detail and active recording views so the notes scroll
// area stays inside the viewport.
export const MEETING_SPLIT_NOTES_SCROLL_CLASS =
  "min-w-0 @[1080px]/page:max-h-[calc(100vh-220px)] @[1080px]/page:overflow-y-auto @[1080px]/page:pe-1";

export const MEETING_SPLIT_STICKY_COLUMN_CLASS =
  "min-w-0 @[1080px]/page:sticky @[1080px]/page:top-0";

export const MEETING_SPLIT_TRANSCRIPT_SCROLL_CLASS =
  "max-h-72 @[1080px]/page:max-h-[calc(100vh-270px)]";
