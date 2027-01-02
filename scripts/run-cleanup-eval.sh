#!/usr/bin/env bash
# Score any local GGUF or loopback OpenAI-compatible server on docs/eval/* + optional notes fixtures.
# Usage: scripts/run-cleanup-eval.sh [--eval-model M.gguf | --eval-server http://127.0.0.1:PORT --eval-model-id ID]
#   [--set FILE.jsonl | --all] [--notes-fixtures DIR] [--eval-prompt ID] [--eval-out REPORT.md]
#   [--disable-thinking | --allow-thinking] [--append]   (or legacy: <set.jsonl> [report.md])
set -euo pipefail

abs() { case "$1" in /*) printf '%s\n' "$1" ;; *) printf '%s/%s\n' "$PWD" "$1" ;; esac; }
die() { printf 'error: %s\n' "$1" >&2; exit 2; }
need_val() {
    [ "$#" -ge 2 ] && [ -n "$2" ] || die "$1 requires a value"
    case "$2" in -*) die "$1 requires a value, got option '$2'" ;; esac
}

REPORT_TITLE="# Local model eval comparison"
is_eval_report() {
    local f="$1"
    local line_bytes=$(( ${#REPORT_TITLE} + 1 ))
    if LC_ALL=C head -c "$line_bytes" "$f" 2>/dev/null | cmp -s - <(printf '%s\n' "$REPORT_TITLE"); then
        return 0
    fi
    cmp -s "$f" <(printf '%s' "$REPORT_TITLE") 2>/dev/null
}
validate_out_target() {
    local out_lower
    out_lower="$(printf '%s' "$OUT" | LC_ALL=C tr '[:upper:]' '[:lower:]')"
    case "$out_lower" in
        *.jsonl) die "--eval-out cannot end in .jsonl: $OUT" ;;
    esac
    [ ! -L "$OUT" ] || die "--eval-out cannot be a symlink: $OUT"
    [ ! -d "$OUT" ] || die "--eval-out points to a directory: $OUT"
    [ ! -e "$OUT" ] || [ -f "$OUT" ] || die "--eval-out must be a regular file: $OUT"
    if [ -f "$OUT" ]; then
        [ -r "$OUT" ] || die "cannot read existing output file: $OUT"
        is_eval_report "$OUT" || die "refusing to overwrite non-report file (expected first line '$REPORT_TITLE'): $OUT"
    fi
}

MODEL=""; SERVER=""; MODEL_ID=""; PROMPT=""; OUT=""; SET_RAW=""; NOTES_DIR=""; THINK_FLAG=""; APPEND=0; ALL=0
POS_ARGS=()
while [ "$#" -gt 0 ]; do
    case "$1" in
        --eval-model) need_val "$@"; MODEL="$(abs "$2")"; shift 2 ;;
        --eval-server) need_val "$@"; SERVER="$2"; shift 2 ;;
        --eval-model-id) need_val "$@"; MODEL_ID="$2"; shift 2 ;;
        --eval-prompt) need_val "$@"; PROMPT="$2"; shift 2 ;;
        --eval-out) need_val "$@"; OUT="$(abs "$2")"; shift 2 ;;
        --set) need_val "$@"; SET_RAW="$2"; shift 2 ;;
        --notes-fixtures) need_val "$@"; NOTES_DIR="$(abs "$2")"; shift 2 ;;
        --all) ALL=1; shift ;;
        --disable-thinking|--allow-thinking)
            [ -z "$THINK_FLAG" ] || [ "$THINK_FLAG" = "$1" ] || die "cannot combine --disable-thinking and --allow-thinking"
            THINK_FLAG="$1"; shift ;;
        --append) APPEND=1; shift ;;
        -h|--help) sed -n '2,5p' "$0"; exit 0 ;;
        -*) die "unknown option: $1" ;;
        *) POS_ARGS+=("$1"); shift ;;
    esac
done

if [ "${#POS_ARGS[@]}" -gt 0 ]; then
    [ "$ALL" -eq 0 ] || die "unexpected extra argument(s) with --all: ${POS_ARGS[*]}"
    [ -z "$SET_RAW" ] || die "unexpected extra argument(s) with --set: ${POS_ARGS[*]}"
    [ "${#POS_ARGS[@]}" -le 2 ] || die "unexpected extra arguments: ${POS_ARGS[*]}"
    [ -n "${POS_ARGS[0]}" ] || die "eval set argument cannot be empty"
    SET_RAW="${POS_ARGS[0]}"
    if [ "${#POS_ARGS[@]}" -eq 2 ]; then
        [ -z "$OUT" ] || die "unexpected extra argument '${POS_ARGS[1]}' when --eval-out is already set"
        [ -n "${POS_ARGS[1]}" ] || die "output path argument cannot be empty"
        OUT="$(abs "${POS_ARGS[1]}")"
    fi
fi

[ "$ALL" -eq 0 ] || [ -z "$SET_RAW" ] || die "cannot pass both --all and --set"
[ -z "$MODEL" ] || [ -z "$SERVER" ] || die "cannot pass both --eval-model and --eval-server"
if [ -n "$MODEL_ID" ] && [ -z "$SERVER" ]; then
    die "--eval-model-id requires --eval-server"
fi
if [ -n "$SERVER" ] && [ -z "$MODEL_ID" ]; then
    die "--eval-model-id is required with --eval-server"
fi

if [ -z "$MODEL" ] && [ -z "$SERVER" ]; then
    for cand in "${HF_HOME:-$HOME/.cache/huggingface}"/hub/models--unsloth--Qwen3-4B-Instruct-2507-GGUF/snapshots/*/Qwen3-4B-Instruct-2507-Q4_K_M.gguf; do
        [ -f "$cand" ] && MODEL="$cand" && break
    done
    [ -f "$MODEL" ] || die "Pass --eval-model <MODEL.gguf> or --eval-server <http://127.0.0.1:PORT> --eval-model-id <ID>"
fi
[ -z "$MODEL" ] || [ -f "$MODEL" ] || die "Eval model not found: $MODEL"
[ -z "$OUT" ] && OUT="$(abs "cleanup-eval-$(date +%Y-%m-%d-%H%M%S).md")"
validate_out_target

ORIG_PWD="$PWD"
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

ALL_SETS=(backtrack-30 backtrack-holdout-20 backtrack-fresh-20 backtrack-fresh-r1f-30 must-not-change-66 long-6 names-30 polish-dev-40)
SETS=()
if [ "$ALL" -eq 1 ] || [ -z "$SET_RAW" ]; then
    for s in "${ALL_SETS[@]}"; do
        SETS+=("$REPO_ROOT/docs/eval/$s.jsonl")
    done
else
    CAND="$(cd "$ORIG_PWD" && abs "$SET_RAW")"
    if [ -f "$CAND" ]; then
        SETS=("$CAND")
    elif [ -f "$REPO_ROOT/docs/eval/$SET_RAW.jsonl" ]; then
        SETS=("$REPO_ROOT/docs/eval/$SET_RAW.jsonl")
    elif [ -f "$REPO_ROOT/docs/eval/$SET_RAW" ]; then
        SETS=("$REPO_ROOT/docs/eval/$SET_RAW")
    else
        die "Eval set not found: $SET_RAW"
    fi
fi

COLS=("${ALL_SETS[@]}")
for f in "${SETS[@]}"; do
    key="$(basename "$f" .jsonl)"
    found=0
    for c in "${COLS[@]}"; do
        [ "$c" = "$key" ] && found=1 && break
    done
    [ "$found" -eq 1 ] || COLS+=("$key")
done

HDR="| Model | $(printf '%s | ' "${COLS[@]}")notes-7 | sec/sentence | Status |"
SEP="| --- |$(printf ' --- |%.0s' $(seq 1 $((${#COLS[@]} + 1)))) ---: | --- |"

TARGET_ARGS=()
if [ -n "$MODEL" ]; then
    TARGET_ARGS=(--eval-model "$MODEL")
else
    TARGET_ARGS=(--eval-server "$SERVER" --eval-model-id "$MODEL_ID")
fi
[ -n "$PROMPT" ] && TARGET_ARGS+=(--eval-prompt "$PROMPT")
[ -n "$THINK_FLAG" ] && TARGET_ARGS+=("$THINK_FLAG")
LABEL="${MODEL_ID:-$(basename "$MODEL")}"

if [ -n "${COCO_EVAL_BIN:-}" ]; then
    BIN="$COCO_EVAL_BIN"
else
    cargo build --release --manifest-path src-tauri/Cargo.toml
    BIN="${CARGO_TARGET_DIR:-src-tauri/target}/release/coco-voice"
fi

TMP="$(mktemp -d)"
LOCK_DIR=""
OUT_TMP=""
cleanup() {
    [ -n "$OUT_TMP" ] && rm -f "$OUT_TMP" 2>/dev/null || true
    [ -n "$LOCK_DIR" ] && rmdir "$LOCK_DIR" 2>/dev/null || true
    rm -rf "$TMP"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

FAIL=0; TOTAL_SECS="0"; TOTAL_TAKES=0; DETAILS=""

for f in "${SETS[@]}"; do
    key="$(basename "$f" .jsonl)"
    rep="$TMP/$key.md"
    errlog="$TMP/$key.err"
    set_failed=0
    if ! "$BIN" --cleanup-eval "$f" "${TARGET_ARGS[@]}" --eval-out "$rep" 2>"$errlog"; then
        FAIL=1
        set_failed=1
        [ -s "$errlog" ] && cat "$errlog" >&2
    fi
    if [ -s "$rep" ]; then
        row="$(awk -v pat="| $(basename "$f") |" 'index($0, pat) == 1 { last = $0 } END { print last }' "$rep")"
        parsed="$(printf '%s\n' "$row" | awk -F'|' 'NF == 7 && $7 ~ /^[[:space:]]*$/ {
            for (i = 3; i <= 6; i++) { gsub(/^[[:space:]]+|[[:space:]]+$/, "", $i) }
            if ($3 != "" && $4 != "" && $4 !~ /\t/ && $5 ~ /^[0-9]+(\.[0-9]+)?$/ && ($6 == "PASS" || $6 == "FAIL")) {
                printf "%s\t%s\t%s", $4, $5, $6
            }
        }')"
        sc=""; dt=""; st=""
        if [ -n "$parsed" ]; then
            IFS=$'\t' read -r sc dt st <<< "$parsed" || true
        fi
        if [ -z "$sc" ] || [ -z "$dt" ] || [ -z "$st" ]; then
            FAIL=1
            printf 'ERR' > "$TMP/$key.cell"
        else
            [ "$st" = "PASS" ] || FAIL=1
            printf '%s' "$sc (${dt}s)" > "$TMP/$key.cell"
        fi
        lat="$(awk '/^Latency:/ { last = $0 } END { print last }' "$rep")"
        set_secs="$(printf '%s' "$lat" | sed -nE 's/^Latency: ([0-9]+(\.[0-9]+)?) s total.*/\1/p')"
        set_takes="$(printf '%s' "$lat" | sed -nE 's/^Latency: .* ([0-9]+) sentences\)$/\1/p')"
        if [ -z "$set_takes" ]; then
            set_takes="$(sed -nE 's/^- Meaning kept: [0-9]+\/([0-9]+).*/\1/p' "$rep" | tail -n 1)"
        fi
        if [ -n "$set_secs" ] && [ -n "$set_takes" ] && [ "$set_takes" -gt 0 ]; then
            TOTAL_SECS="$(awk -v a="$TOTAL_SECS" -v b="$set_secs" 'BEGIN{printf "%.6f", a+b}')"
            TOTAL_TAKES=$((TOTAL_TAKES + set_takes))
        fi
        DETAILS+=$'\n'"$(cat "$rep")"$'\n'
        if [ "$set_failed" -eq 1 ] && [ -s "$errlog" ]; then
            DETAILS+=$'\n'"Stderr ($key):"$'\n'"$(cat "$errlog")"$'\n'
        fi
    else
        FAIL=1
        printf 'ERR' > "$TMP/$key.cell"
        err_msg="$(cat "$errlog" 2>/dev/null || true)"
        DETAILS+=$'\n'"# Cleanup eval ($key)"$'\n\n'"ERROR: eval exited without writing a report.${err_msg:+$'\n\n'"$err_msg"}"$'\n'
    fi
done

NOTES_CELL="—"
if [ -n "$NOTES_DIR" ]; then
    NARGS=(--fixtures-dir "$NOTES_DIR")
    if [ -n "$MODEL" ]; then NARGS+=(--model "$MODEL"); else NARGS+=(--server "$SERVER" --model-id "$MODEL_ID"); fi
    [ -n "$THINK_FLAG" ] && NARGS+=("$THINK_FLAG")
    nrep="$TMP/notes.md"
    nerr="$TMP/notes.err"
    notes_failed=0
    if [ -n "${COCO_NOTES_EVAL_BIN:-}" ]; then
        if ! "$COCO_NOTES_EVAL_BIN" "${NARGS[@]}" > "$nrep" 2>"$nerr"; then
            FAIL=1
            notes_failed=1
            [ -s "$nerr" ] && cat "$nerr" >&2
        fi
    else
        if ! cargo run --release --manifest-path src-tauri/Cargo.toml --features meetings --example notes_eval -- "${NARGS[@]}" > "$nrep" 2>"$nerr"; then
            FAIL=1
            notes_failed=1
            [ -s "$nerr" ] && cat "$nerr" >&2
        fi
    fi
    if [ -s "$nrep" ]; then
        nsc="$(sed -nE 's/^Score: ([0-9]+\/[0-9]+) clean meetings \(([0-9]+(\.[0-9]+)?) s\/meeting\)$/\1 (\2s)/p' "$nrep" | tail -n 1)"
        if [ -z "$nsc" ]; then
            FAIL=1
            NOTES_CELL="ERR"
        else
            NOTES_CELL="$nsc"
        fi
        DETAILS+=$'\n'"# Notes eval"$'\n\n'"$(cat "$nrep")"$'\n'
        if [ "$notes_failed" -eq 1 ] && [ -s "$nerr" ]; then
            DETAILS+=$'\n'"Stderr (notes_eval):"$'\n'"$(cat "$nerr")"$'\n'
        fi
    else
        FAIL=1
        NOTES_CELL="ERR"
        nerr_msg="$(cat "$nerr" 2>/dev/null || true)"
        DETAILS+=$'\n'"# Notes eval"$'\n\n'"ERROR: notes_eval exited without output.${nerr_msg:+$'\n\n'"$nerr_msg"}"$'\n'
    fi
fi

AVG_SEC="$(awk -v s="$TOTAL_SECS" -v n="$TOTAL_TAKES" 'BEGIN{if(n>0) printf "%.2f", s/n; else print "—"}')"
STATUS="$([ "$FAIL" -eq 0 ] && echo PASS || echo FAIL)"
ROW="| $LABEL | $(for k in "${COLS[@]}"; do [ -f "$TMP/$k.cell" ] && c="$(cat "$TMP/$k.cell")" || c="—"; printf '%s | ' "$c"; done)$NOTES_CELL | $AVG_SEC | $STATUS |"

OUT_DIR="$(dirname "$OUT")"
mkdir -p "$OUT_DIR"
lock_path="$OUT.lock"
tries=0
while ! mkdir "$lock_path" 2>/dev/null; do
    tries=$((tries + 1))
    [ "$tries" -lt 200 ] || die "timed out waiting for report lock: $lock_path"
    sleep 0.05
done
LOCK_DIR="$lock_path"
validate_out_target
OUT_TMP="$(mktemp "$OUT_DIR/.cleanup-eval.tmp.XXXXXX")"
if [ "$APPEND" -eq 1 ] && [ -f "$OUT" ]; then
    existing_hdr="$(awk '/^\| Model \|/ { print; exit }' "$OUT")"
    [ "$existing_hdr" = "$HDR" ] || die "Cannot append to a report with different columns: $OUT"
    cp -p "$OUT" "$OUT_TMP"
    awk -v new_row="$ROW" '
        BEGIN { in_table = 0; inserted = 0 }
        /^\| --- \|/ { in_table = 1; print; next }
        in_table && !/^\|/ && !inserted { print new_row; inserted = 1; in_table = 0 }
        { print }
        END { if (!inserted) print new_row }
    ' "$OUT" > "$OUT_TMP"
    printf '%s' "$DETAILS" >> "$OUT_TMP"
else
    [ ! -f "$OUT" ] || cp -p "$OUT" "$OUT_TMP"
    printf '%s\n\n%s\n%s\n%s\n%s' "$REPORT_TITLE" "$HDR" "$SEP" "$ROW" "$DETAILS" > "$OUT_TMP"
fi
mv "$OUT_TMP" "$OUT"
OUT_TMP=""
rmdir "$LOCK_DIR"
LOCK_DIR=""

printf '%s\n%s\n%s\n' "$HDR" "$SEP" "$ROW"
exit "$FAIL"
