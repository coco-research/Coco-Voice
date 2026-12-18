#!/usr/bin/env bash
# Publish a release-please draft.
# The by-tag releases endpoint 404s on drafts, so the body is read with
# `gh release view`. --verify-release-commit (workflow_dispatch) only flips
# an existing draft that already has its assets. It never uploads.
# Dispatch reads release notes from main on purpose (CTO decision, so notes
# fixed after tagging ship). Only a draft can be edited, so a published
# release is never rewritten. isDraft is read again immediately before edit.
# On the push path, an already-published release skips cleanly without failing
# main. If release-channel.txt says "pre-release", both push and dispatch
# publish with --draft=false --prerelease --latest=false.
set -euo pipefail

# One scratch dir (downloads + notes). main sets WORK; EXIT removes it.
WORK=""
cleanup() {
  if [[ -n "$WORK" ]]; then
    rm -rf "$WORK" || true
    WORK=""
  fi
}
trap cleanup EXIT

MARKER='<!-- coco-voice-release-notes -->'
PARAGRAPH='These builds are not signed or notarized. Verify downloads with SHA256SUMS. On macOS, right-click the app and choose Open the first time.'
RELEASE_CHANNEL_FILE=${RELEASE_CHANNEL_FILE:-release-channel.txt}

usage() {
  printf '%s\n' 'usage: release-finalize.sh --tag vX.Y.Z [--verify-release-commit] [--dry-run] [--self-test]'
}

tag_ok() {
  [[ "$1" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
}

version_of() {
  printf '%s\n' "${1#v}"
}

# Subject is exactly "chore: release <version>" or that plus " (#<digits>)".
subject_ok() {
  local subject=$1
  local version=$2
  local prefix="chore: release ${version}"
  local rest n
  if [[ "$subject" == "$prefix" ]]; then
    return 0
  fi
  rest=${subject#"${prefix} "}
  if [[ "$rest" == "$subject" ]]; then
    return 1
  fi
  case "$rest" in
    '(#'[0-9]*')') ;;
    *) return 1 ;;
  esac
  n=${rest#"(#"}
  n=${n%)}
  [[ -n "$n" ]] || return 1
  case "$n" in
    *[!0-9]*) return 1 ;;
  esac
  [[ "$rest" == "(#${n})" ]]
}

# List lines that share a key collapse to one line, kept at the first
# occurrence. The key drops release-please links of the form ([text](url))
# and a trailing ", closes [#N](url)" clause (one or more space-separated
# [#N](url) refs). A variant that contains a PR link ([#NN]( wins over one
# that does not. Case and punctuation stay in the key.
dedupe_changelog() {
  python3 -c "$(cat <<'PY'
import re
import sys

link_re = re.compile(r"\(\[[^]]*\]\([^)]*\)\)")
closes_re = re.compile(r",\s*closes(\s+\[[^\]]*\]\([^)]*\))+\s*$")
pr_re = re.compile(r"\(\[#\d+\]\(")


def is_item(line):
    return line.startswith("* ") or line.startswith("- ")


def key(line):
    text = closes_re.sub("", link_re.sub("", line))
    return " ".join(text.split())


text = sys.stdin.read()
if text.endswith("\n"):
    text = text[:-1]
lines = text.split("\n") if text else []

first = {}
chosen = {}
for i, line in enumerate(lines):
    if not is_item(line):
        continue
    k = key(line)
    if k not in first:
        first[k] = i
        chosen[k] = line
    elif pr_re.search(line) and not pr_re.search(chosen[k]):
        chosen[k] = line

out = []
for i, line in enumerate(lines):
    if not is_item(line):
        out.append(line)
        continue
    k = key(line)
    if i == first[k]:
        out.append(chosen[k])

if out:
    sys.stdout.write("\n".join(out) + "\n")
PY
)"
}

body_has_marker() {
  case "$1" in
    *"$MARKER"*) return 0 ;;
    *) return 1 ;;
  esac
}

# Print notes (if any), the unsigned-build paragraph, the deduped body, the marker.
assemble_body() {
  local version=$1
  local existing=$2
  local notes="src/content/release-notes/${version}.md"
  local text=""
  if [[ -s "$notes" ]]; then
    text=$(cat "$notes"; printf x)
    text=${text%x}
    while [[ -n "$text" && "${text: -1}" == $'\n' ]]; do
      text=${text%$'\n'}
    done
    if [[ -n "$text" ]]; then
      printf '%s\n\n' "$text"
    fi
  fi
  case "$text" in
    *"$PARAGRAPH"*) ;;
    *) printf '%s\n\n' "$PARAGRAPH" ;;
  esac
  if [[ -n "$existing" ]]; then
    printf '%s\n' "$existing" | dedupe_changelog
  fi
  printf '%s\n' "$MARKER"
}

