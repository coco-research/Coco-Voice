//! Headless on-device cleanup eval (`--cleanup-eval`).
//!
//! Scoring is pure and tested without a model. On macOS each take is cleaned
//! once through [`crate::local_llm::generate_text`] with the system prompt and
//! user message the app builds for a fresh cleanup ([`cleanup_messages`]).
//! Other platforms print a message and exit 1. The process exits before Tauri
//! builds a window or a tray.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Deserialize;
use unicode_segmentation::UnicodeSegmentation;

/// Generation budget per take. Keep it equal to the app's local cleanup budget
/// (512) and share one constant once the app is wired to `local_llm`.
#[cfg(target_os = "macos")]
const EVAL_MAX_TOKENS: i32 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
enum EvalKind {
    Retract,
    Keep,
}

impl EvalKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Retract => "retract",
            Self::Keep => "keep",
        }
    }
}

impl TryFrom<String> for EvalKind {
    type Error = String;

    fn try_from(kind: String) -> Result<Self, String> {
        [Self::Retract, Self::Keep]
            .into_iter()
            .find(|candidate| candidate.as_str() == kind)
            .ok_or_else(|| format!("kind must be \"retract\" or \"keep\", got {kind:?}"))
    }
}

#[derive(Debug, Deserialize)]
struct EvalItem {
    id: String,
    kind: EvalKind,
    input: String,
    #[serde(default)]
    keep: Vec<String>,
    #[serde(default, rename = "drop")]
    drop_terms: Vec<String>,
}

#[derive(Debug)]
struct TakeScore {
    meaning_ok: bool,
    retraction_ok: bool,
    reason: String,
}

struct ReportRow {
    id: String,
    kind: EvalKind,
    has_drop_terms: bool,
    output: String,
    score: TakeScore,
}

struct Summary {
    takes: usize,
    meaning_passed: usize,
    retracts: usize,
    retraction_passed: usize,
}

impl Summary {
    fn meaning_ok(&self) -> bool {
        self.meaning_passed == self.takes
    }

    fn retraction_ok(&self) -> bool {
        self.retraction_passed >= retraction_bar(self.retracts)
    }

    fn passed(&self) -> bool {
        self.meaning_ok() && self.retraction_ok()
    }
}

/// `true` when any `|`-separated alternative is a case-insensitive substring.
///
/// A blank alternative does not match. An entry with no `|` must appear whole.
fn alternative_present(entry: &str, output: &str) -> bool {
    let hay = strip_invisible(output).to_lowercase();
    strip_invisible(entry).split('|').any(|alt| {
        let alt = alt.trim().to_lowercase();
        !alt.is_empty() && hay.contains(&alt)
    })
}

/// `true` when the drop phrase is a case-insensitive substring.
///
/// Drop phrases are literals. A `|` inside one is not an alternative split.
fn drop_present(term: &str, output: &str) -> bool {
    let needle = strip_invisible(term).trim().to_lowercase();
    !needle.is_empty() && strip_invisible(output).to_lowercase().contains(&needle)
}

/// Score one cleaned take.
///
/// `Err` is a model refusal. Empty, refusal, and over-long output (more than
/// twice the input, in characters) fail both checks for this take even when the
/// substrings would have passed.
fn score_take(item: &EvalItem, generated: Result<&str, &str>) -> TakeScore {
    let hard_fail = |reason: String| TakeScore {
        meaning_ok: false,
        retraction_ok: false,
        reason,
    };
    let output = match generated {
        Ok(output) => output,
        Err(err) => return hard_fail(format!("refusal: {err}")),
    };
    if output.trim().is_empty() {
        return hard_fail("empty output".to_string());
    }
    if output.chars().count() > item.input.chars().count().saturating_mul(2) {
        return hard_fail("output longer than 2x input".to_string());
    }

    let missing: Vec<&str> = item
        .keep
        .iter()
        .map(String::as_str)
        .filter(|entry| !alternative_present(entry, output))
        .collect();
    let present: Vec<&str> = item
        .drop_terms
        .iter()
        .map(String::as_str)
        .filter(|term| drop_present(term, output))
        .collect();
    let mut reasons = Vec::new();
    if !missing.is_empty() {
        reasons.push(format!("missing keep: {}", missing.join("; ")));
    }
    if !present.is_empty() {
        reasons.push(format!("drop still present: {}", present.join("; ")));
    }
    if item.kind == EvalKind::Retract && item.drop_terms.is_empty() {
        reasons.push("no drop terms".to_string());
    }
    TakeScore {
        meaning_ok: missing.is_empty(),
        retraction_ok: present.is_empty(),
        reason: reasons.join("; "),
    }
}

/// Minimum retract takes that must clear the drop list: `ceil(0.8 * n)`.
///
/// 22 retracts require 18. 0 retracts require 0.
fn retraction_bar(retract_count: usize) -> usize {
    (retract_count * 4).div_ceil(5)
}

fn summarize(rows: &[ReportRow]) -> Summary {
    let retracts = || {
        rows.iter()
            .filter(|row| row.kind == EvalKind::Retract && row.has_drop_terms)
    };
    Summary {
        takes: rows.len(),
        meaning_passed: rows.iter().filter(|row| row.score.meaning_ok).count(),
        retracts: retracts().count(),
        retraction_passed: retracts().filter(|row| row.score.retraction_ok).count(),
    }
}

/// Apply the dictation cleanup pipeline to a raw model reply so the eval scores
/// the exact text the app pastes (`actions::apply_post_process_cleanup_core_with_policy`).
/// Model refusals (`Err`) stay errors so they still fail the take.
fn eval_pasted_output(
    input: &str,
    generated: Result<&str, &str>,
    keep_every_word: bool,
) -> Result<String, String> {
    let raw = generated.map_err(str::to_string)?;
    let cleaned = raw.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "");
    let (pasted, _) = crate::actions::apply_post_process_cleanup_core_with_policy(
        input,
        true,
        keep_every_word,
        |_| Some(cleaned),
    );
    Ok(pasted)
}

