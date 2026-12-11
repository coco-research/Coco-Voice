import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { findMissingStaticI18nKeys } from "./i18n-key-scan";

const rootDir = join(import.meta.dir, "..");

test("all locales include the Agent access hints and both switch placeholders", () => {
  const locales = join(rootDir, "src", "i18n", "locales");
  for (const entry of readdirSync(locales, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    const { liveOnlyHint, askIsSeparate } = JSON.parse(
      readFileSync(join(locales, entry.name, "translation.json"), "utf8"),
    ).meetings.agent;
    expect(liveOnlyHint).toMatch(/\S/);
    expect(liveOnlyHint).toContain("{{past}}");
    expect(liveOnlyHint).toContain("{{todos}}");
    expect(askIsSeparate).toMatch(/\S/);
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
