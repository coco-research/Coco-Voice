import { expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";

const root = join(import.meta.dir, "..");

function walkTsFiles(dir: string): string[] {
  const out: string[] = [];
  for (const name of readdirSync(dir)) {
    const full = join(dir, name);
    const st = statSync(full);
    if (st.isDirectory()) {
      out.push(...walkTsFiles(full));
    } else if (name.endsWith(".ts") || name.endsWith(".tsx")) {
      out.push(full);
    }
  }
  return out;
}

test("no narrow max-w-3xl or centered max-w-4xl/5xl page wrappers remain", () => {
  const files = [
    join(root, "src/App.tsx"),
    ...walkTsFiles(join(root, "src/components")),
  ];
  const violations: string[] = [];
  for (const file of files) {
    const text = readFileSync(file, "utf8");
    if (/\bmax-w-3xl\b/.test(text)) {
      violations.push(`${file}: max-w-3xl`);
    }
    if (/\bmax-w-(3xl|4xl|5xl)\b[^"\n]*\bmx-auto\b/.test(text)) {
      violations.push(`${file}: centered wide wrapper`);
    }
  }
  expect(violations).toEqual([]);
});

test("PageContainer, @container/page main landmark, and key page adoptions are wired", () => {
  const uiIndex = readFileSync(
    join(root, "src/components/ui/index.ts"),
    "utf8",
  );
  expect(uiIndex).toContain("PageContainer");

  const pageContainer = readFileSync(
    join(root, "src/components/ui/PageContainer.tsx"),
    "utf8",
  );
  expect(pageContainer).toContain('data-ui="page-container"');
  expect(pageContainer).not.toContain("@container/page");

  const appTsx = readFileSync(join(root, "src/App.tsx"), "utf8");
  expect(appTsx).toMatch(/<main\s+className="[^"]*@container\/page[^"]*">/);
  expect(appTsx).not.toMatch(/<main\s+className="[^"]*\bpx-/);

  for (const rel of [
    "src/components/layout/ShellContent.tsx",
    "src/components/meetings/MeetingsList.tsx",
    "src/components/meetings/RecordMeetingPage.tsx",
    "src/components/settings/SettingsV022Page.tsx",
    "src/components/home/HomeView.tsx",
  ]) {
    expect(readFileSync(join(root, rel), "utf8")).toContain("<PageContainer");
  }
});
