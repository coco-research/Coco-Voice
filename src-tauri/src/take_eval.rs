//! Headless take-pipeline evaluation (`--take-eval <WAV|DIR>`) and per-take
//! stage-timing logging.
//!
//! Runs the same post-release dictation path the app uses — speech model,
//! deterministic text rules (custom words, fillers, stutter collapse, spoken
//! self-correction, corrections, saved blocks), and the clean-up provider
//! selected by settings — without opening a window or tray, without pasting,
//! and without writing to dictation history.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::actions::process_transcription_output;
use crate::cli::CliArgs;
use crate::managers::transcription::{TimedTranscription, TranscriptionManager};
use crate::settings::{get_settings, AppSettings};

/// Metadata header emitted as line 1 of `--take-eval` stdout JSONL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeEvalHeader {
    pub device: String,
    pub os: String,
    pub speech_model_id: String,
    pub cleanup_provider: String,
    pub cleanup_model_id: String,
    pub commit: String,
}

/// Post-release stage durations (milliseconds) for a single dictation take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TakeStageTimings {
    pub drain_ms: u64,
    pub speech_ms: u64,
    pub rules_ms: u64,
    pub cleanup_ms: u64,
    pub paste_delay_ms: u64,
}

impl TakeStageTimings {
    /// Total release-to-text latency as the exact sum of all five stages.
    pub fn release_to_text_ms(&self) -> u64 {
        self.drain_ms
            .saturating_add(self.speech_ms)
            .saturating_add(self.rules_ms)
            .saturating_add(self.cleanup_ms)
            .saturating_add(self.paste_delay_ms)
    }
}

/// One take result emitted as a JSON line after [`TakeEvalHeader`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeEvalRow {
    pub file: String,
    pub drain_ms: u64,
    pub speech_ms: u64,
    pub rules_ms: u64,
    pub cleanup_ms: u64,
    pub paste_delay_ms: u64,
    pub release_to_text_ms: u64,
    pub text_raw: String,
    pub text_rules: String,
    pub text_final: String,
}

/// Formats the per-take info log line containing stage timings,
/// `release_to_text_ms`, and word count only.
///
/// Never includes any transcript text (office-Mac privacy rule).
pub fn format_take_timing_log(timings: &TakeStageTimings, final_text: &str) -> String {
    let words = final_text.split_whitespace().count();
    format!(
        "take_timing drain_ms={} speech_ms={} rules_ms={} cleanup_ms={} paste_delay_ms={} release_to_text_ms={} words={}",
        timings.drain_ms,
        timings.speech_ms,
        timings.rules_ms,
        timings.cleanup_ms,
        timings.paste_delay_ms,
        timings.release_to_text_ms(),
        words,
    )
}

fn log_take_timing_with(timings: &TakeStageTimings, final_text: &str, mut sink: impl FnMut(&str)) {
    let line = format_take_timing_log(timings, final_text);
    sink(&line);
}

/// Emits one info-level log line for a completed dictation take with stage
/// times, `release_to_text_ms`, and word count only (no text of any kind).
pub fn log_take_timing(timings: &TakeStageTimings, final_text: &str) {
    log_take_timing_with(timings, final_text, |line| {
        log::info!("{line}");
    });
}

/// Validates a 16 kHz mono 16-bit PCM WAV file and loads its f32 samples.
pub(crate) fn read_validated_wav_16k_mono(wav: &Path) -> Result<Vec<f32>, String> {
    let reader =
        hound::WavReader::open(wav).map_err(|e| format!("cannot open {}: {e}", wav.display()))?;
    let spec = reader.spec();
    if spec.sample_rate != 16_000
        || spec.channels != 1
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        return Err(format!(
            "expected 16 kHz mono 16-bit PCM WAV, got {} Hz / {} ch / {}-bit {:?}",
            spec.sample_rate, spec.channels, spec.bits_per_sample, spec.sample_format
        ));
    }
    drop(reader);
    crate::audio_toolkit::read_wav_samples(wav)
        .map_err(|e| format!("failed to read {}: {e}", wav.display()))
}

/// Expands `<WAV|DIR>` into a deterministic, sorted list of WAV paths.
pub(crate) fn collect_wav_paths(target: &Path) -> Result<Vec<PathBuf>, String> {
    if target.is_file() {
        return Ok(vec![target.to_path_buf()]);
    }
    if !target.is_dir() {
        return Err(format!("path not found: {}", target.display()));
    }
    let mut wavs = Vec::new();
    let entries = std::fs::read_dir(target)
        .map_err(|e| format!("cannot read directory {}: {e}", target.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("error reading directory {}: {e}", target.display()))?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
        {
            wavs.push(path);
        }
    }
    wavs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    if wavs.is_empty() {
        return Err(format!("no .wav files found in {}", target.display()));
    }
    Ok(wavs)
}

