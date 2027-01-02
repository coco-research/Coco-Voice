use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// Run the local opt-in stdio MCP server for meeting tools
    Mcp,
}

#[derive(Parser, Debug, Clone, Default)]
#[command(name = "coco-voice", version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("COCO_GIT_SHA"), ")"), about = "Coco Voice - Speech to Text")]
pub struct CliArgs {
    /// Optional subcommand (e.g. `coco-voice mcp`)
    #[command(subcommand)]
    pub command: Option<CliCommand>,
    /// Start with the main window hidden
    #[arg(long)]
    pub start_hidden: bool,

    /// Disable the system tray icon
    #[arg(long)]
    pub no_tray: bool,

    /// Toggle transcription on/off (sent to running instance)
    #[arg(long)]
    pub toggle_transcription: bool,

    /// Toggle transcription with post-processing on/off (sent to running instance)
    #[arg(long)]
    pub toggle_post_process: bool,

    /// Cancel the current operation (sent to running instance)
    #[arg(long)]
    pub cancel: bool,

    /// Enable debug mode with verbose logging
    #[arg(long)]
    pub debug: bool,

    /// Transcribe this WAV (16 kHz mono) headlessly and exit. Runs the same
    /// batch transcription path as the app — no mic, no VAD, no download
    /// (the model must already be installed).
    #[arg(short = 'f', long, value_name = "WAV")]
    pub transcribe_file: Option<PathBuf>,

    /// Model id to load for --transcribe-file (default: the selected model).
    #[arg(long)]
    pub model: Option<String>,

    /// Hard-select the compute device for --transcribe-file by its registry
    /// index (see --list-devices). Omit to use the persisted accelerator
    /// setting. transcribe-cpp (whisper-family) models only.
    #[arg(long, value_name = "N")]
    pub device_index: Option<usize>,

    /// List the transcribe-cpp compute devices (with indices) and exit.
    #[arg(long)]
    pub list_devices: bool,

    /// List the available models (with ids) and exit. Pass an id to --model.
    /// Honors --json for machine-readable output.
    #[arg(long)]
    pub list_models: bool,

    /// Repeat the transcription N times (best_ms reports the fastest run).
    #[arg(long, value_name = "N")]
    pub repeat: Option<usize>,

    /// Emit --transcribe-file results as JSON.
    #[arg(long)]
    pub json: bool,

