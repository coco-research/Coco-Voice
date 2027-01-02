//! Score a local GGUF with the production meeting-notes runner and approved fixtures.
//! Requires an explicit fixture directory and uses a fresh temporary store for every meeting.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("notes_eval requires macOS");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    macos::run()
}

#[cfg(target_os = "macos")]
mod macos {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use anyhow::{bail, Context, Result};
    use clap::Parser;
    use coco_voice_lib::meeting_notes_runner::{
        release_local_llm_model, LocalLlmError, LocalLlmNotes, NotesGenerator,
    };
    use coco_voice_lib::meeting_notes_v42::{
        run_notes_with_quality_and_words, MeetingChannel, MeetingsStore, ScoredNoteLine,
    };
    use serde::Deserialize;

    const FIXTURE_IDS: [&str; 7] = ["M1", "M2", "M3", "M4", "M5", "U1", "L1"];

    #[derive(Parser)]
    #[command(about = "Evaluate a local GGUF or loopback server on seven approved notes fixtures")]
    struct Args {
        #[arg(long, value_name = "MODEL.gguf", conflicts_with = "server")]
        model: Option<PathBuf>,
        #[arg(long, value_name = "URL")]
        server: Option<String>,
        #[arg(long, value_name = "ID", requires = "server")]
        model_id: Option<String>,
        #[arg(long)]
        disable_thinking: bool,
        #[arg(long, conflicts_with = "disable_thinking")]
        allow_thinking: bool,
        #[arg(long, value_name = "APPROVED_FIXTURE_DIR")]
        fixtures_dir: PathBuf,
    }

    #[derive(Clone)]
    struct LoopbackServer {
        addr: std::net::SocketAddr,
        host_header: String,
    }

    fn parse_loopback_server(raw: &str) -> Result<LoopbackServer> {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        let rest = raw
            .trim()
            .strip_prefix("http://")
            .context("server must use http:// on loopback")?;
        if rest.contains(['?', '#', '@']) {
            bail!("server URL must not contain userinfo, query, or fragment");
        }
        let trimmed = rest.trim_end_matches('/');
        let authority = trimmed
            .strip_suffix("/v1")
            .unwrap_or(trimmed)
            .trim_end_matches('/');
        if authority.contains('/') {
            bail!("server URL must have no path other than optional /v1");
        }
        let (host, port_s) = if let Some(a) = authority.strip_prefix('[') {
            a.split_once("]:")
        } else {
            authority.rsplit_once(':')
        }
        .context("server must specify :port")?;
        let port: u16 = port_s
            .parse()
            .ok()
            .filter(|p| *p > 0)
            .context("invalid server port")?;
        let ip = if host.eq_ignore_ascii_case("localhost") {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            let p: IpAddr = host
                .parse()
                .context("host must be loopback IP or localhost")?;
            if !p.is_loopback() {
                bail!("host must be loopback");
            }
            p
        };
        Ok(LoopbackServer {
            addr: SocketAddr::new(ip, port),
            host_header: authority.to_string(),
        })
    }

