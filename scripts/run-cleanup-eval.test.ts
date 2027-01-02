import { describe, expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SCRIPT = join(import.meta.dir, "run-cleanup-eval.sh");
const SRV_ARGS = ["--eval-server", "http://127.0.0.1:1234", "--eval-model-id"];

function runScript(args: string[], env: Record<string, string> = {}) {
  return spawnSync("bash", [SCRIPT, ...args], {
    encoding: "utf8",
    env: { ...process.env, ...env },
  });
}

function makeFakeBin(dir: string): string {
  const fakeBin = join(dir, "fake-coco-voice.sh");
  writeFileSync(
    fakeBin,
    `#!/usr/bin/env bash
set -euo pipefail
SET=""; OUT=""; MODEL_ID=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --cleanup-eval) SET="$2"; shift 2 ;;
    --eval-out) OUT="$2"; shift 2 ;;
    --eval-model-id) MODEL_ID="$2"; shift 2 ;;
    *) shift ;;
  esac
done
base="$(basename "$SET")"
if [ "$base" = "fail-early.jsonl" ]; then
  echo "simulated crash" >&2
  exit 1
fi
if [ "$base" = "long-6.jsonl" ]; then
  cat > "$OUT" <<EOF
# Cleanup eval

- Meaning kept: 6/6 PASS (bar: all takes)

Latency: 60.00 s total (10.00 sec/sentence, 6 sentences)

| Set | Model | Score | sec/sentence | Status |
| --- | --- | --- | ---: | --- |
| long-6.jsonl | $MODEL_ID | 6/6 | 10.00 | PASS |
EOF
elif [ "$base" = "must-not-change-66.jsonl" ]; then
  cat > "$OUT" <<EOF
# Cleanup eval

- Meaning kept: 66/66 PASS (bar: all takes)

Latency: 66.00 s total (1.00 sec/sentence, 66 sentences)

| Set | Model | Score | sec/sentence | Status |
| --- | --- | --- | ---: | --- |
| must-not-change-66.jsonl | $MODEL_ID | 66/66 | 1.00 | PASS |
EOF
else
  cat > "$OUT" <<EOF
# Cleanup eval

- Meaning kept: 4/4 PASS (bar: all takes)

Latency: 8.00 s total (2.00 sec/sentence, 4 sentences)

| Set | Model | Score | sec/sentence | Status |
| --- | --- | --- | ---: | --- |
| $base | $MODEL_ID | 4/4 | 2.00 | PASS |
EOF
fi
[ -z "\${FAKE_DONE_FILE:-}" ] || touch "$FAKE_DONE_FILE"
`,
  );
  chmodSync(fakeBin, 0o755);
  return fakeBin;
}

describe("run-cleanup-eval.sh safety and summary invariants", () => {
  test("High 1: refuses unknown options, extra positional words, and empty values without overwriting test sets", () => {
    const dir = mkdtempSync(join(tmpdir(), "eval-script-h1-"));
    try {
      const setA = join(dir, "a.jsonl");
      const setB = join(dir, "b.jsonl");
      const model = join(dir, "m.gguf");
      writeFileSync(setA, '{"id":"k1"}\n');
      writeFileSync(setB, '{"id":"sentinel-must-not-be-overwritten"}\n');
      writeFileSync(model, "fake-gguf");

      const r1 = runScript([
        "--eval-model",
        model,
        "--set",
        setA,
        "--extra-set",
        setB,
      ]);
      expect(r1.status).toBe(2);
      expect(r1.stderr).toContain("unknown option");
      expect(readFileSync(setB, "utf8")).toContain(
        "sentinel-must-not-be-overwritten",
      );

      const r2 = runScript(["--eval-model", model, "--set", setA, setB]);
      expect(r2.status).toBe(2);
      expect(r2.stderr).toContain("unexpected extra argument");
      expect(readFileSync(setB, "utf8")).toContain(
        "sentinel-must-not-be-overwritten",
      );

      const rEmptyOpt = runScript(["--eval-model", model, "--set", ""]);
      expect(rEmptyOpt.status).toBe(2);
      expect(rEmptyOpt.stderr).toContain("requires a value");

      const rEmptyPos = runScript(["--eval-model", model, ""]);
      expect(rEmptyPos.status).toBe(2);
      expect(rEmptyPos.stderr).toContain("cannot be empty");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("refuses overwriting .jsonl or non-report files while allowing overwrite of prior comparison reports", () => {
    const dir = mkdtempSync(join(tmpdir(), "eval-script-overwrite-"));
    try {
      const fakeBin = makeFakeBin(dir);
      const model = join(dir, "m.gguf");
      const setA = join(dir, "a.jsonl");
      const setB = join(dir, "b.jsonl");
      const bytesA = Buffer.from('{"id":"a1","spoken":"keep a"}\n');
      const bytesB = Buffer.from('{"id":"b1","spoken":"keep b intact"}\n');
      writeFileSync(model, "fake-gguf");
      writeFileSync(setA, bytesA);
      writeFileSync(setB, bytesB);

      // (1) Legacy positional second arg pointing at a .jsonl dataset.
      const r1 = runScript(["--eval-model", model, setA, setB], {
        COCO_EVAL_BIN: fakeBin,
      });
      expect(r1.status).toBe(2);
      expect(r1.stderr).toContain(".jsonl");
      expect(readFileSync(setB).equals(bytesB)).toBe(true);
      expect(readFileSync(setA).equals(bytesA)).toBe(true);

      // (2) --set a.jsonl --eval-out b.jsonl.
      const r2 = runScript(
        ["--eval-model", model, "--set", setA, "--eval-out", setB],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(r2.status).toBe(2);
      expect(r2.stderr).toContain(".jsonl");
      expect(readFileSync(setB).equals(bytesB)).toBe(true);

      // (3) --set b.jsonl --eval-out b.jsonl (self-overwrite).
      const r3 = runScript(
        ["--eval-model", model, "--set", setB, "--eval-out", setB],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(r3.status).toBe(2);
      expect(r3.stderr).toContain(".jsonl");
      expect(readFileSync(setB).equals(bytesB)).toBe(true);

      // Non-existent .jsonl output name is also refused.
      const freshJsonl = join(dir, "new-out.jsonl");
      const rNewJsonl = runScript(
        ["--eval-model", model, "--set", setA, "--eval-out", freshJsonl],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rNewJsonl.status).toBe(2);
      expect(existsSync(freshJsonl)).toBe(false);

      // Existing non-report text file (and bad-byte prefix) is refused and untouched.
      const notesTxt = join(dir, "notes.txt");
      const notesBytes = Buffer.from("user notes — do not overwrite\n");
      writeFileSync(notesTxt, notesBytes);
      const rTxt = runScript(
        ["--eval-model", model, "--set", setA, "--eval-out", notesTxt],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rTxt.status).toBe(2);
      expect(rTxt.stderr).toContain("non-report file");
      expect(readFileSync(notesTxt).equals(notesBytes)).toBe(true);

      const badBytesFile = join(dir, "bad.md");
      const badBytes = Buffer.from([
        ...Buffer.from("# Local model eval comparison"),
        0x00,
        0xff,
        0x0a,
      ]);
      writeFileSync(badBytesFile, badBytes);
      const rBad = runScript(
        ["--eval-model", model, "--set", setA, "--eval-out", badBytesFile],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rBad.status).toBe(2);
      expect(readFileSync(badBytesFile).equals(badBytes)).toBe(true);

      // Existing prior comparison report MAY be overwritten.
      const oldReport = join(dir, "old-report.md");
      writeFileSync(
        oldReport,
        "# Local model eval comparison\n\n| Model | Status |\n",
      );
      const rOld = runScript(
        [...SRV_ARGS, "model-new", "--set", setA, "--eval-out", oldReport],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rOld.status).toBe(0);
      const updated = readFileSync(oldReport, "utf8");
      expect(updated.startsWith("# Local model eval comparison\n")).toBe(true);
      expect(updated).toContain("| model-new |");

      // Under-lock check: if a non-report file appears at --eval-out while the eval is running, refuse and keep it intact.
      const racedOut = join(dir, "raced-report.md");
      const raceBin = join(dir, "race-bin.sh");
      writeFileSync(
        raceBin,
        `#!/usr/bin/env bash
set -euo pipefail
OUT=""
while [ "$#" -gt 0 ]; do case "$1" in --eval-out) OUT="$2"; shift 2 ;; *) shift ;; esac; done
printf 'created mid-run\\n' > "$RACE_TARGET"
cat > "$OUT" <<EOF
# Cleanup eval
- Meaning kept: 4/4 PASS (bar: all takes)
Latency: 8.00 s total (2.00 sec/sentence, 4 sentences)
| a.jsonl | m | 4/4 | 2.00 | PASS |
EOF
`,
      );
      chmodSync(raceBin, 0o755);
      const rRace = runScript(
        [...SRV_ARGS, "model-race", "--set", setA, "--eval-out", racedOut],
        { COCO_EVAL_BIN: raceBin, RACE_TARGET: racedOut },
      );
      expect(rRace.status).toBe(2);
      expect(rRace.stderr).toContain("non-report file");
      expect(readFileSync(racedOut, "utf8")).toBe("created mid-run\n");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);

  test("High 2: refuses mixing --eval-model with --eval-server and refuses --eval-model-id without --eval-server", () => {
    const dir = mkdtempSync(join(tmpdir(), "eval-script-h2-"));
    try {
      const model = join(dir, "m.gguf");
      writeFileSync(model, "fake-gguf");

      const mixed = runScript(["--eval-model", model, ...SRV_ARGS, "qwen4"]);
      expect(mixed.status).toBe(2);
      expect(mixed.stderr).toContain("cannot pass both");

      const orphanId = runScript([
        "--eval-model",
        model,
        "--eval-model-id",
        "qwen4",
      ]);
      expect(orphanId.status).toBe(2);
      expect(orphanId.stderr).toContain(
        "--eval-model-id requires --eval-server",
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("creates missing output dir, shows custom set column, computes sentence-weighted sec/sentence, and matches literal filenames", () => {
    const dir = mkdtempSync(join(tmpdir(), "eval-script-summary-"));
    try {
      const fakeBin = makeFakeBin(dir);
      const customSet = join(dir, "custom-special.jsonl");
      writeFileSync(customSet, '{"id":"c1"}\n');
      const outPath = join(dir, "nested", "reports", "cmp.md");

      const r1 = runScript(
        [...SRV_ARGS, "model-a", "--set", customSet, "--eval-out", outPath],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(r1.status).toBe(0);
      expect(existsSync(outPath)).toBe(true);
      const md1 = readFileSync(outPath, "utf8");
      expect(md1).toContain("| custom-special |");
      expect(md1).toContain("| model-a |");
      expect(md1).toContain("4/4 (2.00s)");

      // Weighted sec/sentence across --all: (60 + 66 + 6*8) / (6 + 66 + 6*4) = 174/96 = 1.81s (not 2.88s).
      const weightedOut = join(dir, "weighted.md");
      const rAll = runScript(
        [...SRV_ARGS, "model-weighted", "--all", "--eval-out", weightedOut],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rAll.status).toBe(0);
      const weightedMd = readFileSync(weightedOut, "utf8");
      expect(weightedMd).toContain("| 1.81 | PASS |");
      expect(weightedMd).not.toContain("| 2.88 |");

      // Missing explicit --set path is refused upfront (never rewritten to foo.jsonl.jsonl).
      const missingSet = runScript(
        [...SRV_ARGS, "model-x", "--set", join(dir, "does-not-exist.jsonl")],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(missingSet.status).toBe(2);
      expect(missingSet.stderr).toContain("Eval set not found");

      // Regex metacharacters in filename (cases[1].jsonl) match literally.
      const regexSet = join(dir, "cases[1].jsonl");
      writeFileSync(regexSet, '{"id":"rx1"}\n');
      const regexOut = join(dir, "regex-out.md");
      const rRegex = runScript(
        [...SRV_ARGS, "model-rx", "--set", regexSet, "--eval-out", regexOut],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rRegex.status).toBe(0);
      expect(readFileSync(regexOut, "utf8")).toContain("4/4 (2.00s)");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);

  test("appends inside summary table, preserves 0600/0644 permissions, rejects mismatched columns and symlinks, and keeps holder lock on killed waiter", async () => {
    const dir = mkdtempSync(join(tmpdir(), "eval-script-append-"));
    try {
      const fakeBin = makeFakeBin(dir);
      const customSet = join(dir, "custom-special.jsonl");
      const otherSet = join(dir, "other-custom.jsonl");
      writeFileSync(customSet, '{"id":"c1"}\n');
      writeFileSync(otherSet, '{"id":"c2"}\n');
      const reportDir = join(dir, "nested", "reports");
      const outPath = join(reportDir, "cmp.md");

      expect(
        runScript(
          [...SRV_ARGS, "model-a", "--set", customSet, "--eval-out", outPath],
          { COCO_EVAL_BIN: fakeBin },
        ).status,
      ).toBe(0);

      // Append inserts row inside summary table BEFORE '# Cleanup eval' details.
      chmodSync(outPath, 0o600);
      expect(
        runScript(
          [
            ...SRV_ARGS,
            "model-b",
            "--set",
            customSet,
            "--eval-out",
            outPath,
            "--append",
          ],
          { COCO_EVAL_BIN: fakeBin },
        ).status,
      ).toBe(0);
      const md2 = readFileSync(outPath, "utf8");
      const modelAIdx = md2.indexOf("| model-a |");
      const modelBIdx = md2.indexOf("| model-b |");
      const detailsIdx = md2.indexOf("# Cleanup eval");
      expect(modelAIdx).toBeGreaterThan(-1);
      expect(modelBIdx).toBeGreaterThan(modelAIdx);
      expect(modelBIdx).toBeLessThan(detailsIdx);
      expect(statSync(outPath).mode & 0o777).toBe(0o600);

      // 0644 permissions are preserved too, and no temp files linger.
      chmodSync(outPath, 0o644);
      expect(
        runScript(
          [
            ...SRV_ARGS,
            "model-c",
            "--set",
            customSet,
            "--eval-out",
            outPath,
            "--append",
          ],
          { COCO_EVAL_BIN: fakeBin },
        ).status,
      ).toBe(0);
      expect(statSync(outPath).mode & 0o777).toBe(0o644);
      expect(
        readdirSync(reportDir).filter((n) =>
          n.startsWith(".cleanup-eval.tmp."),
        ),
      ).toEqual([]);

      // Incompatible column schema is rejected with exit 2.
      const badAppend = runScript(
        [
          ...SRV_ARGS,
          "model-mismatch",
          "--set",
          otherSet,
          "--eval-out",
          outPath,
          "--append",
        ],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(badAppend.status).toBe(2);
      expect(badAppend.stderr).toContain("different columns");

      // Symlink --eval-out is rejected without modifying its target.
      const linkTarget = join(dir, "real-target.md");
      writeFileSync(linkTarget, "target-sentinel\n");
      const symOut = join(dir, "latest.md");
      symlinkSync(linkTarget, symOut);
      const rSym = runScript(
        [
          ...SRV_ARGS,
          "model-sym",
          "--set",
          customSet,
          "--eval-out",
          symOut,
          "--append",
        ],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rSym.status).toBe(2);
      expect(rSym.stderr).toContain("symlink");
      expect(readFileSync(linkTarget, "utf8")).toBe("target-sentinel\n");

      // Non-regular destination (FIFO) is rejected in overwrite mode without replacing it.
      const fifoOut = join(dir, "out.fifo");
      expect(spawnSync("mkfifo", [fifoOut]).status).toBe(0);
      const rFifo = runScript(
        [...SRV_ARGS, "model-fifo", "--set", customSet, "--eval-out", fifoOut],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rFifo.status).toBe(2);
      expect(rFifo.stderr).toContain("regular file");
      expect(statSync(fifoOut).isFIFO()).toBe(true);

      // Killed --append waiter must not remove an active holder's lock directory.
      const lockDir = `${outPath}.lock`;
      const doneFile = join(dir, "fake-done");
      mkdirSync(lockDir);
      const waiter = spawn(
        "bash",
        [
          SCRIPT,
          ...SRV_ARGS,
          "model-waiter",
          "--set",
          customSet,
          "--eval-out",
          outPath,
          "--append",
        ],
        {
          env: {
            ...process.env,
            COCO_EVAL_BIN: fakeBin,
            FAKE_DONE_FILE: doneFile,
          },
        },
      );
      for (let i = 0; i < 200 && !existsSync(doneFile); i += 1) {
        await new Promise((resolve) => setTimeout(resolve, 15));
      }
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(waiter.exitCode).toBeNull();
      waiter.kill("SIGTERM");
      const waiterCode = await new Promise<number | null>((resolve) =>
        waiter.once("close", (code) => resolve(code)),
      );
      expect(waiterCode).not.toBe(0);
      expect(existsSync(lockDir)).toBe(true);
      rmSync(lockDir, { recursive: true, force: true });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);

  test("survives early crashes, silent exit-0, malformed reports, and preserves partial-failure stderr", () => {
    const dir = mkdtempSync(join(tmpdir(), "eval-script-fail-"));
    try {
      const fakeBin = makeFakeBin(dir);
      const customSet = join(dir, "custom-special.jsonl");
      writeFileSync(customSet, '{"id":"c1"}\n');

      // Early crash without report still writes summary table with ERR and exits 1.
      const failSet = join(dir, "fail-early.jsonl");
      writeFileSync(failSet, '{"id":"f1"}\n');
      const failOut = join(dir, "fail-report.md");
      const rFail = runScript(
        [...SRV_ARGS, "model-crash", "--set", failSet, "--eval-out", failOut],
        { COCO_EVAL_BIN: fakeBin },
      );
      expect(rFail.status).toBe(1);
      expect(rFail.stderr).toContain("simulated crash");
      const failMd = readFileSync(failOut, "utf8");
      expect(failMd).toContain("| fail-early |");
      expect(failMd).toContain("| model-crash |");
      expect(failMd).toContain("ERR");

      // Silent exit-0 without report marks FAIL and exits 1.
      const silentBin = join(dir, "silent-bin.sh");
      writeFileSync(silentBin, "#!/usr/bin/env bash\nexit 0\n");
      chmodSync(silentBin, 0o755);
      const silentOut = join(dir, "silent-out.md");
      const rSilent = runScript(
        [
          ...SRV_ARGS,
          "model-silent",
          "--set",
          customSet,
          "--eval-out",
          silentOut,
        ],
        { COCO_EVAL_BIN: silentBin },
      );
      expect(rSilent.status).toBe(1);
      expect(readFileSync(silentOut, "utf8")).toContain("| FAIL |");

      // Malformed report without summary row marks ERR + FAIL and exits 1.
      const malformedBin = join(dir, "malformed-bin.sh");
      writeFileSync(
        malformedBin,
        `#!/usr/bin/env bash
OUT=""
while [ "$#" -gt 0 ]; do
  case "$1" in --eval-out) OUT="$2"; shift 2 ;; *) shift ;; esac
done
printf 'partial garbage without latency or meaning line\\n' > "$OUT"
exit 0
`,
      );
      chmodSync(malformedBin, 0o755);
      const malformedOut = join(dir, "malformed-out.md");
      const rMalformed = runScript(
        [
          ...SRV_ARGS,
          "model-malformed",
          "--set",
          customSet,
          "--eval-out",
          malformedOut,
        ],
        { COCO_EVAL_BIN: malformedBin },
      );
      expect(rMalformed.status).toBe(1);
      expect(readFileSync(malformedOut, "utf8")).toContain("| ERR |");
      expect(readFileSync(malformedOut, "utf8")).toContain("| FAIL |");

      // Truncated row and FAIL status row with exit-0 both fail overall.
      const failStatusBin = join(dir, "fail-status-bin.sh");
      writeFileSync(
        failStatusBin,
        `#!/usr/bin/env bash
OUT=""
while [ "$#" -gt 0 ]; do case "$1" in --eval-out) OUT="$2"; shift 2 ;; *) shift ;; esac; done
printf '| custom-special.jsonl | m | 1/4 | 1.50 | FAIL |\\n' > "$OUT"
`,
      );
      chmodSync(failStatusBin, 0o755);
      const failStatusOut = join(dir, "fail-status-out.md");
      const rFailStatus = runScript(
        [
          ...SRV_ARGS,
          "model-fail-row",
          "--set",
          customSet,
          "--eval-out",
          failStatusOut,
        ],
        { COCO_EVAL_BIN: failStatusBin },
      );
      expect(rFailStatus.status).toBe(1);
      expect(readFileSync(failStatusOut, "utf8")).toContain("1/4 (1.50s)");
      expect(readFileSync(failStatusOut, "utf8")).toContain("| FAIL |");

      const truncBin = join(dir, "trunc-bin.sh");
      writeFileSync(
        truncBin,
        `#!/usr/bin/env bash
OUT=""
while [ "$#" -gt 0 ]; do case "$1" in --eval-out) OUT="$2"; shift 2 ;; *) shift ;; esac; done
printf '| custom-special.jsonl | m | 4/4 |\\n' > "$OUT"
`,
      );
      chmodSync(truncBin, 0o755);
      const truncOut = join(dir, "trunc-out.md");
      const rTrunc = runScript(
        [
          ...SRV_ARGS,
          "model-trunc",
          "--set",
          customSet,
          "--eval-out",
          truncOut,
        ],
        { COCO_EVAL_BIN: truncBin },
      );
      expect(rTrunc.status).toBe(1);
      expect(readFileSync(truncOut, "utf8")).toContain("| ERR |");
      expect(readFileSync(truncOut, "utf8")).toContain("| FAIL |");

      // Partial report + non-zero exit preserves stderr for both cleanup and notes_eval.
      const partialFailBin = join(dir, "partial-fail.sh");
      writeFileSync(
        partialFailBin,
        `#!/usr/bin/env bash
OUT=""
while [ "$#" -gt 0 ]; do
  case "$1" in --eval-out) OUT="$2"; shift 2 ;; *) shift ;; esac
done
printf '# Cleanup eval\\npartial body\\n' > "$OUT"
echo "cleanup-partial-boom" >&2
exit 1
`,
      );
      chmodSync(partialFailBin, 0o755);
      const partialNotesBin = join(dir, "partial-notes-fail.sh");
      writeFileSync(
        partialNotesBin,
        `#!/usr/bin/env bash
printf 'partial notes body\\n'
echo "notes-partial-boom" >&2
exit 1
`,
      );
      chmodSync(partialNotesBin, 0o755);
      const notesDir = join(dir, "notes-fx");
      mkdirSync(notesDir);
      const partialOut = join(dir, "partial-out.md");
      const rPartial = runScript(
        [
          ...SRV_ARGS,
          "model-partial",
          "--set",
          customSet,
          "--notes-fixtures",
          notesDir,
          "--eval-out",
          partialOut,
        ],
        {
          COCO_EVAL_BIN: partialFailBin,
          COCO_NOTES_EVAL_BIN: partialNotesBin,
        },
      );
      expect(rPartial.status).toBe(1);
      expect(rPartial.stderr).toContain("cleanup-partial-boom");
      expect(rPartial.stderr).toContain("notes-partial-boom");
      const partialMd = readFileSync(partialOut, "utf8");
      expect(partialMd).toContain("cleanup-partial-boom");
      expect(partialMd).toContain("notes-partial-boom");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);
});
