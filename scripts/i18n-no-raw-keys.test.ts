import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { findMissingStaticI18nKeys } from "./i18n-key-scan";

const rootDir = join(import.meta.dir, "..");

test("all 22 locales include the combined Agent access hint and both switch placeholders", () => {
  const locales = join(rootDir, "src", "i18n", "locales");
  const entries = readdirSync(locales, { withFileTypes: true }).filter(
    (entry) => entry.isDirectory(),
  );
  expect(entries).toHaveLength(22);
  for (const entry of entries) {
    const { liveOnlyHint, accessAndVoiceHint } = JSON.parse(
      readFileSync(join(locales, entry.name, "translation.json"), "utf8"),
    ).meetings.agent;
    expect(liveOnlyHint).toMatch(/\S/);
    expect(liveOnlyHint).toContain("{{past}}");
    expect(liveOnlyHint).toContain("{{todos}}");
    expect(accessAndVoiceHint).toMatch(/\S/);
  }
});

describe("Static i18n keys", () => {
  test("every static t() / i18nKey call without a default value exists in en", () => {
    const missing = findMissingStaticI18nKeys(rootDir, {
      onlyWithoutDefault: true,
    });
    expect(missing).toEqual([]);
  });

  test("every static t() / i18nKey call (with or without a default) exists in en", () => {
    const missing = findMissingStaticI18nKeys(rootDir, {
      onlyWithoutDefault: false,
    });
    expect(missing).toEqual([]);
  });
});
