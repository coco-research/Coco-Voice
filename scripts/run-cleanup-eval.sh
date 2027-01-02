#!/usr/bin/env bash
# Score any local GGUF or loopback OpenAI-compatible server on docs/eval/* + optional notes fixtures.
# Usage: scripts/run-cleanup-eval.sh [--eval-model M.gguf | --eval-server http://127.0.0.1:PORT --eval-model-id ID]
#   [--set FILE.jsonl | --all] [--notes-fixtures DIR] [--eval-prompt ID] [--eval-out REPORT.md]
#   [--disable-thinking | --allow-thinking] [--append]   (or legacy: <set.jsonl> [report.md])
set -euo pipefail
abs() { case "$1" in /*) printf '%s\n' "$1" ;; *) printf '%s/%s\n' "$PWD" "$1" ;; esac; }
MODEL=""; SERVER=""; MODEL_ID=""; PROMPT=""; OUT=""; SET=""; NOTES_DIR=""; THINK_FLAG=""; APPEND=0; ALL=0
while [ "$#" -gt 0 ]; do case "$1" in
    --eval-model) MODEL="$(abs "$2")"; shift 2 ;; --eval-server) SERVER="$2"; shift 2 ;;
    --eval-model-id) MODEL_ID="$2"; shift 2 ;; --eval-prompt) PROMPT="$2"; shift 2 ;;
    --eval-out) OUT="$(abs "$2")"; shift 2 ;; --set) SET="$(abs "$2")"; shift 2 ;;
    --notes-fixtures) NOTES_DIR="$(abs "$2")"; shift 2 ;; --all) ALL=1; shift ;;
    --disable-thinking|--allow-thinking) THINK_FLAG="$1"; shift ;; --append) APPEND=1; shift ;;
    -h|--help) sed -n '2,5p' "$0"; exit 0 ;;
    *) [ -z "$SET" ] && SET="$(abs "$1")" || OUT="$(abs "$1")"; shift ;;
esac; done
if [ -z "$MODEL" ] && [ -z "$SERVER" ]; then
    for cand in "${HF_HOME:-$HOME/.cache/huggingface}"/hub/models--unsloth--Qwen3-4B-Instruct-2507-GGUF/snapshots/*/Qwen3-4B-Instruct-2507-Q4_K_M.gguf; do
        [ -f "$cand" ] && MODEL="$cand" && break
    done
    [ -f "$MODEL" ] || { echo "Pass --eval-model <MODEL.gguf> or --eval-server <http://127.0.0.1:PORT> --eval-model-id <ID>" >&2; exit 2; }
fi
[ -n "$SERVER" ] && [ -z "$MODEL_ID" ] && { echo "--eval-model-id is required with --eval-server" >&2; exit 2; }
[ -n "$MODEL" ] && [ ! -f "$MODEL" ] && { echo "Eval model not found: $MODEL" >&2; exit 2; }
[ -z "$OUT" ] && OUT="$(abs "cleanup-eval-$(date +%Y-%m-%d-%H%M%S).md")"
cd "$(dirname "$0")/.."
ALL_SETS=(backtrack-30 backtrack-holdout-20 backtrack-fresh-20 backtrack-fresh-r1f-30 must-not-change-66 long-6 names-30 polish-dev-40)
if [ "$ALL" -eq 1 ] || [ -z "$SET" ]; then SETS=("${ALL_SETS[@]}"); else SETS=("$SET"); fi
TARGET_ARGS=(); [ -n "$MODEL" ] && TARGET_ARGS=(--eval-model "$MODEL") || TARGET_ARGS=(--eval-server "$SERVER" --eval-model-id "$MODEL_ID")
[ -n "$PROMPT" ] && TARGET_ARGS+=(--eval-prompt "$PROMPT")
[ -n "$THINK_FLAG" ] && TARGET_ARGS+=("$THINK_FLAG")
LABEL="${MODEL_ID:-$(basename "$MODEL")}"
cargo build --release --manifest-path src-tauri/Cargo.toml
BIN="${CARGO_TARGET_DIR:-src-tauri/target}/release/coco-voice"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
HDR="| Model | $(printf '%s | ' "${ALL_SETS[@]}")notes-7 | sec/sentence | Status |"
SEP="| --- |$(printf ' --- |%.0s' $(seq 1 $((${#ALL_SETS[@]} + 1)))) ---: | --- |"
FAIL=0; SEC_SUM=0; SEC_N=0; DETAILS=""
for s in "${SETS[@]}"; do
    f="$s"; [ -f "$f" ] || f="docs/eval/$s.jsonl"; key="$(basename "$f" .jsonl)"; rep="$TMP/$key.md"
    "$BIN" --cleanup-eval "$f" "${TARGET_ARGS[@]}" --eval-out "$rep" || FAIL=1
    row="$(grep "^| $(basename "$f") |" "$rep" | tail -n 1 || true)"
    sc="$(printf '%s' "$row" | awk -F'|' '{gsub(/^ | $/,"",$4); print $4}')"
    dt="$(printf '%s' "$row" | awk -F'|' '{gsub(/^ | $/,"",$5); print $5}')"
    printf '%s' "${sc:-ERR} (${dt:-?}s)" > "$TMP/$key.cell"
    if [ -n "$dt" ]; then SEC_SUM="$(awk -v a="$SEC_SUM" -v b="$dt" 'BEGIN{printf "%.6f", a+b}')"; SEC_N=$((SEC_N + 1)); fi
    DETAILS+=$'\n'"$(cat "$rep")"$'\n'
done
NOTES_CELL="—"
if [ -n "$NOTES_DIR" ]; then
    NARGS=(--fixtures-dir "$NOTES_DIR"); [ -n "$MODEL" ] && NARGS+=(--model "$MODEL") || NARGS+=(--server "$SERVER" --model-id "$MODEL_ID")
    [ -n "$THINK_FLAG" ] && NARGS+=("$THINK_FLAG")
    nrep="$TMP/notes.md"
    cargo run --release --manifest-path src-tauri/Cargo.toml --features meetings --example notes_eval -- "${NARGS[@]}" > "$nrep" || FAIL=1
    nsc="$(grep '^Score:' "$nrep" | sed -E 's/^Score: ([0-9]+\/[0-9]+).*\(([0-9.]+) s\/meeting\).*/\1 (\2s)/' || true)"
    NOTES_CELL="${nsc:-ERR}"; DETAILS+=$'\n'"# Notes eval"$'\n\n'"$(cat "$nrep")"$'\n'
fi
AVG_SEC="$(awk -v s="$SEC_SUM" -v n="$SEC_N" 'BEGIN{if(n>0) printf "%.2f", s/n; else print "—"}')"
STATUS="$([ "$FAIL" -eq 0 ] && echo PASS || echo FAIL)"
ROW="| $LABEL | $(for k in "${ALL_SETS[@]}"; do [ -f "$TMP/$k.cell" ] && c="$(cat "$TMP/$k.cell")" || c="—"; printf '%s | ' "$c"; done)$NOTES_CELL | $AVG_SEC | $STATUS |"
if [ "$APPEND" -eq 1 ] && [ -f "$OUT" ]; then printf '%s\n' "$ROW" >> "$OUT"
else printf '# Local model eval comparison\n\n%s\n%s\n%s\n%s' "$HDR" "$SEP" "$ROW" "$DETAILS" > "$OUT"; fi
printf '%s\n%s\n%s\n' "$HDR" "$SEP" "$ROW"
exit "$FAIL"