    /// Run the on-device cleanup eval on this JSONL set and exit.
    /// No window and no tray. macOS only. Exit 0 when both score bars pass,
    /// otherwise 1. Does not change saved settings and does not download a model.
    #[arg(
        long,
        value_name = "SET.jsonl",
        conflicts_with_all = ["toggle_transcription", "toggle_post_process", "cancel", "transcribe_file", "take_eval", "list_devices", "list_models"]
    )]
    pub cleanup_eval: Option<PathBuf>,

    /// Run the headless take pipeline (speech -> text rules -> cleanup) on one
    /// 16 kHz mono WAV or a directory of WAVs, emitting JSONL on stdout and exiting.
    /// No window, no tray, no paste, no history write, no download.
    #[arg(
        long,
        value_name = "WAV|DIR",
        conflicts_with_all = ["toggle_transcription", "toggle_post_process", "cancel", "transcribe_file", "cleanup_eval", "list_devices", "list_models"]
    )]
    pub take_eval: Option<PathBuf>,

    /// GGUF file for --cleanup-eval.
    #[arg(long, value_name = "MODEL.gguf", requires = "cleanup_eval")]
    pub eval_model: Option<PathBuf>,

    /// Loopback OpenAI-compatible server URL for --cleanup-eval.
    #[arg(
        long,
        value_name = "URL",
        requires = "cleanup_eval",
        conflicts_with = "eval_model"
    )]
    pub eval_server: Option<String>,
    /// Model id for --eval-server.
    #[arg(long, value_name = "ID", requires = "eval_server")]
    pub eval_model_id: Option<String>,
    /// Explicitly request thinking off for --eval-server (default).
    #[arg(long, requires = "cleanup_eval")]
    pub disable_thinking: bool,
    /// Allow thinking tokens on --eval-server.
    #[arg(long, requires = "cleanup_eval", conflicts_with = "disable_thinking")]
    pub allow_thinking: bool,

    /// Built-in cleanup prompt id for --cleanup-eval.
    /// Omit to score the on-device prompt the app ships. A stock id
    /// (default_improve_transcriptions, coco_formatted) scores that prompt.
    #[arg(long, value_name = "ID", requires = "cleanup_eval")]
    pub eval_prompt: Option<String>,

    /// Markdown report path for --cleanup-eval. Omit to write the report to stdout.
    #[arg(long, value_name = "REPORT.md", requires = "cleanup_eval")]
    pub eval_out: Option<PathBuf>,

    /// Run the local stdio MCP server for the `ask_user` voice question tool.
    #[arg(long)]
    pub mcp_ask_user: bool,

    /// Print the resolved Tauri bundle identifier and app_data_dir, then exit 0 without opening UI.
    #[arg(long)]
    pub print_app_data_dir: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mcp_subcommand_and_preserves_existing_flags() {
        let mcp = CliArgs::try_parse_from(["coco-voice", "mcp"]).unwrap();
        assert_eq!(mcp.command, Some(CliCommand::Mcp));
        assert!(!mcp.mcp_ask_user);

        let toggle = CliArgs::try_parse_from(["coco-voice", "--toggle-transcription"]).unwrap();
        assert_eq!(toggle.command, None);
        assert!(toggle.toggle_transcription);

        let hidden = CliArgs::try_parse_from(["coco-voice", "--start-hidden"]).unwrap();
        assert_eq!(hidden.command, None);
        assert!(hidden.start_hidden);

        let ask = CliArgs::try_parse_from(["coco-voice", "--mcp-ask-user"]).unwrap();
        assert_eq!(ask.command, None);
        assert!(ask.mcp_ask_user);

        let bare = CliArgs::try_parse_from(["coco-voice"]).unwrap();
        assert_eq!(bare.command, None);
    }

    #[test]
    fn parses_take_eval_and_conflicts_with_other_headless_modes() {
        let single = CliArgs::try_parse_from([
            "coco-voice",
            "--take-eval",
            "/tmp/sample.wav",
            "--model",
            "parakeet-tdt-0.6b-v3",
        ])
        .unwrap();
        assert_eq!(single.take_eval, Some(PathBuf::from("/tmp/sample.wav")));
        assert_eq!(single.model.as_deref(), Some("parakeet-tdt-0.6b-v3"));

        let dir = CliArgs::try_parse_from(["coco-voice", "--take-eval", "/tmp/takes"]).unwrap();
        assert_eq!(dir.take_eval, Some(PathBuf::from("/tmp/takes")));

        assert!(CliArgs::try_parse_from([
            "coco-voice",
            "--take-eval",
            "/tmp/a.wav",
            "--transcribe-file",
            "/tmp/b.wav",
        ])
        .is_err());
        assert!(CliArgs::try_parse_from([
            "coco-voice",
            "--take-eval",
            "/tmp/a.wav",
            "--cleanup-eval",
            "/tmp/set.jsonl",
        ])
        .is_err());
    }

    #[test]
    fn parses_eval_server_flags_and_rejects_mixed_targets() {
        let srv = CliArgs::try_parse_from([
            "coco-voice",
            "--cleanup-eval",
            "s.jsonl",
            "--eval-server",
            "http://localhost:1234",
            "--eval-model-id",
            "m",
            "--disable-thinking",
        ])
        .unwrap();
        assert_eq!(
            (
                srv.eval_server.as_deref(),
                srv.eval_model_id.as_deref(),
                srv.disable_thinking,
                srv.allow_thinking
            ),
            (Some("http://localhost:1234"), Some("m"), true, false)
        );
        assert!(CliArgs::try_parse_from([
            "coco-voice",
            "--cleanup-eval",
            "s.jsonl",
            "--eval-model",
            "m.gguf",
            "--eval-server",
            "http://localhost:1234",
            "--eval-model-id",
            "m"
        ])
        .is_err());
    }
}