/// Builds the run header from the resolved speech model, compute backend, and
/// active cleanup settings.
pub(crate) fn build_header(
    bound_backend: Option<&str>,
    speech_model_id: &str,
    settings: &AppSettings,
) -> TakeEvalHeader {
    let backend = bound_backend.unwrap_or("unknown");
    let device = format!("{} ({backend})", std::env::consts::ARCH);
    let os = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let (cleanup_provider, cleanup_model_id) = if settings.post_process_enabled {
        let provider = settings.post_process_provider_id.clone();
        let model = settings
            .post_process_models
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        (provider, model)
    } else {
        ("off".to_string(), String::new())
    };
    TakeEvalHeader {
        device,
        os,
        speech_model_id: speech_model_id.to_string(),
        cleanup_provider,
        cleanup_model_id,
        commit: env!("COCO_GIT_SHA").to_string(),
    }
}

/// Stage outputs returned by the post-ASR processing step in `--take-eval`.
pub(crate) struct TakeEvalPostStage {
    pub text_rules: String,
    pub text_final: String,
    pub rules_ms: u64,
    pub cleanup_ms: u64,
}

/// Runs the take-eval loop over `wav_paths`, writing one header JSON line and
/// one take JSON line per WAV to `writer`.
pub(crate) fn run_take_eval_with_pipeline<W, FSpeech, FPost>(
    wav_paths: &[PathBuf],
    header: &TakeEvalHeader,
    paste_delay_ms: u64,
    mut writer: W,
    mut run_speech: FSpeech,
    mut run_post: FPost,
) -> Result<(), String>
where
    W: Write,
    FSpeech: FnMut(Vec<f32>) -> Result<TimedTranscription, String>,
    FPost: FnMut(&str) -> Result<TakeEvalPostStage, String>,
{
    let header_line =
        serde_json::to_string(header).map_err(|e| format!("serialize header: {e}"))?;
    writeln!(writer, "{header_line}").map_err(|e| format!("write header: {e}"))?;

    for wav in wav_paths {
        let samples = read_validated_wav_16k_mono(wav)?;
        let asr = run_speech(samples)?;
        let post = run_post(&asr.text)?;

        let timings = TakeStageTimings {
            drain_ms: 0,
            speech_ms: asr.speech_ms,
            rules_ms: asr.rules_ms.saturating_add(post.rules_ms),
            cleanup_ms: post.cleanup_ms,
            paste_delay_ms,
        };
        let file = wav
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| wav.display().to_string());
        let row = TakeEvalRow {
            file,
            drain_ms: timings.drain_ms,
            speech_ms: timings.speech_ms,
            rules_ms: timings.rules_ms,
            cleanup_ms: timings.cleanup_ms,
            paste_delay_ms: timings.paste_delay_ms,
            release_to_text_ms: timings.release_to_text_ms(),
            text_raw: asr.text_raw,
            text_rules: post.text_rules,
            text_final: post.text_final,
        };
        let row_line = serde_json::to_string(&row).map_err(|e| format!("serialize row: {e}"))?;
        writeln!(writer, "{row_line}").map_err(|e| format!("write row: {e}"))?;
    }

    writer.flush().map_err(|e| format!("flush output: {e}"))
}

