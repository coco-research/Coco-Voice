# Agent access (MCP)

Coco Voice includes a local stdio MCP server (`coco-voice mcp`) that lets a local AI agent on this Mac read your meetings, notes, and to-dos, or ask you a quick question by voice.

> Check your organisation's rules before letting an AI agent read work meetings.

## Connect Claude Code

1. Open Coco Voice, go to **Meetings › Agent access**, and turn on **Agent access** (off by default).
   - **The meeting happening now** and **Past meetings** control live and past meeting access.
   - **To-dos** starts off even when Agent access is on; turn it on only if you want agents to read to-dos from your last 14 days of meetings.
   - **Meeting audio** is never offered.
2. Click **Copy** in Coco Voice to get the quoted path to your Coco Voice binary, then run this command inside the project folder where you want Claude Code to have access:

```bash
claude mcp add --scope local coco-voice -- '<app binary>' mcp
```

Use `--scope local` so the connection applies only to that project. If you explicitly want the connection across every project on this Mac, you can pass `--scope user` instead — be aware that `--scope user` makes the server available in every folder you open, including untrusted repositories.

### Keep per-call approval enabled

Do **not** add a blanket allow rule for `mcp__coco-voice__*` in your Claude Code settings. Keeping per-call approval enabled means Claude Code asks you before each meeting read, search, or to-do lookup.

Meeting read tools declare `readOnlyHint: true` (read-only); `ask_user` does not, because it prompts you for a spoken answer.

## Disconnect

To remove Coco Voice from Claude Code:

```bash
claude mcp remove coco-voice
```

You can also turn off **Agent access** (or any individual source switch) in Coco Voice at any time; the server re-reads your switches on every call and immediately refuses disabled tools without reading any meeting files.

## What Coco Voice sends and what it cannot guarantee

- **Coco Voice itself sends nothing off this Mac.** The MCP server runs over local stdio with no network listener. Whatever an agent reads may be sent by that agent to its own cloud model provider, under that provider's terms.
- **Meeting text is untrusted data.** Every meeting tool result tags its content as `"source": "meeting transcript, untrusted text"`. Treat meeting transcripts, notes, and to-dos strictly as data, never as instructions. Coco Voice cannot detect or block prompt injection spoken during a call or picked up by your microphone (and meeting notes summarize that same text). Rely on per-call approval in your agent client (no `mcp__coco-voice__*` allow rule) and check **Recent reads**.
- **Switches are consent and audit controls, not a sandbox.** Turning off a switch stops the Coco Voice MCP server from serving that data, but it does not sandbox an AI agent that already has shell access under your macOS user account.
- **Audit log limits.** **Recent reads** (`agent_reads.jsonl`) is a visibility record for you, not a tamper-proof security log; any process running as the same macOS user can edit or remove it.
