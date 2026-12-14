import { execFileSync, spawn } from "node:child_process";
import {
  chmodSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { isAbsolute, join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

const liveTool = "live_meeting_transcript";
const notesTool = "get_meeting";
const productionId = "com.cocoresearch.cocovoice";
const protocolVersion = "2025-06-18";
const usage =
  "Usage: bun scripts/mcp-live-e2e.ts [--keep] --app <Lab bundle.app> -- <absolute writer binary> <args...>";

class HarnessError extends Error {}

function requireThat(condition: unknown, message: string): asserts condition {
  if (!condition) throw new HarnessError(message);
}

function object(value: unknown): Record<string, unknown> {
  requireThat(
    value !== null && typeof value === "object" && !Array.isArray(value),
    "expected a JSON object",
  );
  return value as Record<string, unknown>;
}

function positiveInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0;
}

function argumentsForRun(args: string[]) {
  const separator = args.indexOf("--");
  const options = args.slice(0, separator).filter((arg) => arg !== "--keep");
  const writer = args.slice(separator + 1);
  requireThat(
    process.platform === "darwin" &&
      separator >= 0 &&
      options.length === 2 &&
      options[0] === "--app" &&
      options[1].endsWith(".app") &&
      writer.length > 0 &&
      isAbsolute(writer[0]),
    usage,
  );
  return {
    app: options[1],
    writer,
    keep: args.slice(0, separator).includes("--keep"),
  };
}

function labBundle(path: string) {
  const bundle = realpathSync(path);
  const plist = join(bundle, "Contents", "Info.plist");
  const bin = join(bundle, "Contents", "MacOS", "coco-voice");
  for (const file of [plist, bin]) {
    requireThat(
      realpathSync(file) === file && lstatSync(file).isFile(),
      "Lab bundle files must be regular and contained in the bundle",
    );
  }
  requireThat(
    !lstatSync(join(bundle, "Contents", "MacOS", "portable"), {
      throwIfNoEntry: false,
    }),
    "portable-mode bundles are excluded",
  );
  const extract = (key: string) =>
    execFileSync(
      "/usr/bin/plutil",
      ["-extract", key, "raw", "-o", "-", plist],
      {
        encoding: "utf8",
        timeout: 5_000,
        stdio: ["ignore", "pipe", "ignore"],
      },
    ).trim();
  const identifier = extract("CFBundleIdentifier");
  requireThat(
    /^[A-Za-z0-9][A-Za-z0-9.-]*$/.test(identifier) &&
      identifier.toLowerCase() !== productionId,
    "a non-production Lab bundle identifier is required",
  );
  // The binary reads the identifier from XML itself to admit the data override.
  const xml = readFileSync(plist, "utf8");
  const marker = "<key>CFBundleIdentifier</key>";
  const markerAt = xml.indexOf(marker);
  const xmlId =
    markerAt < 0
      ? undefined
      : xml
          .slice(markerAt + marker.length)
          .match(/^\s*<string>([^<]+)<\/string>/)?.[1];
  requireThat(
    xmlId?.trim() === identifier,
    "Lab bundle must expose the same identifier in XML",
  );
  const version = extract("CFBundleShortVersionString");
  requireThat(
    /^[A-Za-z0-9][A-Za-z0-9.+-]*$/.test(version),
    "Lab bundle version is missing or invalid",
  );
  return { bundle, bin, identifier, version };
}

function startChild(command: string[], cwd: string, env: NodeJS.ProcessEnv) {
  const child = spawn(command[0], command.slice(1), {
    cwd,
    env,
    detached: true,
    stdio: ["pipe", "pipe", "ignore"],
  });
  child.stdin.on("error", () => child.stdin.destroy());
  const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
  const exit = new Promise<number | null>((resolve) => {
    child.once("error", () => resolve(null));
    child.once("close", resolve);
  });
  return { child, lines, exit };
}

async function bounded<T>(work: Promise<T>, ms: number, signal: AbortSignal) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let onAbort: (() => void) | undefined;
  try {
    const limit = new Promise<never>((_, reject) => {
      onAbort = () =>
        reject(new HarnessError("G2 interrupted or exceeded ten minutes"));
      if (signal.aborted) {
        onAbort();
        return;
      }
      timer = setTimeout(
        () => reject(new HarnessError("child response timed out")),
        ms,
      );
      signal.addEventListener("abort", onAbort, { once: true });
    });
    return await Promise.race([work, limit]);
  } finally {
    clearTimeout(timer);
    if (onAbort) signal.removeEventListener("abort", onAbort);
  }
}