/// Production entrypoint for `--take-eval <WAV|DIR>` in headless mode.
/// Returns a process exit code (0 ok, 1 runtime failure, 2 bad input/usage).
pub(crate) fn run_take_eval(app: &AppHandle, target: &Path, args: &CliArgs) -> i32 {
    let wav_paths = match collect_wav_paths(target) {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };

    // Validate all WAV specs up front so bad input exits 2 before loading models.
    for wav in &wav_paths {
        if let Err(err) = read_validated_wav_16k_mono(wav) {
            eprintln!("error: {err}");
            return 2;
        }
    }

    let settings = get_settings(app);
    let model_id = args
        .model
        .clone()
        .unwrap_or_else(|| settings.selected_model.clone());
    if model_id.is_empty() {
        eprintln!("error: no model selected (pass --model or pick one in the app)");
        return 2;
    }

    let tm = app.state::<Arc<TranscriptionManager>>();
    let device_index = args.device_index;
    if let Err(err) = tm.load_model_with_device(&model_id, device_index) {
        eprintln!("error: load_model('{model_id}') failed: {err}");
        return 1;
    }

    let bound_backend = tm.current_backend();
    let header = build_header(bound_backend.as_deref(), &model_id, &settings);
    let paste_delay_ms = settings.paste_delay_ms;
    let post_process_enabled = settings.post_process_enabled;

    let stdout = std::io::stdout();
    let result = run_take_eval_with_pipeline(
        &wav_paths,
        &header,
        paste_delay_ms,
        stdout.lock(),
        |samples| {
            if !tm.is_model_loaded() {
                tm.load_model_with_device(&model_id, device_index)
                    .map_err(|e| format!("reload model '{model_id}' failed: {e}"))?;
            }
            tm.transcribe_timed(samples)
                .map_err(|e| format!("transcribe failed: {e}"))
        },
        |after_asr_rules| {
            let processed = tauri::async_runtime::block_on(process_transcription_output(
                app,
                after_asr_rules,
                post_process_enabled,
                false,
                None,
                None,
            ));
            Ok(TakeEvalPostStage {
                text_rules: processed.text_rules,
                text_final: processed.final_text,
                rules_ms: processed.rules_ms,
                cleanup_ms: processed.cleanup_ms,
            })
        },
    );

    if let Err(err) = result {
        eprintln!("error: {err}");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::apply_post_process_cleanup_core_with_policy;
    use crate::audio_toolkit::text::rewrite_spoken_self_corrections;
    use crate::managers::transcription::post_process_transcription_text;
    use crate::settings::get_default_settings;
    use std::time::Instant;

    fn write_neutral_tone_wav(path: &Path, sample_rate: u32, channels: u16) {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create fixture wav");
        let total_frames = (sample_rate / 4) as usize; // 250 ms neutral 440 Hz tone
        for i in 0..total_frames {
            let t = i as f32 / sample_rate as f32;
            let sample = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 8000.0) as i16;
            for _ in 0..channels {
                writer.write_sample(sample).expect("write wav sample");
            }
        }
        writer.finalize().expect("finalize fixture wav");
    }

    #[test]
    fn take_eval_emits_header_and_take_rows_with_exact_stage_sum() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_a = tmp.path().join("01_tone.wav");
        let wav_b = tmp.path().join("02_tone.wav");
        write_neutral_tone_wav(&wav_a, 16_000, 1);
        write_neutral_tone_wav(&wav_b, 16_000, 1);
        // Non-WAV file in directory must be ignored.
        std::fs::write(tmp.path().join("notes.txt"), "ignored").unwrap();

        let wav_paths = collect_wav_paths(tmp.path()).expect("collect wavs");
        assert_eq!(wav_paths, vec![wav_a, wav_b]);

        let mut settings = get_default_settings();
        settings.paste_delay_ms = 65;
        settings.post_process_enabled = true;
        settings.post_process_provider_id = "local_llm".to_string();
        settings
            .post_process_models
            .insert("local_llm".to_string(), "qwen3-1.7b".to_string());
        settings.custom_words = vec!["CocoVoice".to_string()];
        settings.filler_word_removal_enabled = true;

        let header = build_header(Some("Metal"), "parakeet-tdt-0.6b-v3", &settings);
        let raw_takes = [
            "um uh open cocovoice on tuesday no wait wednesday",
            "test test signal check",
        ];
        let mut take_idx = 0usize;
        let mut out = Vec::new();

        run_take_eval_with_pipeline(
            &wav_paths,
            &header,
            settings.paste_delay_ms,
            &mut out,
            |samples| {
                assert_eq!(samples.len(), 4_000);
                let raw = raw_takes[take_idx].to_string();
                take_idx += 1;
                let rules_start = Instant::now();
                let after_asr_rules =
                    post_process_transcription_text(raw.clone(), &settings, false);
                let rules_ms = u64::try_from(rules_start.elapsed().as_millis()).unwrap_or(u64::MAX);
                Ok(TimedTranscription {
                    text_raw: raw,
                    text: after_asr_rules,
                    speech_ms: 42,
                    rules_ms,
                })
            },
            |after_asr_rules| {
                let rules_start = Instant::now();
                let text_rules = rewrite_spoken_self_corrections(after_asr_rules);
                let rules_ms = u64::try_from(rules_start.elapsed().as_millis()).unwrap_or(u64::MAX);
                let (text_final, _) = apply_post_process_cleanup_core_with_policy(
                    after_asr_rules,
                    true,
                    false,
                    |pre| Some(format!("{pre}.")),
                );
                Ok(TakeEvalPostStage {
                    text_rules,
                    text_final,
                    rules_ms,
                    cleanup_ms: 17,
                })
            },
        )
        .expect("take_eval run succeeds");

        let output_str = String::from_utf8(out).expect("utf8 jsonl");
        let lines: Vec<&str> = output_str.lines().collect();
        assert_eq!(lines.len(), 3, "expected 1 header + 2 take lines");

        let header_json: serde_json::Value =
            serde_json::from_str(lines[0]).expect("valid header json");
        for key in [
            "device",
            "os",
            "speech_model_id",
            "cleanup_provider",
            "cleanup_model_id",
            "commit",
        ] {
            let val = header_json
                .get(key)
                .unwrap_or_else(|| panic!("missing header key {key}"))
                .as_str()
                .unwrap_or_else(|| panic!("header key {key} is not a string"));
            assert!(!val.is_empty(), "header key {key} should be non-empty");
        }
        assert_eq!(header_json["speech_model_id"], "parakeet-tdt-0.6b-v3");
        assert_eq!(header_json["cleanup_provider"], "local_llm");
        assert_eq!(header_json["cleanup_model_id"], "qwen3-1.7b");

        for (idx, line) in lines[1..].iter().enumerate() {
            let row_json: serde_json::Value =
                serde_json::from_str(line).expect("valid take row json");
            for key in [
                "file",
                "drain_ms",
                "speech_ms",
                "rules_ms",
                "cleanup_ms",
                "paste_delay_ms",
                "release_to_text_ms",
                "text_raw",
                "text_rules",
                "text_final",
            ] {
                assert!(
                    row_json.get(key).is_some(),
                    "take {idx} missing required key {key}"
                );
            }
            let drain_ms = row_json["drain_ms"].as_u64().expect("drain_ms u64");
            let speech_ms = row_json["speech_ms"].as_u64().expect("speech_ms u64");
            let rules_ms = row_json["rules_ms"].as_u64().expect("rules_ms u64");
            let cleanup_ms = row_json["cleanup_ms"].as_u64().expect("cleanup_ms u64");
            let paste_delay_ms = row_json["paste_delay_ms"]
                .as_u64()
                .expect("paste_delay_ms u64");
            let release_to_text_ms = row_json["release_to_text_ms"]
                .as_u64()
                .expect("release_to_text_ms u64");
            assert_eq!(paste_delay_ms, 65);
            assert_eq!(
                release_to_text_ms,
                drain_ms + speech_ms + rules_ms + cleanup_ms + paste_delay_ms
            );
        }

        let first_row: TakeEvalRow = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(first_row.file, "01_tone.wav");
        assert_eq!(first_row.text_raw, raw_takes[0]);
        assert!(
            first_row.text_rules.contains("CocoVoice"),
            "custom word applied: {}",
            first_row.text_rules
        );
        assert!(
            !first_row.text_rules.to_lowercase().contains("tuesday"),
            "spoken self-correction applied: {}",
            first_row.text_rules
        );
        assert!(
            first_row.text_final.ends_with('.'),
            "cleanup ran: {}",
            first_row.text_final
        );
    }

    #[test]
    fn per_take_timing_log_includes_stage_times_and_no_canary_words() {
        let canary = "crimson pelican forty seven compass";
        let timings = TakeStageTimings {
            drain_ms: 14,
            speech_ms: 210,
            rules_ms: 3,
            cleanup_ms: 185,
            paste_delay_ms: 60,
        };
        let mut captured = Vec::new();
        log_take_timing_with(&timings, canary, |line| captured.push(line.to_string()));
        assert_eq!(captured.len(), 1);
        let line = &captured[0];

        assert!(line.contains("drain_ms=14"), "{line}");
        assert!(line.contains("speech_ms=210"), "{line}");
        assert!(line.contains("rules_ms=3"), "{line}");
        assert!(line.contains("cleanup_ms=185"), "{line}");
        assert!(line.contains("paste_delay_ms=60"), "{line}");
        assert!(line.contains("release_to_text_ms=472"), "{line}");
        assert!(line.contains("words=5"), "{line}");

        let lower = line.to_lowercase();
        for word in canary.split_whitespace() {
            assert!(
                !lower.contains(&word.to_lowercase()),
                "per-take timing log leaked canary word '{word}': {line}"
            );
        }
    }

    #[test]
    fn wav_validation_rejects_wrong_format_and_empty_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let err_empty = collect_wav_paths(tmp.path()).unwrap_err();
        assert!(err_empty.contains("no .wav files"), "{err_empty}");

        let stereo = tmp.path().join("stereo.wav");
        write_neutral_tone_wav(&stereo, 16_000, 2);
        let err_stereo = read_validated_wav_16k_mono(&stereo).unwrap_err();
        assert!(err_stereo.contains("16 kHz mono"), "{err_stereo}");
    }
}