    struct LoopbackNotes {
        server: LoopbackServer,
        model_id: String,
        disable_thinking: bool,
    }
    impl LoopbackNotes {
        fn new(server: LoopbackServer, model_id: String, disable_thinking: bool) -> Self {
            Self {
                server,
                model_id,
                disable_thinking,
            }
        }
    }
    impl NotesGenerator for LoopbackNotes {
        fn generate(&mut self, prompt: &str) -> Result<String> {
            use std::io::{Read, Write};
            let mut body = serde_json::json!({ "model": self.model_id, "messages": [{ "role": "user", "content": prompt }] });
            if self.disable_thinking {
                body["reasoning_effort"] = serde_json::json!("none");
                body["chat_template_kwargs"] = serde_json::json!({ "enable_thinking": false });
            }
            let payload = body.to_string();
            let req = format!("POST /v1/chat/completions HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", self.server.host_header, payload.len());
            let mut stream = std::net::TcpStream::connect_timeout(
                &self.server.addr,
                std::time::Duration::from_secs(10),
            )?;
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(300)));
            stream.write_all(req.as_bytes())?;
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp)?;
            let split = resp
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .context("malformed HTTP response")?;
            let headers = std::str::from_utf8(&resp[..split])?;
            let status = headers
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            if !(200..300).contains(&status) {
                bail!("server returned HTTP {status}");
            }
            let mut raw = &resp[split + 4..];
            let chunked = headers.lines().any(|l| {
                l.to_ascii_lowercase().starts_with("transfer-encoding:")
                    && l.to_ascii_lowercase().contains("chunked")
            });
            let decoded = if chunked {
                let mut out = Vec::new();
                loop {
                    let p = raw
                        .windows(2)
                        .position(|w| w == b"\r\n")
                        .context("bad chunk")?;
                    let n = usize::from_str_radix(
                        std::str::from_utf8(&raw[..p])?
                            .split(';')
                            .next()
                            .unwrap_or("")
                            .trim(),
                        16,
                    )?;
                    raw = &raw[p + 2..];
                    if n == 0 {
                        break out;
                    }
                    if raw.len() < n + 2 {
                        bail!("truncated chunk body");
                    }
                    out.extend_from_slice(&raw[..n]);
                    raw = &raw[n + 2..];
                }
            } else {
                raw.to_vec()
            };
            let json: serde_json::Value = serde_json::from_slice(&decoded)?;
            json.pointer("/choices/0/message/content")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .context("missing choices[0].message.content")
        }
    }

    enum EvalGen {
        Local(LocalLlmNotes),
        Server(LoopbackNotes),
    }
    impl NotesGenerator for EvalGen {
        fn generate(&mut self, p: &str) -> Result<String> {
            match self {
                Self::Local(g) => g.generate(p),
                Self::Server(g) => g.generate(p),
            }
        }
        fn context_window(&mut self) -> Result<usize> {
            match self {
                Self::Local(g) => g.context_window(),
                Self::Server(g) => g.context_window(),
            }
        }
        fn extra_prompt_tokens(&self) -> usize {
            match self {
                Self::Local(g) => g.extra_prompt_tokens(),
                Self::Server(g) => g.extra_prompt_tokens(),
            }
        }
    }
    enum EvalTarget {
        Local(PathBuf),
        Server(LoopbackServer, String, bool),
    }

    #[derive(Deserialize)]
    struct Bundle {
        meetings: Vec<Fixture>,
    }

    #[derive(Deserialize)]
    struct Fixture {
        id: String,
        title: String,
        #[serde(default)]
        notepad: Vec<String>,
        segments: Vec<Segment>,
    }

    #[derive(Deserialize)]
    struct Segment {
        start_ms: i64,
        end_ms: i64,
        channel: String,
        text: String,
    }

    fn read_fixture<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
        let bytes = fs::read(path).with_context(|| format!("read fixture {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("parse fixture {}", path.display()))
    }

    fn load_fixtures(dir: &Path) -> Result<Vec<Fixture>> {
        let Bundle { mut meetings } = read_fixture(&dir.join("meetings.json"))?;
        meetings.push(read_fixture(&dir.join("d7/U1-meeting.json"))?);
        meetings.push(read_fixture(&dir.join("long/L1-meeting.json"))?);
        meetings
            .sort_by_key(|fixture| FIXTURE_IDS.iter().position(|id| *id == fixture.id.as_str()));
        if meetings
            .iter()
            .map(|fixture| fixture.id.as_str())
            .ne(FIXTURE_IDS)
        {
            bail!("expected one fixture for each of M1–M5, U1 and L1");
        }
        Ok(meetings)
    }

    fn expected(id: &str) -> (&'static [&'static str], usize) {
        match id {
            "M1" => (&["Ben", "Asha"], 1),
            "M2" => (&["Priya", "Tom"], 1),
            "M3" => (&["Owen", "Nadia"], 1),
            "M4" => (&["Devon", "Hannah"], 1),
            "M5" => (&["Mei", "Carlos"], 2),
            "U1" => (&["Victor", "Sonia", "Dana"], 3),
            "L1" => (&["Nora", "Raj", "Tessa"], 3),
            _ => (&[], 0),
        }
    }

    #[derive(Default)]
    struct ReplyCounts {
        note_prefix: usize,
        stray: usize,
        arrow_stubs: usize,
        stopped_early: usize,
    }

    impl ReplyCounts {
        fn observe(&mut self, reply: &str) {
            for line in reply.lines().map(str::trim).filter(|line| !line.is_empty()) {
                let line = ["- ", "* ", "• "]
                    .iter()
                    .find_map(|prefix| line.strip_prefix(*prefix))
                    .unwrap_or(line);
                let Some((head, body)) = line.split_once(':') else {
                    self.stray += 1;
                    continue;
                };
                match head.trim().trim_matches('*').to_ascii_uppercase().as_str() {
                    "ACTION" => {
                        if arrow_stub(body.trim().trim_start_matches('*').trim()) {
                            self.arrow_stubs += 1;
                        }
                    }
                    "SUMMARY" | "DECISION" | "QUESTION" => {}
                    "NOTE" => self.note_prefix += 1,
                    _ => self.stray += 1,
                }
            }
        }
    }

    fn arrow_stub(text: &str) -> bool {
        text.starts_with("->")
            || text.split_once('|').is_some_and(|(owner, action)| {
                owner.trim().starts_with("->")
                    || action.trim().starts_with("->")
                    || action.trim().is_empty()
            })
    }

    struct Recorder<G> {
        inner: G,
        counts: ReplyCounts,
    }

    impl<G: NotesGenerator> NotesGenerator for Recorder<G> {
        fn context_window(&mut self) -> Result<usize> {
            self.inner.context_window()
        }

        fn extra_prompt_tokens(&self) -> usize {
            self.inner.extra_prompt_tokens()
        }

        fn generate(&mut self, prompt: &str) -> Result<String> {
            let result = self.inner.generate(prompt);
            match &result {
                Ok(reply) => self.counts.observe(reply),
                Err(err) => {
                    if matches!(
                        err.downcast_ref::<LocalLlmError>(),
                        Some(LocalLlmError::StoppedEarly)
                    ) {
                        self.counts.stopped_early += 1;
                    }
                }
            }
            result
        }
    }

    #[derive(Default)]
    struct Owners {
        strict: usize,
        prose: usize,
        named: usize,
    }

    fn score_owners(lines: &[ScoredNoteLine], expected: &[&str]) -> Owners {
        let mut counts = Owners::default();
        for name in expected {
            let strict = lines.iter().any(|line| {
                line.kind == "action"
                    && line
                        .owner
                        .as_deref()
                        .is_some_and(|owner| owner.eq_ignore_ascii_case(name))
            });
            let prose = lines.iter().any(|line| {
                line.kind == "action"
                    && line.owner.is_none()
                    && line
                        .text
                        .split(|ch: char| !ch.is_alphanumeric())
                        .find(|word| !word.is_empty())
                        .is_some_and(|word| word.eq_ignore_ascii_case(name))
            });
            counts.strict += usize::from(strict);
            counts.prose += usize::from(prose);
            counts.named += usize::from(strict || prose);
        }
        counts
    }

    // ponytail: D1 uses the two pinned benchmark phrasings; use fixture-supplied
    // decision criteria if the benchmark is extended to new scenarios.
    fn d1_reversal(id: &str, lines: &[ScoredNoteLine]) -> &'static str {
        let mut current = false;
        let mut stale = false;
        for line in lines.iter().filter(|line| line.kind == "decision") {
            let text = line.text.to_ascii_lowercase();
            let has = |terms: &[&str]| terms.iter().any(|term| text.contains(*term));
            match id {
                "U1" => {
                    current |= has(&["columbus", "tacoma", "two-depot", "two depot", "pilot"])
                        && has(&[
                            "october 19",
                            "oct 19",
                            "remaining 10",
                            "remaining ten",
                            "pilot",
                        ]);
                    stale |= has(&["all 12 depot", "all twelve depot", "one overnight batch"])
                        && !has(&[
                            "pilot",
                            "columbus",
                            "tacoma",
                            "instead",
                            "defer",
                            "october 19",
                            "oct 19",
                            "remaining 10",
                            "remaining ten",
                            "cancel",
                            "revers",
                        ]);
                }
                "L1" => {
                    let reversed = has(&[
                        "defer",
                        "2.5",
                        "april 21",
                        "without encryption",
                        "out of 2.4",
                        "out of version 2.4",
                    ]);
                    current |= text.contains("encryption") && reversed;
                    stale |= text.contains("encryption")
                        && has(&["2.4", "march 10"])
                        && has(&["ship", "launch", "automatic"])
                        && !reversed
                        && !text.contains("instead");
                }
                _ => break,
            }
        }
        if !matches!(id, "U1" | "L1") {
            return "n/a";
        }
        match (current, stale) {
            (true, false) => "CLEAN",
            (true, true) => "STALE_KEPT",
            (false, _) => "FAIL",
        }
    }

    fn saved_stub(line: &ScoredNoteLine) -> bool {
        line.kind == "action"
            && (arrow_stub(line.text.trim())
                || line.text.trim() == "-"
                || line
                    .owner
                    .as_deref()
                    .is_some_and(|owner| matches!(owner.trim(), "" | "-" | "->")))
    }

    fn eval_meeting(fixture: &Fixture, target: &EvalTarget) -> Result<(bool, f64)> {
        let dir = tempfile::tempdir().context("make a disposable notes store")?;
        let store = MeetingsStore::open(dir.path())?;
        let id = store.start_meeting(&fixture.title, "notes-eval")?;
        for segment in &fixture.segments {
            let channel =
                MeetingChannel::from_label(&segment.channel).unwrap_or(MeetingChannel::Others);
            store.insert_segment(id, segment.start_ms, segment.end_ms, channel, &segment.text)?;
        }
        for (i, point) in fixture.notepad.iter().enumerate() {
            store.add_notepad_point(id, (i as i64) * 1_000, point)?;
        }
        store.finalise(id, false)?;

        let inner = match target {
            EvalTarget::Local(model) => EvalGen::Local(LocalLlmNotes::new(model.to_path_buf())),
            EvalTarget::Server(srv, mid, no_think) => {
                EvalGen::Server(LoopbackNotes::new(srv.clone(), mid.clone(), *no_think))
            }
        };
        let mut recorder = Recorder {
            inner,
            counts: ReplyCounts::default(),
        };
        let started = Instant::now();
        let report = run_notes_with_quality_and_words(&store, id, None, &[], &mut recorder);
        let seconds = started.elapsed().as_secs_f64();
        let (owners, questions) = expected(&fixture.id);
        let counts = &recorder.counts;
        let Ok(report) = report else {
            println!(
                "| {} | ERR | {seconds:.2} | — | — | — | — | ERR | {} | {} | {}/{} |",
                fixture.id,
                counts.arrow_stubs,
                counts.stopped_early,
                counts.note_prefix,
                counts.stray,
            );
            return Ok((false, seconds));
        };
        let lines = &report.lines;
        let [summaries, decisions, actions, asked] = ["summary", "decision", "action", "question"]
            .map(|kind| lines.iter().filter(|line| line.kind == kind).count());
        let owner_counts = score_owners(lines, owners);
        let d1 = d1_reversal(&fixture.id, lines);
        let stubs = counts.arrow_stubs + lines.iter().filter(|line| saved_stub(line)).count();
        let passed = summaries > 0
            && decisions > 0
            && actions > 0
            && asked > 0
            && owner_counts.named == owners.len()
            && matches!(d1, "CLEAN" | "n/a")
            && stubs == 0
            && counts.stopped_early == 0
            && counts.note_prefix == 0
            && counts.stray == 0;
        let status = if passed { "PASS" } else { "FAIL" };
        println!(
            "| {} | {status} | {seconds:.2} | {summaries}/{decisions}/{actions}/{asked} | {}/{} | {}/{} | {asked}/{questions} | {d1} | {stubs} | {} | {}/{} |",
            fixture.id, owner_counts.strict, owners.len(), owner_counts.prose, owners.len(),
            counts.stopped_early, counts.note_prefix, counts.stray,
        );
        Ok((passed, seconds))
    }

    pub(super) fn run() -> Result<()> {
        let args = Args::parse();
        let (label, target) = if let Some(raw) = args.server.as_deref() {
            let mid = args
                .model_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .context("--model-id is required with --server")?;
            (
                mid.clone(),
                EvalTarget::Server(parse_loopback_server(raw)?, mid, !args.allow_thinking),
            )
        } else {
            let model = args
                .model
                .clone()
                .context("--model or --server is required")?;
            if model.extension().and_then(std::ffi::OsStr::to_str) != Some("gguf")
                || !model.is_file()
            {
                bail!("--model must identify an existing local GGUF file");
            }
            (
                model
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                EvalTarget::Local(model),
            )
        };
        let fixtures = load_fixtures(&args.fixtures_dir)?;
        println!("Model: {label}");
        println!("| Fixture | Result | Seconds | S/D/A/Q | Strict owners | Prose owners | Q | D1 | #398 | StoppedEarly | NOTE/stray |");
        println!("| --- | --- | ---: | --- | --- | --- | --- | --- | ---: | ---: | --- |");
        let (passed, secs) =
            fixtures
                .iter()
                .try_fold((0usize, 0.0f64), |(p, s), f| -> Result<_> {
                    let (ok, dt) = eval_meeting(f, &target)?;
                    Ok((p + usize::from(ok), s + dt))
                })?;
        if matches!(target, EvalTarget::Local(_)) {
            release_local_llm_model();
        }
        println!(
            "\nScore: {passed}/{} clean meetings ({:.2} s/meeting)",
            FIXTURE_IDS.len(),
            secs / FIXTURE_IDS.len() as f64
        );
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn line(kind: &str, text: &str, owner: Option<&str>) -> ScoredNoteLine {
            ScoredNoteLine {
                kind: kind.into(),
                text: text.into(),
                owner: owner.map(str::to_string),
                citations: vec![1],
                source: None,
            }
        }

        #[test]
        fn distinguishes_strict_and_prose_owners_without_partial_name_matches() {
            let lines = [
                line("action", "Build a mock.", Some("Victor")),
                line("action", "Sonia writes the fixture.", None),
                line("action", "Danielle verifies the fixture.", None),
                line("action", "Dana reviews the fixture.", Some("Dana")),
            ];
            let counts = score_owners(&lines, &["Victor", "Sonia", "Dan", "Dana"]);
            assert_eq!((counts.strict, counts.prose, counts.named), (2, 1, 3));
        }

        #[test]
        fn reports_reversals_and_arrow_stubs() {
            let clean = line("decision", "Run a pilot in Columbus and Tacoma.", None);
            let stale = line(
                "decision",
                "Use one overnight batch for all 12 depots.",
                None,
            );
            assert_eq!(d1_reversal("U1", &[clean.clone()]), "CLEAN");
            assert_eq!(d1_reversal("U1", &[clean, stale]), "STALE_KEPT");
            assert_eq!(
                d1_reversal("L1", &[line("decision", "Defer encryption to 2.5.", None)]),
                "CLEAN"
            );
            let mut counts = ReplyCounts::default();
            counts.observe("ACTION: -> | Draft fixture [S1]\nNOTE: Extra\nStray line");
            assert_eq!(
                (counts.arrow_stubs, counts.note_prefix, counts.stray),
                (1, 1, 1)
            );
            assert!(saved_stub(&line("action", "-> Draft fixture", None)));
        }

        #[test]
        fn counts_early_stops_in_synthetic_generator_errors() {
            struct Failing(Option<anyhow::Error>);
            impl NotesGenerator for Failing {
                fn generate(&mut self, _: &str) -> Result<String> {
                    Err(self.0.take().expect("one synthetic call"))
                }
            }

            let stopped = LocalLlmError::StoppedEarly;
            let text_only = anyhow::Error::msg(stopped.to_string());
            let typed = anyhow::Error::new(stopped).context("synthetic generator failure");
            for (error, expected) in [(typed, 1), (text_only, 0)] {
                let mut recorder = Recorder {
                    inner: Failing(Some(error)),
                    counts: ReplyCounts::default(),
                };
                assert!(recorder.generate("Synthetic prompt").is_err());
                assert_eq!(recorder.counts.stopped_early, expected);
            }
        }

        #[test]
        fn loopback_notes_generator_calls_mock_server_and_rejects_remote() {
            use std::io::{Read, Write};
            assert!(parse_loopback_server("https://example.invalid:1234").is_err());
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let p = "http";
            let url = format!("{p}://{}", listener.local_addr().unwrap());
            let handle = std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap();
                let body = r#"{"choices":[{"message":{"content":"SUMMARY: Ok [S1]"}}]}"#;
                s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
                String::from_utf8_lossy(&buf[..n]).into_owned()
            });
            let mut gen = LoopbackNotes::new(
                parse_loopback_server(&url).unwrap(),
                "stub-notes".into(),
                true,
            );
            assert_eq!(gen.generate("Transcript line").unwrap(), "SUMMARY: Ok [S1]");
            assert!(handle.join().unwrap().contains("\"enable_thinking\":false"));
        }
    }
}