/// Score the text the app would paste. Invisible characters are stripped first,
/// the same set `actions::strip_invisible_chars` removes.
fn judge(item: &EvalItem, generated: Result<&str, &str>) -> ReportRow {
    let output = generated
        .map(|raw| raw.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], ""))
        .unwrap_or_default();
    ReportRow {
        id: item.id.clone(),
        kind: item.kind,
        has_drop_terms: !item.drop_terms.is_empty(),
        score: score_take(item, generated.map(|_| output.as_str())),
        output,
    }
}

/// Parse a JSONL eval set. A row is rejected in this order: bad JSON or kind,
/// duplicate id, empty keep list (keep takes). Retract rows with an empty or
/// omitted drop list are allowed and scored on meaning only.
fn parse_eval_set(text: &str) -> Result<Vec<EvalItem>, String> {
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let item: EvalItem =
            serde_json::from_str(line).map_err(|err| format!("line {line_no}: {err}"))?;
        if !seen.insert(item.id.clone()) {
            return Err(format!("line {line_no}: duplicate id {:?}", item.id));
        }
        if item.kind == EvalKind::Keep && item.keep.is_empty() {
            let id = &item.id;
            return Err(format!("line {line_no}: keep list is empty for id {id:?}"));
        }
        items.push(item);
    }
    Ok(items)
}

fn md_cell(value: &str) -> String {
    value.replace(['\n', '\r', '\t'], " ").replace('|', "\\|")
}

fn verdict(ok: bool) -> &'static str {
    if ok {
        "PASS"
    } else {
        "FAIL"
    }
}

fn render_report(prompt_id: &str, model: &str, rows: &[ReportRow], summary: &Summary) -> String {
    let yes_no = |ok: bool| if ok { "yes" } else { "no" };
    let mut out = format!(
        "# Cleanup eval\n\nPrompt `{prompt_id}`. Model `{model}`.\n\n\
         | id | kind | meaning ok | retraction ok | output | reason |\n\
         | --- | --- | --- | --- | --- | --- |\n"
    );
    for row in rows {
        out += &format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            md_cell(&row.id),
            row.kind.as_str(),
            yes_no(row.score.meaning_ok),
            yes_no(row.score.retraction_ok),
            md_cell(&row.output),
            md_cell(&row.score.reason),
        );
    }
    out += &format!(
        "\n## Totals\n\n\
         - Meaning kept: {}/{} {} (bar: all takes)\n\
         - Retraction removed: {}/{} {} (bar: at least {} of {})\n\n\
         **{}**\n",
        summary.meaning_passed,
        summary.takes,
        verdict(summary.meaning_ok()),
        summary.retraction_passed,
        summary.retracts,
        verdict(summary.retraction_ok()),
        retraction_bar(summary.retracts),
        summary.retracts,
        verdict(summary.passed()),
    );
    out
}

/// The prompt `--cleanup-eval` scores, and the name printed in the report.
/// Omitting `--eval-prompt` scores the on-device prompt the app ships.
fn eval_prompt_choice(requested: Option<&str>) -> Result<(String, String), String> {
    match requested.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => Ok((id.to_string(), prompt_template(id)?)),
        None => Ok((
            "local default".to_string(),
            crate::settings::LOCAL_LLM_CLEANUP_PROMPT.to_string(),
        )),
    }
}

fn prompt_template(id: &str) -> Result<String, String> {
    let prompts = crate::settings::get_default_settings().post_process_prompts;
    let ids: Vec<&str> = prompts.iter().map(|prompt| prompt.id.as_str()).collect();
    prompts
        .iter()
        .find(|prompt| prompt.id == id)
        .map(|prompt| prompt.prompt.clone())
        .ok_or_else(|| {
            format!(
                "unknown eval prompt '{id}'. Built-in ids: {}",
                ids.join(", ")
            )
        })
}

/// The `(system prompt, user content)` pair for a fresh cleanup: the template
/// with `${output}` removed, the take as the user message. Mirrors
/// `actions::build_post_process_messages` with no prior output.
fn cleanup_messages(template: &str, input: &str) -> (String, String) {
    (
        template.replace("${output}", "").trim().to_string(),
        input.to_string(),
    )
}