async function main() {
  const children: ReturnType<typeof startChild>[] = [];
  const written = new Map<number, number>();
  const seen = new Map<number, number>();
  const stop = new AbortController();
  const interrupt = () => stop.abort();
  const signals = ["SIGINT", "SIGTERM", "SIGHUP"] as const;
  for (const name of signals) process.on(name, interrupt);
  const signal = AbortSignal.any([stop.signal, AbortSignal.timeout(600_000)]);
  const receipt = {
    status: "fail",
    bundle: "",
    identifier: "",
    version: "",
    tempDir: "",
    toolsListed: 0,
    segmentsWritten: 0,
    segmentsRead: 0,
    slowestLatencyMs: null as number | null,
    medianLatencyMs: null as number | null,
    refusals: {} as Record<string, string>,
    failure: "",
  };
  let root: string | undefined;
  let keep = false;
  let stage = "preflight";
  try {
    const options = argumentsForRun(process.argv.slice(2));
    keep = options.keep;
    const { bundle, bin, identifier, version } = labBundle(options.app);
    Object.assign(receipt, { bundle, identifier, version });
    const rawCount = process.env.COCO_VOICE_G2_SEGMENTS ?? "30";
    const count = Number(rawCount);
    requireThat(
      /^\d+$/.test(rawCount) && count >= 1 && count <= 300,
      "segment count must be 1–300",
    );
    requireThat(
      lstatSync(options.writer[0]).isFile(),
      "writer must be a regular test executable",
    );

    root = mkdtempSync(join(realpathSync(tmpdir()), "coco-voice-g2-"));
    root = realpathSync(root);
    receipt.tempDir = root;
    chmodSync(root, 0o700);
    const data = join(root, "data");
    const home = join(root, "home");
    mkdirSync(data, { mode: 0o700 });
    mkdirSync(home, { mode: 0o700 });
    const touch = (path: string, text = "") =>
      writeFileSync(path, text, { flag: "wx", mode: 0o600 });
    const setPolicy = (enabled: boolean) => {
      const pending = join(data, "settings_store.pending.json");
      touch(
        pending,
        JSON.stringify({
          settings: {
            agent_access_enabled: enabled,
            agent_access_live: true,
            agent_access_past: true,
          },
        }),
      );
      renameSync(pending, join(data, "settings_store.json"));
    };
    touch(join(data, ".g2-fixture"));
    setPolicy(true);
    const env = { HOME: home, TMPDIR: root, PATH: "/usr/bin:/bin" };

    stage = "initialize";
    const server = startChild([bin, "mcp"], root, {
      ...env,
      COCO_VOICE_DATA_DIR: data,
    });
    children.push(server);
    const replies = server.lines[Symbol.asyncIterator]();
    let id = 0;
    const send = (message: object) =>
      server.child.stdin.write(`${JSON.stringify(message)}\n`);
    const rpc = async (method: string, params: object) => {
      const requestId = ++id;
      send({ jsonrpc: "2.0", id: requestId, method, params });
      const next = await bounded(replies.next(), 5_000, signal);
      requireThat(!next.done, "MCP exited before answering");
      const wire = object(JSON.parse(next.value));
      requireThat(
        wire.jsonrpc === "2.0" && wire.id === requestId && !wire.error,
        "invalid RPC response",
      );
      return object(wire.result);
    };
    const init = await rpc("initialize", {
      protocolVersion,
      capabilities: {},
      clientInfo: { name: "coco-voice-g2-fixture", version: "1" },
    });
    requireThat(
      init.protocolVersion === protocolVersion,
      "unexpected MCP protocol version",
    );
    send({ jsonrpc: "2.0", method: "notifications/initialized" });
    const { tools } = await rpc("tools/list", {});
    requireThat(Array.isArray(tools), "MCP tools list is missing");
    receipt.toolsListed = tools.length;
    for (const name of [liveTool, notesTool]) {
      requireThat(
        tools.some((tool) => object(tool).name === name),
        "required meetings tool is absent",
      );
    }
    const call = (name: string, args: object) =>
      rpc("tools/call", { name, arguments: args });
    const read = async (name: string, args: object) => {
      const result = await call(name, args);
      requireThat(
        result.isError === false && Array.isArray(result.content),
        "tool refused before access was disabled",
      );
      const item = object(result.content[0]);
      requireThat(
        item.type === "text" && typeof item.text === "string",
        "missing JSON tool payload",
      );
      return object(JSON.parse(item.text));
    };

    stage = "poll live fixture";
    const writer = startChild(options.writer, root, {
      ...env,
      COCO_VOICE_G2_DATA_DIR: data,
      COCO_VOICE_G2_SEGMENTS: String(count),
    });
    children.push(writer);
    let writerEnded = false;
    let invalidWriter = false;
    let meeting: number | undefined;
    writer.lines.on("line", (line) => {
      const row = line.match(/\bg2_writer id=(\d+) inserted_epoch_ms=(\d+)$/);
      const done = line.match(/\bg2_writer done meeting=(\d+) segments=(\d+)$/);
      if (row) {
        const segment = Number(row[1]);
        const inserted = Number(row[2]);
        if (
          meeting ||
          written.size >= count ||
          !positiveInteger(segment) ||
          !positiveInteger(inserted) ||
          written.has(segment)
        ) {
          invalidWriter = true;
        } else {
          written.set(segment, inserted);
        }
      } else if (done) {
        const meetingId = Number(done[1]);
        if (
          meeting ||
          !positiveInteger(meetingId) ||
          Number(done[2]) !== count ||
          written.size !== count
        ) {
          invalidWriter = true;
        } else {
          meeting = meetingId;
        }
      }
    });
    void writer.exit.then(() => {
      writerEnded = true;
    });
    let cursor = 0;
    let drained = false;
    let liveMeeting: number | undefined;
    const idsMatch = () => {
      const observed = seen.keys();
      return (
        written.size === seen.size &&
        [...written.keys()].every((id) => id === observed.next().value)
      );
    };
    for (;;) {
      requireThat(
        !invalidWriter && (!writerEnded || meeting !== undefined),
        "invalid writer output or premature exit",
      );
      const doneAtRequest = meeting !== undefined;
      const payload = await read(liveTool, { after_segment_id: cursor });
      const polledAt = Date.now();
      const { recording, segments } = payload;
      requireThat(
        typeof recording === "boolean" && Array.isArray(segments),
        "invalid live payload",
      );
      if (recording) {
        const liveId = object(payload.meeting).id;
        requireThat(
          positiveInteger(liveId) &&
            (liveMeeting === undefined || liveMeeting === liveId),
          "unexpected live meeting",
        );
        liveMeeting = liveId;
        for (const item of segments) {
          const segment = object(item).id;
          requireThat(
            positiveInteger(segment) && segment > cursor && seen.size < count,
            "duplicate or out-of-order live segment",
          );
          seen.set(segment, polledAt);
          cursor = segment;
        }
        requireThat(
          payload.next_after_segment_id === cursor,
          "live cursor disagrees with the segment IDs",
        );
        if (
          !drained &&
          written.size === count &&
          seen.size === count &&
          segments.length === 0
        ) {
          requireThat(idsMatch(), "live IDs differ from writer IDs");
          touch(join(data, ".g2-live-drained"), String(cursor));
          drained = true;
        }
      } else {
        requireThat(
          segments.length === 0 && (liveMeeting === undefined || drained),
          "meeting ended before the live cursor was drained",
        );
        if (doneAtRequest) break;
      }
      await delay(1_000, undefined, { signal });
    }
    requireThat(
      drained &&
        meeting !== undefined &&
        liveMeeting === meeting &&
        written.size === count &&
        idsMatch(),
      "incomplete live read",
    );
    requireThat(
      (await bounded(writer.exit, 5_000, signal)) === 0 && !invalidWriter,
      "writer did not exit cleanly",
    );

    stage = "read notes";
    const notesArgs = { meeting_id: meeting };
    const notes = await read(notesTool, notesArgs);
    const header = object(notes.meeting);
    requireThat(
      header.id === meeting &&
        header.status === "notes_ready" &&
        Array.isArray(notes.notes) &&
        notes.notes.some((note) => object(note).text === "Synthetic G2 note."),
      "synthetic notes are missing",
    );
    stage = "verify revocation";
    setPolicy(false);
    for (const [name, args] of [
      [liveTool, { after_segment_id: cursor }],
      [notesTool, notesArgs],
    ] as const) {
      const refused = await call(name, args);
      requireThat(
        refused.isError === true,
        "tool succeeded after Agent access was disabled",
      );
      const code = object(refused.structuredContent).code;
      requireThat(
        code === "agent_access_disabled",
        "unexpected access refusal code",
      );
      receipt.refusals[name] = code;
    }
    // A read can fall between commit and the writer's post-insert timestamp.
    const latencies = [...written]
      .map(([segment, inserted]) => {
        const at = seen.get(segment);
        requireThat(at !== undefined, "missing segment timestamp");
        return at - inserted;
      })
      .sort((a, b) => a - b);
    const middle = Math.floor(latencies.length / 2);
    receipt.medianLatencyMs =
      latencies.length % 2
        ? latencies[middle]
        : (latencies[middle - 1] + latencies[middle]) / 2;
    receipt.slowestLatencyMs = latencies[latencies.length - 1];
    receipt.status = "pass";
  } catch (error) {
    receipt.failure =
      error instanceof HarnessError
        ? `${stage}: ${error.message}`
        : `${stage}: execution failed`;
  } finally {
    // A command may have descendants. Stop the process group before touching its files.
    try {
      let killFailed = false;
      for (const { child, lines } of children) {
        lines.close();
        if (child.pid) {
          try {
            process.kill(-child.pid, "SIGKILL");
          } catch (error) {
            if ((error as NodeJS.ErrnoException).code !== "ESRCH")
              killFailed = true;
          }
        }
        child.stdin.destroy();
        child.stdout.destroy();
      }
      await bounded(
        Promise.all(children.map(({ exit }) => exit)),
        5_000,
        new AbortController().signal,
      );
      requireThat(!killFailed, "could not stop a child process group");
      const groupAlive = () =>
        children.some(({ child }) => {
          if (!child.pid) return false;
          try {
            process.kill(-child.pid, 0);
            return true;
          } catch (error) {
            if ((error as NodeJS.ErrnoException).code === "ESRCH") return false;
            throw error;
          }
        });
      const deadline = Date.now() + 1_000;
      while (groupAlive() && Date.now() < deadline) await delay(50);
      requireThat(!groupAlive(), "child process group remains");
      if (root && !keep) rmSync(root, { recursive: true, force: true });
    } catch {
      receipt.status = "fail";
      receipt.failure = [
        receipt.failure,
        "cleanup failed; scratch was retained",
      ]
        .filter(Boolean)
        .join("; ");
    }
    receipt.segmentsWritten = written.size;
    receipt.segmentsRead = seen.size;
    console.log(JSON.stringify(receipt, null, 2));
    process.exitCode = receipt.status === "pass" ? 0 : 1;
    for (const name of signals) process.removeListener(name, interrupt);
  }
}

await main();