# Offline completeness gate. SHA256SUMS may list extra names that are not
# assets: releases up to 0.9.5 also hashed repo files under assets/branding.
check_release_complete() {
  if [[ $# -ne 4 ]]; then
    printf 'usage: check_release_complete <assets_json> <sha256sums> <latest_json> <version>\n' >&2
    return 1
  fi
  if ! python3 - "$@" <<'PY'
import json
import re
import sys
from urllib.parse import unquote, urlsplit

def fail(msg):
    print(msg, file=sys.stderr)
    sys.exit(1)

def load_json(path, label):
    try:
        with open(path, encoding="utf-8") as handle:
            return json.load(handle)
    except (OSError, json.JSONDecodeError) as err:
        fail("%s is not readable json: %s" % (label, err))

def load_sums(path):
    try:
        with open(path, encoding="utf-8") as handle:
            text = handle.read()
    except OSError as err:
        fail("SHA256SUMS is not readable: %s" % err)
    sums = {}
    line_re = re.compile(r"^([0-9a-fA-F]{64})  (.+)$")
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.rstrip("\r")
        if not line:
            continue
        match = line_re.match(line)
        if not match:
            fail("SHA256SUMS line %d is not '<hex>  <name>'" % lineno)
        sums[match.group(2)] = match.group(1).lower()
    return sums

def path_of(url):
    return unquote(urlsplit(url).path).rstrip("/")

def asset_id(api_url):
    if not isinstance(api_url, str):
        return None
    match = re.search(r"/releases/assets/([^/]+)$", path_of(api_url))
    if not match:
        return None
    return match.group(1)

def references_release(url, ids, names, tag):
    if not isinstance(url, str) or not url:
        return False
    path = path_of(url)
    match = re.search(r"/releases/assets/([^/]+)$", path)
    if match:
        return match.group(1) in ids
    match = re.search(r"/releases/download/([^/]+)/([^/]+)$", path)
    if match:
        return match.group(1) == tag and match.group(2) in names
    return False

assets_path, sums_path, latest_path, version = sys.argv[1:5]
doc = load_json(assets_path, "assets json")
assets = doc.get("assets") if isinstance(doc, dict) else doc
if not isinstance(assets, list):
    fail("assets json has no assets array")

sums = load_sums(sums_path)
ids = set()
names = set()
for asset in assets:
    if not isinstance(asset, dict):
        fail("release asset is not an object")
    name = asset.get("name")
    if not isinstance(name, str) or name == "":
        fail("release asset has no name")
    names.add(name)
    found = asset_id(asset.get("apiUrl"))
    if found:
        ids.add(found)
    if name == "SHA256SUMS":
        continue
    digest = asset.get("digest")
    if not isinstance(digest, str) or digest.strip() == "":
        fail("asset %s has no digest in gh output (needs gh >= 2.75 and a GitHub-computed digest)" % name)
    parsed = re.fullmatch(r"(?i)sha256:([0-9a-f]{64})", digest.strip())
    if not parsed:
        fail("asset %s has a malformed digest: %s" % (name, digest.strip()))
    got = parsed.group(1).lower()
    want = sums.get(name)
    if want is None:
        fail("asset %s is missing from SHA256SUMS" % name)
    if want != got:
        fail("asset %s digest %s does not match SHA256SUMS %s" % (name, got, want))

latest = load_json(latest_path, "latest.json")
if not isinstance(latest, dict):
    fail("latest.json is not an object")
got_version = latest.get("version")
if got_version != version:
    fail("latest.json version %s does not equal %s" % (got_version, version))

platforms = latest.get("platforms")
if isinstance(platforms, dict):
    entries = list(platforms.values())
elif isinstance(platforms, list):
    entries = list(platforms)
else:
    entries = []
if not entries:
    fail("latest.json platforms is empty")

tag = version if str(version).startswith("v") else "v" + str(version)
for entry in entries:
    url = entry.get("url") if isinstance(entry, dict) else None
    if not isinstance(url, str) or url == "":
        fail("latest.json platform entry has no url")
    if not references_release(url, ids, names, tag):
        fail("latest.json url %s does not reference an asset of this release" % url)
PY
  then
    return 1
  fi
}

refuse_published() {
  local tag=$1
  local rel=$2
  local draft
  draft=$(printf '%s' "$rel" | jq -r '.isDraft')
  if [[ "$draft" != "true" ]]; then
    printf 'release %s is already published; not editing it\n' "$tag" >&2
    exit 1
  fi
}

# Return 0 when the release is a draft. When already published: push path
# (verify=0) logs a note and returns 2 to skip cleanly; verify=1 exits 1.
# Malformed JSON or non-boolean isDraft returns 1 (fail closed).
check_draft_or_skip() {
  local tag=$1
  local rel=$2
  local verify=$3
  local draft
  if ! draft=$(printf '%s' "$rel" | jq -r 'if (.isDraft | type) == "boolean" then (.isDraft | tostring) else error("missing isDraft") end'); then
    printf 'release %s: invalid isDraft in gh output\n' "$tag" >&2
    return 1
  fi
  if [[ "$draft" == "true" ]]; then
    return 0
  fi
  if [[ "$verify" -eq 0 ]]; then
    printf 'release %s is already published; skipping edit\n' "$tag" >&2
    return 2
  fi
  refuse_published "$tag" "$rel"
}

# Read the optional checked-in release channel file (default: release-channel.txt).
# Missing, empty, or comments-only -> empty string (default stable path).
# "pre-release" -> "pre-release". Any other non-empty content fails closed.
read_release_channel() {
  local file=${1:-$RELEASE_CHANNEL_FILE}
  local raw="" line trimmed
  if [[ ! -f "$file" ]]; then
    return 0
  fi
  while IFS= read -r line || [[ -n "$line" ]]; do
    line=${line%$'\r'}
    line=${line%%#*}
    trimmed=$(printf '%s' "$line" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
    if [[ -z "$trimmed" ]]; then
      continue
    fi
    if [[ -n "$raw" ]]; then
      printf 'invalid release channel in %s: multiple values\n' "$file" >&2
      return 1
    fi
    raw=$trimmed
  done <"$file"
  case "$raw" in
    '' | pre-release)
      printf '%s\n' "$raw"
      return 0
      ;;
    *)
      printf 'invalid release channel in %s: %s (expected pre-release or empty)\n' "$file" "$raw" >&2
      return 1
      ;;
  esac
}

# First vX.Y.Z in a newest-first list. Caller sorts; this does not.
pick_latest_tag() {
  local line
  while IFS= read -r line || [[ -n "$line" ]]; do
    if tag_ok "$line"; then
      printf '%s\n' "$line"
      return 0
    fi
  done
  return 1
}

# stdout: --latest or --latest=false. Note on stderr when tag is not highest.
latest_arg() {
  local tag=$1
  local highest=$2
  if [[ -n "$highest" && "$tag" == "$highest" ]]; then
    printf '%s\n' --latest
    return 0
  fi
  printf 'note: %s is not the highest vX.Y.Z tag (%s); passing --latest=false\n' "$tag" "${highest:-(none)}" >&2
  printf '%s\n' --latest=false
}

# Push path always passes --latest. Verify mode only when TAG is the first
# vX.Y.Z from: git tag -l 'v*' --sort=-v:refname
resolve_latest_flag() {
  local tag=$1
  local verify=$2
  local highest
  if [[ "$verify" -eq 0 ]]; then
    printf '%s\n' --latest
    return 0
  fi
  highest=$(git tag -l 'v*' --sort=-v:refname | pick_latest_tag || true)
  latest_arg "$tag" "$highest"
}

# Emit newline-separated gh release edit publish flags (starting with --draft=false).
# Channel "pre-release" forces --prerelease --latest=false on both push and dispatch.
resolve_publish_flags() {
  local tag=$1
  local verify=$2
  local channel=${3:-}
  local latest_flag
  if [[ "$channel" == "pre-release" ]]; then
    printf '%s\n' '--draft=false' '--prerelease' '--latest=false'
    return 0
  fi
  if [[ -n "$channel" ]]; then
    printf 'invalid release channel: %s\n' "$channel" >&2
    return 1
  fi
  latest_flag=$(resolve_latest_flag "$tag" "$verify") || return 1
  if [[ "$latest_flag" != "--latest" && "$latest_flag" != "--latest=false" ]]; then
    printf 'resolve_publish_flags: invalid latest flag: %s\n' "${latest_flag:-(empty)}" >&2
    return 1
  fi
  printf '%s\n' '--draft=false' "$latest_flag"
}

warn_notes() {
  local notes="src/content/release-notes/${1}.md"
  if [[ ! -s "$notes" ]]; then
    printf 'warning: no release notes at %s; publishing without them\n' "$notes" >&2
  fi
}

load_verified_body() {
  local tag=$1
  local version=$2
  local commit subject manifest rel
  if [[ "$(git rev-parse --is-shallow-repository)" == "true" ]]; then
    printf 'shallow checkout: run with fetch-depth: 0\n' >&2
    exit 1
  fi
  git fetch --tags --force origin
  git fetch origin main
  if ! commit=$(git rev-parse --verify "refs/tags/${tag}^{commit}"); then
    printf 'tag %s does not exist\n' "$tag" >&2
    exit 1
  fi
  if ! git merge-base --is-ancestor "$commit" origin/main; then
    printf 'tag %s (%s) is not an ancestor of origin/main\n' "$tag" "$commit" >&2
    exit 1
  fi
  subject=$(git log -1 --format=%s "$commit")
  if ! subject_ok "$subject" "$version"; then
    printf 'tag %s commit subject must be '\''chore: release %s'\'' or '\''chore: release %s (#N)'\'', got: %s\n' \
      "$tag" "$version" "$version" "$subject" >&2
    exit 1
  fi
  if ! manifest=$(git show "${commit}:.release-please-manifest.json" | jq -r '."."'); then
    printf 'cannot read .release-please-manifest.json from %s (%s)\n' "$tag" "$commit" >&2
    exit 1
  fi
  if [[ "$manifest" != "$version" ]]; then
    printf 'release manifest for %s is %s, expected %s\n' "$tag" "$manifest" "$version" >&2
    exit 1
  fi
  if ! rel=$(gh release view "$tag" --json isDraft,assets,body); then
    printf 'release %s could not be read\n' "$tag" >&2
    exit 1
  fi
  refuse_published "$tag" "$rel"
  if ! printf '%s' "$rel" | jq -e '(.assets // [] | map(.name) | index("SHA256SUMS")) != null and (.assets // [] | map(.name) | index("latest.json")) != null' >/dev/null; then
    printf 'release %s is missing SHA256SUMS or latest.json; not editing it\n' "$tag" >&2
    exit 1
  fi
  printf '%s\n' "$rel" | jq '{assets:.assets}' >"${WORK}/assets.json"
  if ! gh release download "$tag" --pattern SHA256SUMS --pattern latest.json --dir "$WORK"; then
    printf 'release %s: could not download SHA256SUMS and latest.json\n' "$tag" >&2
    exit 1
  fi
  if ! check_release_complete "${WORK}/assets.json" "${WORK}/SHA256SUMS" "${WORK}/latest.json" "$version"; then
    exit 1
  fi
  BODY=$(printf '%s' "$rel" | jq -r '.body // ""')
}

load_body() {
  local tag=$1
  local rel rc=0
  if ! rel=$(gh release view "$tag" --json body,isDraft); then
    printf 'release %s could not be read\n' "$tag" >&2
    exit 1
  fi
  check_draft_or_skip "$tag" "$rel" 0 || rc=$?
  if [[ "$rc" -eq 2 ]]; then
    ALREADY_PUBLISHED=1
    return 0
  fi
  if [[ "$rc" -ne 0 ]]; then
    exit "$rc"
  fi
  BODY=$(printf '%s' "$rel" | jq -r '.body // ""')
}

apply_edit() {
  local tag=$1
  local notes_file=$2
  local verify=$3
  shift 3
  local publish_flags=("$@")
  local flag has_latest=0
  local rel rc=0
  if [[ ${#publish_flags[@]} -gt 0 ]]; then
    for flag in "${publish_flags[@]}"; do
      case "$flag" in
        --latest | --latest=false) has_latest=$((has_latest + 1)) ;;
      esac
    done
  fi
  if [[ "$has_latest" -ne 1 ]]; then
    printf 'release %s: refusing edit; needs exactly one --latest or --latest=false flag\n' "$tag" >&2
    return 1
  fi
  if [[ "${DRY:-0}" -eq 1 ]]; then
    if [[ -n "$notes_file" ]]; then
      cat "$notes_file"
      printf 'gh release edit %q --notes-file %q' "$tag" "$notes_file"
    else
      printf 'gh release edit %q' "$tag"
    fi
    printf ' %s' "${publish_flags[@]}"
    printf '\n'
    return 0
  fi
  if ! rel=$(gh release view "$tag" --json isDraft); then
    printf 'release %s could not be read\n' "$tag" >&2
    exit 1
  fi
  check_draft_or_skip "$tag" "$rel" "$verify" || rc=$?
  if [[ "$rc" -eq 2 ]]; then
    return 0
  fi
  if [[ "$rc" -ne 0 ]]; then
    exit "$rc"
  fi
  if [[ -n "$notes_file" ]]; then
    gh release edit "$tag" --notes-file "$notes_file" "${publish_flags[@]}"
  else
    gh release edit "$tag" "${publish_flags[@]}"
  fi
}

self_test() {
  local t ver got want
  local fail_tags=(
    ''
    '1.2.3'
    'v1.2'
    'v1.2.3-rc1'
    'v1.2.3 '
    'v1.2.3.4'
    'V1.2.3'
    'v1.2.3;rm'
  )
  for t in "${fail_tags[@]}"; do
    if tag_ok "$t"; then
      printf 'FAIL: accepted invalid tag: %s\n' "$t" >&2
      exit 1
    fi
  done
  for t in v0.9.5 v10.0.0 v01.02.03; do
    if ! tag_ok "$t"; then
      printf 'FAIL: rejected valid tag: %s\n' "$t" >&2
      exit 1
    fi
  done
  ver=$(version_of v0.9.5)
  if [[ "$ver" != "0.9.5" ]]; then
    printf 'FAIL: version_of v0.9.5 -> %s\n' "$ver" >&2
    exit 1
  fi

  if ! subject_ok 'chore: release 0.9.5' '0.9.5'; then
    printf 'FAIL: bare release subject rejected\n' >&2
    exit 1
  fi
  if ! subject_ok 'chore: release 0.9.5 (#67)' '0.9.5'; then
    printf 'FAIL: squash release subject rejected\n' >&2
    exit 1
  fi
  local bad_subject
  for bad_subject in \
    'chore: release 0.9.5 (#67) ' \
    'chore: release 0.9.5 (#x)' \
    'chore: release 0.9.50' \
    'chore: Release 0.9.5' \
    'chore: release 0.9.5 (#67) trailing' \
    'chore: release 0.9.5(#67)'
  do
    if subject_ok "$bad_subject" '0.9.5'; then
      printf 'FAIL: accepted subject: %s\n' "$bad_subject" >&2
      exit 1
    fi
  done

  mkdir -p "$WORK/src/content/release-notes"
  printf 'Note line' > "$WORK/src/content/release-notes/1.2.3.md"
  (
    cd "$WORK"
    assemble_body 1.2.3 $'### Bug Fixes\n* same ([c1](https://example.com/c))\n* same ([#4](https://example.com/i)) ([c1](https://example.com/c))'
  ) >"$WORK/out"
  want=$(printf 'Note line\n\n%s\n\n### Bug Fixes\n* same ([#4](https://example.com/i)) ([c1](https://example.com/c))\n%s\n' "$PARAGRAPH" "$MARKER"; printf x)
  want=${want%x}
  got=$(cat "$WORK/out"; printf x)
  got=${got%x}
  if [[ "$got" != "$want" ]]; then
    printf 'FAIL: assemble mismatch\n' >&2
    diff -u <(printf '%s' "$want") <(printf '%s' "$got") >&2 || true
    exit 1
  fi

  if ! body_has_marker "hello ${MARKER}"; then
    printf 'FAIL: marker not detected\n' >&2
    exit 1
  fi
  if body_has_marker 'no marker here'; then
    printf 'FAIL: marker false positive\n' >&2
    exit 1
  fi

  python3 - "$WORK" <<'PY'
import json
import pathlib
import sys

fx = pathlib.Path(sys.argv[1])
a, b = "a" * 64, "b" * 64


def asset(name, digest, n):
    return {
        "name": name,
        "digest": digest,
        "apiUrl": "https://api.github.com/repos/o/r/releases/assets/%d" % n,
        "url": "https://github.com/o/r/releases/download/v0.9.5/" + name,
    }


assets = [
    asset("coco-voice.dmg", "sha256:" + a, 111),
    asset("latest.json", "sha256:" + b, 222),
    asset("SHA256SUMS", None, 333),
]
(fx / "assets.json").write_text(json.dumps({"assets": assets}))
null_assets = json.loads(json.dumps(assets))
null_assets[0]["digest"] = None
(fx / "assets-null.json").write_text(json.dumps({"assets": null_assets}))
bad_assets = json.loads(json.dumps(assets))
bad_assets[0]["digest"] = "sha256:nope"
(fx / "assets-bad.json").write_text(json.dumps({"assets": bad_assets}))
(fx / "SHA256SUMS").write_text("%s  coco-voice.dmg\n%s  latest.json\n" % (a, b))
(fx / "SHA256SUMS-bad").write_text("%s  coco-voice.dmg\n%s  latest.json\n" % ("d" * 64, b))
(fx / "SHA256SUMS-missing").write_text("%s  latest.json\n" % b)
(fx / "SHA256SUMS-extra").write_text(
    "%s  coco-voice.dmg\n%s  latest.json\n%s  assets/branding/logo.png\n" % (a, b, "c" * 64)
)
download = "https://github.com/o/r/releases/download/v0.9.5/coco-voice.dmg"
api = "https://api.github.com/repos/o/r/releases/assets/111"
(fx / "latest.json").write_text(json.dumps({
    "version": "0.9.5",
    "platforms": {"darwin-aarch64": {"url": download}, "darwin-x86_64": {"url": api}},
}))
(fx / "latest-version.json").write_text(json.dumps({
    "version": "0.9.4",
    "platforms": {"darwin-aarch64": {"url": download}},
}))
(fx / "latest-unknown.json").write_text(json.dumps({
    "version": "0.9.5",
    "platforms": {
        "darwin-aarch64": {"url": "https://api.github.com/repos/o/r/releases/assets/999"},
    },
}))
(fx / "latest-empty.json").write_text(json.dumps({"version": "0.9.5", "platforms": {}}))
PY

  assert_ok() {
    local status=0 err
    err=$(check_release_complete "$@" 2>&1) || status=$?
    if [[ "$status" -ne 0 || -n "$err" ]]; then
      printf 'FAIL: expected pass (%s): %s\n' "$status" "$err" >&2
      exit 1
    fi
  }
  assert_fail() {
    local needle=$1
    shift
    local status=0 err
    err=$(check_release_complete "$@" 2>&1) || status=$?
    if [[ "$status" -eq 0 || "$err" != *"$needle"* ]]; then
      printf 'FAIL: expected %s: %s\n' "$needle" "$err" >&2
      exit 1
    fi
  }
  assert_ok "$WORK/assets.json" "$WORK/SHA256SUMS" "$WORK/latest.json" 0.9.5
  assert_ok "$WORK/assets.json" "$WORK/SHA256SUMS-extra" "$WORK/latest.json" 0.9.5
  assert_fail "does not match SHA256SUMS" "$WORK/assets.json" "$WORK/SHA256SUMS-bad" "$WORK/latest.json" 0.9.5
  assert_fail "missing from SHA256SUMS" "$WORK/assets.json" "$WORK/SHA256SUMS-missing" "$WORK/latest.json" 0.9.5
  assert_fail "no digest in gh output" "$WORK/assets-null.json" "$WORK/SHA256SUMS" "$WORK/latest.json" 0.9.5
  assert_fail "malformed digest" "$WORK/assets-bad.json" "$WORK/SHA256SUMS" "$WORK/latest.json" 0.9.5
  assert_fail "does not equal" "$WORK/assets.json" "$WORK/SHA256SUMS" "$WORK/latest-version.json" 0.9.5
  assert_fail "does not reference an asset of this release" "$WORK/assets.json" "$WORK/SHA256SUMS" "$WORK/latest-unknown.json" 0.9.5
  assert_fail "platforms is empty" "$WORK/assets.json" "$WORK/SHA256SUMS" "$WORK/latest-empty.json" 0.9.5

  # Release-channel & already-published self-tests.
  local ch flags rc=0
  ch=$(read_release_channel "$WORK/missing-channel.txt")
  if [[ -n "$ch" ]]; then
    printf 'FAIL: missing channel file -> %s\n' "$ch" >&2
    exit 1
  fi
  printf '# comment only\n\n' >"$WORK/empty-channel.txt"
  ch=$(read_release_channel "$WORK/empty-channel.txt")
  if [[ -n "$ch" ]]; then
    printf 'FAIL: comment-only channel file -> %s\n' "$ch" >&2
    exit 1
  fi
  printf '# hold line\npre-release\n' >"$WORK/pre-channel.txt"
  ch=$(read_release_channel "$WORK/pre-channel.txt")
  if [[ "$ch" != "pre-release" ]]; then
    printf 'FAIL: pre-release channel -> %s\n' "$ch" >&2
    exit 1
  fi
  printf 'beta\n' >"$WORK/bad-channel.txt"
  if read_release_channel "$WORK/bad-channel.txt" >/dev/null 2>&1; then
    printf 'FAIL: accepted invalid channel beta\n' >&2
    exit 1
  fi
  flags=$(resolve_publish_flags v0.28.1 0 pre-release | tr '\n' ' ')
  if [[ "$flags" != '--draft=false --prerelease --latest=false ' ]]; then
    printf 'FAIL: push pre-release flags -> %s\n' "$flags" >&2
    exit 1
  fi
  flags=$(resolve_publish_flags v0.28.1 1 pre-release | tr '\n' ' ')
  if [[ "$flags" != '--draft=false --prerelease --latest=false ' ]]; then
    printf 'FAIL: dispatch pre-release flags -> %s\n' "$flags" >&2
    exit 1
  fi
  flags=$(resolve_publish_flags v0.28.1 0 '' | tr '\n' ' ')
  if [[ "$flags" != '--draft=false --latest ' ]]; then
    printf 'FAIL: push default flags -> %s\n' "$flags" >&2
    exit 1
  fi
  check_draft_or_skip v0.28.1 '{"isDraft":false}' 0 >/dev/null 2>&1 || rc=$?
  if [[ "$rc" -ne 2 ]]; then
    printf 'FAIL: push published expected skip rc=2, got %s\n' "$rc" >&2
    exit 1
  fi
  rc=0
  check_draft_or_skip v0.28.1 '{}' 0 >/dev/null 2>&1 || rc=$?
  if [[ "$rc" -ne 1 ]]; then
    printf 'FAIL: missing isDraft expected rc=1, got %s\n' "$rc" >&2
    exit 1
  fi
  if (check_draft_or_skip v0.28.1 '{"isDraft":false}' 1 >/dev/null 2>&1); then
    printf 'FAIL: dispatch published should exit non-zero\n' >&2
    exit 1
  fi

  # Fail-closed checks: resolve_publish_flags must propagate a failing
  # resolve_latest_flag inside command substitution and reject unexpected
  # latest flags, and apply_edit must require exactly one --latest or
  # --latest=false flag.
  local bad_flags="" edit_err="" edit_out="" edit_ran="$WORK/apply-edit-ran"
  # Passing an empty channel ('') exercises the default push path, which calls
  # resolve_latest_flag before emitting publish flags.
  rc=0
  bad_flags=$(
    resolve_latest_flag() { return 1; }
    resolve_publish_flags v0.28.1 0 '' 2>/dev/null
  ) || rc=$?
  if [[ "$rc" -eq 0 || -n "$bad_flags" ]]; then
    printf 'FAIL: resolve_publish_flags swallowed failing resolve_latest_flag (rc=%s out=%q)\n' "$rc" "$bad_flags" >&2
    exit 1
  fi
  rc=0
  bad_flags=$(
    resolve_latest_flag() { printf '%s\n' --latest; return 1; }
    resolve_publish_flags v0.28.1 0 '' 2>/dev/null
  ) || rc=$?
  if [[ "$rc" -eq 0 || -n "$bad_flags" ]]; then
    printf 'FAIL: resolve_publish_flags ignored non-zero resolve_latest_flag (rc=%s out=%q)\n' "$rc" "$bad_flags" >&2
    exit 1
  fi
  rc=0
  bad_flags=$(
    resolve_latest_flag() { printf '%s\n' '--latest=true'; return 0; }
    resolve_publish_flags v0.28.1 0 '' 2>/dev/null
  ) || rc=$?
  if [[ "$rc" -eq 0 || -n "$bad_flags" ]]; then
    printf 'FAIL: resolve_publish_flags accepted unexpected --latest=true (rc=%s out=%q)\n' "$rc" "$bad_flags" >&2
    exit 1
  fi
  rc=0
  edit_err=$(
    DRY=0
    gh() {
      printf '{"isDraft":true}\n'
      printf 'unexpected gh call: %s\n' "$*" >"$edit_ran"
    }
    apply_edit v0.28.1 '' 0 --draft=false 2>&1
  ) || rc=$?
  if [[ "$rc" -eq 0 || -e "$edit_ran" || "$edit_err" != *'needs exactly one --latest or --latest=false flag'* ]]; then
    printf 'FAIL: apply_edit ran without a latest flag (rc=%s err=%s)\n' "$rc" "$edit_err" >&2
    exit 1
  fi
  rc=0
  edit_err=$(
    DRY=1
    apply_edit v0.28.1 '' 0 --draft=false 2>&1
  ) || rc=$?
  if [[ "$rc" -eq 0 || "$edit_err" != *'needs exactly one --latest or --latest=false flag'* ]]; then
    printf 'FAIL: apply_edit dry-run accepted missing latest flag (rc=%s err=%s)\n' "$rc" "$edit_err" >&2
    exit 1
  fi
  rc=0
  edit_err=$(
    DRY=1
    apply_edit v0.28.1 '' 0 2>&1
  ) || rc=$?
  if [[ "$rc" -eq 0 || "$edit_err" != *'needs exactly one --latest or --latest=false flag'* ]]; then
    printf 'FAIL: apply_edit accepted empty flags (rc=%s err=%s)\n' "$rc" "$edit_err" >&2
    exit 1
  fi
  rc=0
  edit_out=$(
    DRY=1
    apply_edit v0.28.1 '' 0 --draft=false --latest 2>&1
  ) || rc=$?
  if [[ "$rc" -ne 0 || "$edit_out" != 'gh release edit v0.28.1 --draft=false --latest' ]]; then
    printf 'FAIL: apply_edit rejected valid single --latest flag (rc=%s out=%s)\n' "$rc" "$edit_out" >&2
    exit 1
  fi

  printf 'release-finalize self-test: ok\n'
}

main() {
  local TAG=""
  local VERIFY=0
  local DRY=0
  local SELF=0
  local VERSION=""
  local notes_file=""
  local channel=""
  local raw_flags=""
  local flag=""
  local publish_flags=()
  ALREADY_PUBLISHED=0
  BODY=""

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --tag)
        if [[ $# -lt 2 || -z "${2:-}" ]]; then
          usage >&2
          exit 1
        fi
        TAG=$2
        shift 2
        ;;
      --verify-release-commit)
        VERIFY=1
        shift
        ;;
      --dry-run)
        DRY=1
        shift
        ;;
      --self-test)
        SELF=1
        shift
        ;;
      -h | --help)
        usage
        exit 0
        ;;
      *)
        printf 'unknown argument: %s\n' "$1" >&2
        usage >&2
        exit 1
        ;;
    esac
  done

  WORK=$(mktemp -d)

  if [[ "$SELF" -eq 1 ]]; then
    self_test
    exit 0
  fi
  if [[ -z "$TAG" ]]; then
    usage >&2
    exit 1
  fi
  if ! tag_ok "$TAG"; then
    printf 'refusing tag %s: expected vX.Y.Z\n' "$TAG" >&2
    exit 1
  fi
  VERSION=$(version_of "$TAG")
  channel=$(read_release_channel)

  if [[ "$VERIFY" -eq 1 ]]; then
    load_verified_body "$TAG" "$VERSION"
  else
    load_body "$TAG"
  fi
  if [[ "$ALREADY_PUBLISHED" -eq 1 ]]; then
    return 0
  fi

  warn_notes "$VERSION"
  raw_flags=$(resolve_publish_flags "$TAG" "$VERIFY" "$channel")
  while IFS= read -r flag; do
    if [[ -n "$flag" ]]; then
      publish_flags+=("$flag")
    fi
  done <<<"$raw_flags"

  if body_has_marker "$BODY"; then
    apply_edit "$TAG" "" "$VERIFY" "${publish_flags[@]}"
    return 0
  fi

  notes_file="${WORK}/notes.md"
  assemble_body "$VERSION" "$BODY" >"$notes_file"
  apply_edit "$TAG" "$notes_file" "$VERIFY" "${publish_flags[@]}"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