/// Run the eval on `set_path`. Exit code: 0 when both bars pass, 1 otherwise.
pub(crate) fn run_eval(set_path: &Path, args: &crate::cli::CliArgs) -> i32 {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (set_path, args);
        eprintln!("error: --cleanup-eval is only available on macOS");
        1
    }
    #[cfg(target_os = "macos")]
    match run_eval_macos(set_path, args) {
        Ok(passed) => i32::from(!passed),
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

#[derive(Debug, Deserialize)]
struct PolishItem {
    id: String,
    spoken: String,
    expected: String,
}
#[derive(Debug, Deserialize)]
struct LongItem {
    id: String,
    spoken: String,
    expected_paragraphs: usize,
}
#[derive(Debug, Deserialize)]
struct NamesItem {
    id: String,
    spoken: String,
    names: Vec<String>,
}
#[derive(Debug)]
enum EvalEntry {
    Backtrack(EvalItem),
    Polish(PolishItem),
    Long(LongItem),
    Names(NamesItem),
}
impl EvalEntry {
    fn id(&self) -> &str {
        match self {
            Self::Backtrack(i) => &i.id,
            Self::Polish(i) => &i.id,
            Self::Long(i) => &i.id,
            Self::Names(i) => &i.id,
        }
    }
    fn input(&self) -> &str {
        match self {
            Self::Backtrack(i) => &i.input,
            Self::Polish(i) => &i.spoken,
            Self::Long(i) => &i.spoken,
            Self::Names(i) => &i.spoken,
        }
    }
    fn max_tokens(&self) -> i32 {
        match self {
            Self::Long(i) => 512_i32.max((i.spoken.chars().count() / 2) as i32).min(4096),
            _ => 512,
        }
    }
}
fn strip_invisible(text: &str) -> String {
    text.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "")
}
fn norm_polish(s: &str) -> String {
    let mut out = Vec::new();
    for line in strip_invisible(s).replace("\r\n", "\n").lines() {
        let c = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !c.is_empty() || out.last().is_some_and(|p: &String| !p.is_empty()) {
            out.push(c);
        }
    }
    out.join("\n").trim().to_string()
}
fn is_word_or_mark(c: char) -> bool {
    static MARK_RE: OnceLock<Regex> = OnceLock::new();
    if c.is_alphanumeric() {
        return true;
    }
    let re = MARK_RE.get_or_init(|| Regex::new(r"^\p{M}$").expect("valid mark regex"));
    let mut buf = [0u8; 4];
    re.is_match(c.encode_utf8(&mut buf))
}
fn contains_exact_name(haystack: &str, name: &str) -> bool {
    let clean_hay = strip_invisible(haystack);
    let clean_name = strip_invisible(name);
    let clean_name = clean_name.trim();
    if clean_name.is_empty() {
        return false;
    }
    let boundaries: HashSet<usize> = clean_hay
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain(std::iter::once(clean_hay.len()))
        .collect();
    clean_hay.grapheme_indices(true).any(|(pos, _)| {
        let Some(rest) = clean_hay.get(pos..) else {
            return false;
        };
        if !rest.starts_with(clean_name) {
            return false;
        }
        let end = pos + clean_name.len();
        if !boundaries.contains(&end) {
            return false;
        }
        let before_ok = clean_hay[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_or_mark(c));
        let after_ok = clean_hay[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_or_mark(c));
        before_ok && after_ok
    })
}
fn count_paragraphs(s: &str) -> usize {
    s.replace("\r\n", "\n")
        .split("\n\n")
        .filter(|p| !p.trim().is_empty())
        .count()
}
fn score_entry(entry: &EvalEntry, generated: Result<&str, &str>) -> TakeScore {
    let fail = |r: String| TakeScore {
        meaning_ok: false,
        retraction_ok: true,
        reason: r,
    };
    match entry {
        EvalEntry::Backtrack(item) => score_take(item, generated),
        _ => match generated {
            Err(e) => fail(format!("refusal: {e}")),
            Ok(out) if out.trim().is_empty() => fail("empty output".into()),
            Ok(out) => match entry {
                EvalEntry::Polish(i) if norm_polish(out) == norm_polish(&i.expected) => TakeScore {
                    meaning_ok: true,
                    retraction_ok: true,
                    reason: String::new(),
                },
                EvalEntry::Polish(i) => fail(format!("expected: {}", i.expected)),
                EvalEntry::Long(i) => {
                    let g = count_paragraphs(out);
                    TakeScore {
                        meaning_ok: g == i.expected_paragraphs,
                        retraction_ok: true,
                        reason: if g == i.expected_paragraphs {
                            String::new()
                        } else {
                            format!("paragraphs {g}/{}", i.expected_paragraphs)
                        },
                    }
                }
                EvalEntry::Names(i)
                    if out.chars().count() > i.spoken.chars().count().saturating_mul(2) =>
                {
                    fail("output longer than 2x input".into())
                }
                EvalEntry::Names(i) => {
                    let m: Vec<&str> = i
                        .names
                        .iter()
                        .map(String::as_str)
                        .filter(|n| !contains_exact_name(out, n))
                        .collect();
                    TakeScore {
                        meaning_ok: m.is_empty(),
                        retraction_ok: true,
                        reason: if m.is_empty() {
                            String::new()
                        } else {
                            format!("missing names: {}", m.join(", "))
                        },
                    }
                }
                EvalEntry::Backtrack(_) => unreachable!(),
            },
        },
    }
}
fn parse_eval_entries(text: &str) -> Result<Vec<EvalEntry>, String> {
    let (mut entries, mut seen) = (Vec::new(), std::collections::HashSet::new());
    for (idx, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let ln = idx + 1;
        let val: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("line {ln}: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| format!("line {ln}: expected JSON object"))?;
        let entry = if obj.contains_key("expected_paragraphs") {
            let i: LongItem = serde_json::from_value(val).map_err(|e| format!("line {ln}: {e}"))?;
            if i.expected_paragraphs == 0 {
                return Err(format!("line {ln}: expected_paragraphs must be > 0"));
            }
            EvalEntry::Long(i)
        } else if obj.contains_key("expected") {
            EvalEntry::Polish(serde_json::from_value(val).map_err(|e| format!("line {ln}: {e}"))?)
        } else if obj.contains_key("names") {
            let i: NamesItem =
                serde_json::from_value(val).map_err(|e| format!("line {ln}: {e}"))?;
            if i.names.is_empty() {
                return Err(format!("line {ln}: names list is empty"));
            }
            EvalEntry::Names(i)
        } else {
            let i: EvalItem = serde_json::from_value(val).map_err(|e| format!("line {ln}: {e}"))?;
            if i.kind == EvalKind::Keep && i.keep.is_empty() {
                return Err(format!("line {ln}: keep list is empty for id {:?}", i.id));
            }
            EvalEntry::Backtrack(i)
        };
        if !seen.insert(entry.id().to_string()) {
            return Err(format!("line {ln}: duplicate id {:?}", entry.id()));
        }
        entries.push(entry);
    }
    Ok(entries)
}
fn render_summary_row(
    set_name: &str,
    model: &str,
    score: &str,
    sec_per_sent: f64,
    passed: bool,
) -> String {
    format!(
        "| {} | {} | {} | {:.2} | {} |",
        md_cell(set_name),
        md_cell(model),
        md_cell(score),
        sec_per_sent,
        verdict(passed)
    )
}

#[cfg(target_os = "macos")]
fn run_eval_macos(set_path: &Path, args: &crate::cli::CliArgs) -> Result<bool, String> {
    let (prompt_label, template) = eval_prompt_choice(args.eval_prompt.as_deref())?;
    let (model_label, server_target) = if let Some(raw) = args.eval_server.as_deref() {
        let model_id = args
            .eval_model_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or("--eval-model-id is required with --eval-server")?;
        (
            model_id.to_string(),
            Some((
                crate::local_server::normalize_loopback_v1_url(raw)?,
                model_id.to_string(),
                !args.allow_thinking,
            )),
        )
    } else {
        let model_path = args
            .eval_model
            .as_deref()
            .ok_or("--eval-model or --eval-server is required with --cleanup-eval")?;
        if !model_path.is_file() {
            return Err(format!("eval model not found: {}", model_path.display()));
        }
        (model_path.display().to_string(), None)
    };
    if let Some(dir) = args.eval_out.as_deref().and_then(Path::parent) {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("failed to create directory {}: {err}", dir.display()))?;
    }
    let text = std::fs::read_to_string(set_path)
        .map_err(|err| format!("cannot read {}: {err}", set_path.display()))?;
    let entries =
        parse_eval_entries(&text).map_err(|err| format!("{}: {err}", set_path.display()))?;
    if entries.is_empty() {
        return Err(format!("eval set is empty: {}", set_path.display()));
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to start eval runtime: {err}"))?;
    let started = Instant::now();
    let all_backtrack = entries.iter().all(|e| matches!(e, EvalEntry::Backtrack(_)));
    let mut rows = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        eprintln!(
            "cleanup-eval: {}/{} {}",
            index + 1,
            entries.len(),
            entry.id()
        );
        let pre_text = crate::audio_toolkit::text::rewrite_spoken_self_corrections(entry.input());
        let (system_prompt, user_content) = cleanup_messages(&template, &pre_text);
        let generated = match &server_target {
            Some((base_url, mid, no_think)) => rt
                .block_on(crate::llm_client::send_local_chat_completion(
                    base_url,
                    mid,
                    Some(&system_prompt),
                    &user_content,
                    *no_think,
                    u32::try_from(entry.max_tokens()).ok(),
                    Duration::from_secs(120),
                ))
                .map_err(|err| err.to_string()),
            None => rt
                .block_on(crate::local_llm::generate_text(
                    args.eval_model.as_deref().unwrap(),
                    &system_prompt,
                    &user_content,
                    entry.max_tokens(),
                    None,
                    None,
                ))
                .map_err(|err| err.to_string()),
        };
        let scored_text = match entry {
            EvalEntry::Backtrack(item) => eval_pasted_output(
                &item.input,
                generated.as_deref().map_err(String::as_str),
                prompt_label == "local default",
            ),
            _ => generated.map(|raw| strip_invisible(&raw)),
        };
        let output = scored_text
            .as_deref()
            .map(strip_invisible)
            .unwrap_or_default();
        let score = score_entry(entry, scored_text.as_deref().map_err(String::as_str));
        let (kind, has_drop) = match entry {
            EvalEntry::Backtrack(item) => (item.kind, !item.drop_terms.is_empty()),
            _ => (EvalKind::Keep, false),
        };
        rows.push(ReportRow {
            id: entry.id().to_string(),
            kind,
            has_drop_terms: has_drop,
            output,
            score,
        });
    }
    // `process::exit` runs ggml's static destructors, and ggml-metal asserts if a
    // model is still resident. Nothing between the first take and here returns early.
    if server_target.is_none() {
        crate::local_llm::release_model();
    }
    let elapsed = started.elapsed().as_secs_f64();
    let sec_per_sent = elapsed / rows.len() as f64;
    let summary = summarize(&rows);
    let set_name = set_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("set");
    let score_label = if all_backtrack && summary.retracts > 0 {
        format!(
            "M:{}/{} R:{}/{}",
            summary.meaning_passed, summary.takes, summary.retraction_passed, summary.retracts
        )
    } else {
        format!("{}/{}", summary.meaning_passed, summary.takes)
    };
    let mut report = render_report(&prompt_label, &model_label, &rows, &summary);
    report += &format!(
        "\nLatency: {elapsed:.2} s total ({sec_per_sent:.2} sec/sentence, {} sentences)\n\n| Set | Model | Score | sec/sentence | Status |\n| --- | --- | --- | ---: | --- |\n{}\n",
        rows.len(),
        render_summary_row(set_name, &model_label, &score_label, sec_per_sent, summary.passed())
    );
    eprintln!(
        "cleanup-eval: {} ({score_label}, {sec_per_sent:.2}s/sent)",
        verdict(summary.passed())
    );
    write_report(args.eval_out.as_deref(), &report)?;
    Ok(summary.passed())
}

#[cfg(target_os = "macos")]
fn write_report(path: Option<&Path>, report: &str) -> Result<(), String> {
    let Some(path) = path else {
        print!("{report}");
        return Ok(());
    };
    std::fs::write(path, report).map_err(|err| {
        // The model run already happened. Put the report on stdout so it is not
        // lost, and still fail because the requested file was not written.
        print!("{report}");
        format!("cannot write {}: {err}", path.display())
    })?;
    eprintln!("cleanup-eval: wrote {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_json(id: &str, kind: &str, input: &str, keep: &[&str], drop: &[&str]) -> String {
        serde_json::json!({"id": id, "kind": kind, "input": input, "keep": keep, "drop": drop})
            .to_string()
    }

    fn item(kind: EvalKind, input: &str, keep: &[&str], drop: &[&str]) -> EvalItem {
        serde_json::from_str(&row_json("id", kind.as_str(), input, keep, drop)).unwrap()
    }

    fn scored(kind: EvalKind, meaning_ok: bool, retraction_ok: bool) -> ReportRow {
        ReportRow {
            id: String::new(),
            kind,
            has_drop_terms: kind == EvalKind::Retract,
            output: String::new(),
            score: TakeScore {
                meaning_ok,
                retraction_ok,
                reason: String::new(),
            },
        }
    }

    #[test]
    fn keep_entry_matches_any_alternative() {
        assert!(alternative_present("fifteen|15", "We need 15 chairs"));
        assert!(alternative_present("fifteen|15", "We need Fifteen chairs"));
        assert!(!alternative_present("fifteen|15", "We need four chairs"));
        assert!(alternative_present("Marcus", "send it to marcus"));
        // A blank alternative must not match every string.
        assert!(!alternative_present("|", "anything"));
        assert!(!alternative_present("", "anything"));
    }

    #[test]
    fn matching_is_case_insensitive() {
        let input = "Send it to Priya, no, Marcus.";
        let item = item(EvalKind::Retract, input, &["Marcus"], &["Priya"]);
        let kept = score_take(&item, Ok("Send the report to marcus."));
        assert!(kept.meaning_ok);
        assert!(kept.retraction_ok);
        assert_eq!(kept.reason, "");

        let dropped = score_take(&item, Ok("Send it to PRIYA and marcus."));
        assert!(dropped.meaning_ok);
        assert!(!dropped.retraction_ok);
        assert_eq!(dropped.reason, "drop still present: Priya");

        let both = score_take(&item, Ok("Send it to Priya."));
        assert_eq!(
            both.reason,
            "missing keep: Marcus; drop still present: Priya"
        );
    }

    #[test]
    fn drop_entries_are_literals_not_alternatives() {
        assert!(!drop_present("a|b", "a and b"));
        assert!(drop_present("a|b", "keep a|b here"));
        // A blank phrase never matches.
        assert!(!drop_present("  ", "anything"));
        // Any one drop phrase still present fails the take.
        let item = item(EvalKind::Retract, "priya left now", &[], &["Priya", "12"]);
        assert!(!score_take(&item, Ok("priya left")).retraction_ok);
        assert!(score_take(&item, Ok("marcus left")).retraction_ok);
    }

    #[test]
    fn empty_refusal_and_overlong_output_fail_both_checks() {
        let item = item(EvalKind::Retract, "ab", &["ab"], &["zz"]);
        for output in ["", "   ", "\n"] {
            let score = score_take(&item, Ok(output));
            assert!(!score.meaning_ok && !score.retraction_ok);
            assert_eq!(score.reason, "empty output");
        }

        let refused = score_take(&item, Err("no eos"));
        assert!(!refused.meaning_ok && !refused.retraction_ok);
        assert_eq!(refused.reason, "refusal: no eos");

        // Exactly twice the input is scored on its text. One more char fails
        // both checks even though "ab" is present and "zz" is not.
        let exact = score_take(&item, Ok("abcd"));
        assert!(exact.meaning_ok && exact.retraction_ok, "{exact:?}");
        let over = score_take(&item, Ok("abcde"));
        assert!(!over.meaning_ok && !over.retraction_ok);
        assert_eq!(over.reason, "output longer than 2x input");
    }

    #[test]
    fn overlong_uses_char_length_not_bytes() {
        // 4 chars, 8 bytes. 9 ASCII chars is over 2× chars (8) and under 2× bytes (16).
        let item = item(EvalKind::Keep, "éééé", &[], &[]);
        let nine = "123456789";
        assert!(nine.len() < "éééé".len() * 2);
        assert!(nine.chars().count() > "éééé".chars().count() * 2);
        let score = score_take(&item, Ok(nine));
        assert_eq!(score.reason, "output longer than 2x input");
        assert!(!score.meaning_ok && !score.retraction_ok);
    }

    #[test]
    fn retraction_bar_is_ceil_of_four_fifths() {
        // Independent of the formula: the smallest bar k with 5k >= 4n.
        for n in 0..=40 {
            let smallest = (0..).find(|k| k * 5 >= n * 4).unwrap();
            assert_eq!(retraction_bar(n), smallest, "n={n}");
        }
        assert_eq!(retraction_bar(22), 18);
        assert_eq!(retraction_bar(0), 0);
        assert_eq!(retraction_bar(1), 1); // trunc(0.8) would be 0
        assert_eq!(retraction_bar(4), 4); // round-to-nearest(3.2) would be 3
        assert_eq!(retraction_bar(5), 4);
    }

    #[test]
    fn retraction_bar_passes_at_eighteen_of_twenty_two_and_fails_at_seventeen() {
        let mut rows = Vec::new();
        for i in 0..22 {
            rows.push(scored(EvalKind::Retract, true, i < 18));
        }
        let high = summarize(&rows);
        assert_eq!(high.retraction_passed, 18);
        assert!(high.retraction_ok());
        assert!(high.passed());

        rows[0].score.retraction_ok = false;
        let low = summarize(&rows);
        assert_eq!(low.retraction_passed, 17);
        assert!(!low.retraction_ok());
        assert!(!low.passed());
    }

    #[test]
    fn meaning_bar_requires_every_take_and_keep_rows_skip_the_retraction_bar() {
        let mut rows: Vec<ReportRow> = (0..5)
            .map(|_| scored(EvalKind::Retract, true, true))
            .chain((0..10).map(|_| scored(EvalKind::Keep, true, false)))
            .collect();
        let summary = summarize(&rows);
        assert_eq!(summary.retracts, 5);
        assert_eq!(summary.retraction_passed, 5);
        assert!(summary.retraction_ok());
        assert!(summary.passed());

        rows.push(scored(EvalKind::Keep, false, true));
        let missed = summarize(&rows);
        assert!(!missed.meaning_ok());
        assert!(missed.retraction_ok());
        assert_eq!(missed.retraction_passed, 5); // the keep row's flag is not counted
        assert!(!missed.passed());
    }

    #[test]
    fn invisible_chars_are_stripped_before_scoring() {
        let item = item(EvalKind::Keep, "hello", &["hello"], &[]);
        let row = judge(&item, Ok("h\u{200B}e\u{200C}l\u{200D}l\u{FEFF}o"));
        assert_eq!(row.output, "hello");
        assert!(row.score.meaning_ok);
        assert!(row.score.reason.is_empty());
    }

    #[test]
    fn parses_jsonl_kinds_and_keep_alternatives() {
        let text = concat!(
            "{\"id\":\"r01\",\"kind\":\"retract\",\"input\":\"hi\",\"keep\":[\"fifteen|15\"],\"drop\":[\"Priya\"]}\n",
            "\n",
            "{\"id\":\"k01\",\"kind\":\"keep\",\"input\":\"hello\",\"keep\":[\"hello\"],\"drop\":[]}\n",
            // A retract take needs no keep list.
            "{\"id\":\"r02\",\"kind\":\"retract\",\"input\":\"hi\",\"drop\":[\"x\"]}\n",
        );
        let items = parse_eval_set(text).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].kind, EvalKind::Retract);
        assert_eq!(items[0].keep, vec!["fifteen|15"]);
        assert_eq!(items[0].drop_terms, vec!["Priya"]);
        assert_eq!(items[1].kind, EvalKind::Keep);
        assert_eq!(items[1].id, "k01");
        assert!(items[2].keep.is_empty());
    }

    #[test]
    fn rejects_unknown_kind() {
        // The keep list is empty too: kind is checked before it.
        let err = parse_eval_set(&row_json("x", "nope", "hello", &[], &[])).unwrap_err();
        assert!(err.starts_with("line 1: "), "{err}");
        assert!(err.contains("kind"), "{err}");
        assert!(err.contains("\"nope\""), "{err}");
    }

    #[test]
    fn report_has_the_table_totals_and_verdict() {
        let mut row = scored(EvalKind::Retract, false, false);
        row.id = "r01".to_string();
        row.output = "line\nwith | pipe".to_string();
        row.score.reason = "empty output".to_string();
        let rows = vec![row];
        let summary = summarize(&rows);
        let report = render_report("default_improve_transcriptions", "m.gguf", &rows, &summary);
        assert!(report.contains("Prompt `default_improve_transcriptions`"));
        assert!(report.contains("| id | kind | meaning ok | retraction ok | output | reason |"));
        let row_line = report.lines().find(|line| line.contains("r01")).unwrap();
        assert!(row_line.contains("line with"));
        assert!(row_line.contains("\\|"));
        assert!(!row_line.contains('\n'));
        assert!(report.contains("Meaning kept: 0/1 FAIL"));
        assert!(report.contains("at least 1 of 1"));
        assert!(report.contains("**FAIL**"));
        assert!(!report.contains("**PASS**"));
    }

    #[test]
    fn omitted_eval_prompt_scores_the_on_device_prompt() {
        let (label, template) = eval_prompt_choice(None).unwrap();
        assert_eq!(label, "local default");
        assert_eq!(template, crate::settings::LOCAL_LLM_CLEANUP_PROMPT);
        let (system, user) = cleanup_messages(&template, "Send it to Marcus.");
        assert_eq!(user, "Send it to Marcus.");
        assert!(!system.contains("${output}"));
        assert!(system.contains("<transcript>"));
        assert!(system.contains("Output only the corrected text"));

        let report = render_report(
            &label,
            "m.gguf",
            &[],
            &Summary {
                takes: 0,
                meaning_passed: 0,
                retracts: 0,
                retraction_passed: 0,
            },
        );
        assert!(report.contains("Prompt `local default`"));

        let (stock_label, stock) = eval_prompt_choice(Some("coco_formatted")).unwrap();
        assert_eq!(stock_label, "coco_formatted");
        assert!(stock.contains("Return only the formatted text"));
        let (blank_label, blank) = eval_prompt_choice(Some("  ")).unwrap();
        assert_eq!(blank_label, "local default");
        assert_eq!(blank, crate::settings::LOCAL_LLM_CLEANUP_PROMPT);

        let err = eval_prompt_choice(Some("nope")).unwrap_err();
        assert!(
            err.contains("'nope'") && err.contains("default_improve_transcriptions"),
            "{err}"
        );
    }

    #[test]
    fn bundled_eval_sets_parse() {
        let sets = [
            (
                "backtrack-30.jsonl",
                include_str!("../../docs/eval/backtrack-30.jsonl"),
                30,
            ),
            (
                "backtrack-holdout-20.jsonl",
                include_str!("../../docs/eval/backtrack-holdout-20.jsonl"),
                20,
            ),
            (
                "backtrack-fresh-20.jsonl",
                include_str!("../../docs/eval/backtrack-fresh-20.jsonl"),
                20,
            ),
        ];
        for (name, text, count) in sets {
            let items = parse_eval_set(text).unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(items.len(), count, "{name}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn eval_generation_budget_stays_at_the_apps_512() {
        // Pins the number until the eval and the app share one constant.
        assert_eq!(EVAL_MAX_TOKENS, 512);
    }

    #[test]
    fn missing_keep_records_the_entry_including_alternatives() {
        let input = "We need fifteen chairs.";
        let item = item(EvalKind::Keep, input, &["fifteen|15", "chairs"], &[]);
        let score = score_take(&item, Ok("We need seats."));
        assert!(!score.meaning_ok);
        assert!(score.retraction_ok);
        assert_eq!(score.reason, "missing keep: fifteen|15; chairs");
    }

    #[test]
    fn rejects_duplicate_id() {
        let text = format!(
            "{}\n{}\n",
            row_json("k01", "keep", "hello", &["hello"], &[]),
            row_json("k01", "keep", "world", &["world"], &[])
        );
        let err = parse_eval_set(&text).unwrap_err();
        assert!(err.contains("duplicate id"), "{err}");
        assert!(err.contains("\"k01\""), "{err}");
    }

    #[test]
    fn rejects_empty_keep_list() {
        let err = parse_eval_set(&row_json("k01", "keep", "hello", &[], &[])).unwrap_err();
        assert!(err.contains("keep list is empty"), "{err}");
        assert!(err.contains("\"k01\""), "{err}");
    }

    #[test]
    fn retract_row_with_no_drop_terms_scores_meaning_only() {
        let two_rows = format!(
            "{}\n{}\n",
            row_json("r01", "retract", "hello world", &["hello"], &[]),
            "{\"id\":\"r02\",\"kind\":\"retract\",\"input\":\"goodbye world\",\"keep\":[\"goodbye\"]}"
        );
        let items = parse_eval_set(&two_rows).expect("retract rows with empty/omitted drop parse");
        assert_eq!(items.len(), 2);
        assert!(items[0].drop_terms.is_empty());
        assert!(items[1].drop_terms.is_empty());

        let r01_row = judge(&items[0], Ok("hello world"));
        let r02_row = judge(&items[1], Ok("goodbye world"));
        assert!(r01_row.score.meaning_ok);
        assert!(r02_row.score.meaning_ok);
        assert_eq!(r01_row.score.reason, "no drop terms");
        assert_eq!(r02_row.score.reason, "no drop terms");

        // Summary leaves both empty-drop retract rows out of the retraction bar.
        let only_no_drop = summarize(&[r01_row, r02_row]);
        assert_eq!(only_no_drop.takes, 2);
        assert_eq!(only_no_drop.meaning_passed, 2);
        assert_eq!(only_no_drop.retracts, 0);
        assert_eq!(only_no_drop.retraction_passed, 0);
        assert!(only_no_drop.passed());

        // With a normal retract item that has drop terms, only the drop-bearing one counts.
        let normal = item(
            EvalKind::Retract,
            "Send to Priya, no, Devon.",
            &["Devon"],
            &["Priya"],
        );
        let rows = vec![
            judge(&items[0], Ok("hello world")),
            judge(&items[1], Ok("goodbye world")),
            judge(&normal, Ok("Send to Devon.")),
        ];
        let summary = summarize(&rows);
        assert_eq!(summary.takes, 3);
        assert_eq!(summary.meaning_passed, 3);
        assert_eq!(summary.retracts, 1);
        assert_eq!(summary.retraction_passed, 1);
        let report = render_report("local default", "stub", &rows, &summary);
        assert!(report.contains("| no drop terms |"), "{report}");
        assert!(report.contains("of 1)"), "{report}");
    }

    #[test]
    fn eval_pasted_output_applies_cleanup_core_guard_and_preserves_refusals() {
        let keep_take = item(
            EvalKind::Keep,
            "I'll send it to you. No wait, tomorrow.",
            &["you", "no wait", "tomorrow"],
            &[],
        );
        let pasted =
            eval_pasted_output(&keep_take.input, Ok("I'll send it to you tomorrow."), false)
                .expect("guard falls back to rules text");
        assert_eq!(pasted, "I'll send it to you. No wait, tomorrow.");
        let row = judge(&keep_take, Ok(&pasted));
        assert!(row.score.meaning_ok, "reason={}", row.score.reason);

        let retract = item(
            EvalKind::Retract,
            "Send it to Priya, scratch that, Devon.",
            &["Devon"],
            &["Priya"],
        );
        let pre = crate::audio_toolkit::text::rewrite_spoken_self_corrections(&retract.input);
        assert_eq!(pre, "Send it to Devon.");
        let retract_pasted = eval_pasted_output(&retract.input, Ok(&pre), false).unwrap();
        let retract_row = judge(&retract, Ok(&retract_pasted));
        assert!(retract_row.score.meaning_ok && retract_row.score.retraction_ok);

        let refused = eval_pasted_output(&keep_take.input, Err("model unavailable"), false);
        assert!(refused.is_err());
        let refused_row = judge(&keep_take, refused.as_deref().map_err(String::as_str));
        assert!(!refused_row.score.meaning_ok && !refused_row.score.retraction_ok);
    }

    #[test]
    fn f1b_t8b_eval_order_local_default_keeps_every_word_on_r21() {
        let (prompt_label, _) = eval_prompt_choice(None).expect("local default resolves");
        assert_eq!(prompt_label, "local default");
        let keep_every_word = prompt_label == "local default";
        assert!(keep_every_word);

        let (other_label, _) = eval_prompt_choice(Some("default_improve_transcriptions"))
            .expect("named prompt resolves");
        assert_ne!(other_label, "local default");

        let r21 = "Save the file as final v2, sorry, final v3.";
        let pasted = eval_pasted_output(r21, Ok("final v3"), keep_every_word)
            .expect("eval_pasted_output succeeds");
        assert_eq!(pasted, "Save the file as final v3.");
    }

    #[test]
    fn must_not_change_66_jsonl_parses_all_66_keep_rows_and_passes_identity() {
        let raw = include_str!("../../docs/eval/must-not-change-66.jsonl");
        let items = parse_eval_set(raw).expect("must-not-change-66.jsonl should parse");
        assert_eq!(items.len(), 66);
        for eval_item in &items {
            assert_eq!(eval_item.kind, EvalKind::Keep, "id={}", eval_item.id);
            assert!(eval_item.drop_terms.is_empty(), "id={}", eval_item.id);
            let row = judge(eval_item, Ok(&eval_item.input));
            assert!(
                row.score.meaning_ok && row.score.retraction_ok,
                "id={} input={:?} reason={}",
                eval_item.id,
                eval_item.input,
                row.score.reason
            );
        }
    }

    #[test]
    fn backtrack_fresh_r1f_30_jsonl_parses_all_30_rows() {
        let raw = include_str!("../../docs/eval/backtrack-fresh-r1f-30.jsonl");
        let items = parse_eval_set(raw).expect("backtrack-fresh-r1f-30.jsonl should parse");
        assert_eq!(items.len(), 30);
        let keep_count = items.iter().filter(|i| i.kind == EvalKind::Keep).count();
        let retract_count = items.iter().filter(|i| i.kind == EvalKind::Retract).count();
        assert_eq!(keep_count, 15);
        assert_eq!(retract_count, 15);
    }

    #[test]
    fn loopback_server_url_validation_accepts_loopback_and_rejects_remote() {
        use std::net::Ipv4Addr;
        let p = "http";
        for ok in [
            "http://localhost:1234",
            "http://localhost:11434/v1/",
            &format!("{p}://{}:1234", Ipv4Addr::LOCALHOST),
            &format!("{p}://[{}]:1234/v1", std::net::Ipv6Addr::LOCALHOST),
        ] {
            let norm = crate::local_server::normalize_loopback_v1_url(ok)
                .unwrap_or_else(|e| panic!("accept {ok}: {e}"));
            assert!(norm.ends_with("/v1"), "expected /v1 suffix for {norm}");
        }
        for bad in [
            "https://example.invalid:1234",
            "http://example.com:1234",
            &format!("{p}://{}:1234", Ipv4Addr::UNSPECIFIED),
            "http://localhost:1234/other",
            "http://user@localhost:1234",
            "http://localhost",
            "http://localhost:1234?a=1",
        ] {
            assert!(
                crate::local_server::normalize_loopback_v1_url(bad).is_err(),
                "reject {bad}"
            );
        }
    }

    #[test]
    fn mock_loopback_server_scores_items_and_reports_latency() {
        use std::net::Ipv4Addr;
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let p = "http";
        let srv_url = format!("{p}://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            crate::llm_client::tests::serve_one(&listener, "Send <think>hidden</think>it to Devon.")
        });
        let base_url = crate::local_server::normalize_loopback_v1_url(&srv_url).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let reply = rt
            .block_on(crate::llm_client::send_local_chat_completion(
                &base_url,
                "stub-model",
                Some("sys"),
                "Send to Hannah, no, Devon.",
                true,
                Some(64),
                Duration::from_secs(5),
            ))
            .unwrap();
        let req = handle.join().unwrap();
        assert_eq!(reply, "Send it to Devon.");
        assert_eq!(req["max_tokens"], 64);
        assert_eq!(req["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(req["reasoning_effort"], "none");
        assert!(render_summary_row(
            "backtrack-30.jsonl",
            "stub-model",
            "M:1/1 R:1/1",
            0.25,
            true
        )
        .contains("| backtrack-30.jsonl | stub-model | M:1/1 R:1/1 | 0.25 | PASS |"));
    }

    #[test]
    fn bundled_polish_long_and_names_sets_parse_and_score() {
        let polish =
            parse_eval_entries(include_str!("../../docs/eval/polish-dev-40.jsonl")).unwrap();
        let long = parse_eval_entries(include_str!("../../docs/eval/long-6.jsonl")).unwrap();
        let names = parse_eval_entries(include_str!("../../docs/eval/names-30.jsonl")).unwrap();
        assert_eq!((polish.len(), long.len(), names.len()), (40, 6, 30));
        assert!(
            score_entry(&polish[0], Ok("The blue notebook costs $25 at the stall.")).meaning_ok
                && !score_entry(&polish[0], Ok("wrong")).meaning_ok
        );
        assert!(
            score_entry(&long[0], Ok("P1.\n\nP2.\n\nP3.")).meaning_ok
                && !score_entry(&long[0], Ok("One.")).meaning_ok
        );
        assert!(
            score_entry(&names[0], Ok("Seat for Saoirse Halvern.")).meaning_ok
                && !score_entry(&names[0], Ok("Seat for saoirse halvern.")).meaning_ok
        );
        // Whole-word name boundary: "Ann" must NOT match inside "Anna", but matches "Ann." or "Ann's".
        let ann = EvalEntry::Names(NamesItem {
            id: "n-boundary".into(),
            spoken: "Tell Ann about it.".into(),
            names: vec!["Ann".into()],
        });
        assert!(!score_entry(&ann, Ok("Tell Anna about it.")).meaning_ok);
        assert!(!score_entry(&ann, Ok("Tell Joanna about it.")).meaning_ok);
        assert!(score_entry(&ann, Ok("Tell Ann about it.")).meaning_ok);
        assert!(score_entry(&ann, Ok("Tell Ann's team about it.")).meaning_ok);
        assert!(score_entry(&ann, Ok("Tell Anna and Ann.")).meaning_ok);
        // Overlapping name match: "Jo Jo" inside "JoJo Jo Jo." must not be skipped after the rejected match at byte 2.
        let jojo = EvalEntry::Names(NamesItem {
            id: "n-overlap".into(),
            spoken: "JoJo Jo Jo.".into(),
            names: vec!["Jo Jo".into()],
        });
        assert!(score_entry(&jojo, Ok("JoJo Jo Jo.")).meaning_ok);
        assert!(!score_entry(&jojo, Ok("JoJo JoJo.")).meaning_ok);
        // Combining marks must not act as word separators ("Jose" must not match inside "Jose\u{0301}phine").
        let jose = EvalEntry::Names(NamesItem {
            id: "n-combining".into(),
            spoken: "Tell Jose about it.".into(),
            names: vec!["Jose".into()],
        });
        assert!(!score_entry(&jose, Ok("Tell Jose\u{0301}phine about it.")).meaning_ok);
        assert!(!score_entry(&jose, Ok("Tell Jose\u{0301} about it.")).meaning_ok);
        let phine = EvalEntry::Names(NamesItem {
            id: "n-combining-after".into(),
            spoken: "Tell phine about it.".into(),
            names: vec!["phine".into()],
        });
        assert!(!score_entry(&phine, Ok("Tell Jose\u{0301}phine about it.")).meaning_ok);
        let jose_accent = EvalEntry::Names(NamesItem {
            id: "n-combining-exact".into(),
            spoken: "Tell Jose\u{0301} about it.".into(),
            names: vec!["Jose\u{0301}".into()],
        });
        assert!(score_entry(&jose_accent, Ok("Tell Jose\u{0301} about it.")).meaning_ok);
        assert!(!score_entry(&jose_accent, Ok("Tell Jose\u{0301}phine about it.")).meaning_ok);

        // Joiners stripped consistently from both output and expected/names/keep.
        let joiner_polish = EvalEntry::Polish(PolishItem {
            id: "p-zwj".into(),
            spoken: "hello world".into(),
            expected: "hello\u{200D}world".into(),
        });
        assert!(score_entry(&joiner_polish, Ok("helloworld")).meaning_ok);
        let joiner_name = EvalEntry::Names(NamesItem {
            id: "n-zwj".into(),
            spoken: "Meet Ann Lee today.".into(),
            names: vec!["Ann\u{200C}Lee".into()],
        });
        assert!(score_entry(&joiner_name, Ok("Meet AnnLee today.")).meaning_ok);
    }
}
