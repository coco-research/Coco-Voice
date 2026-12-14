use super::model_capabilities::{
    CapabilityProbe, CapabilityProber, Compatibility, GgufHeaderProber,
};
use crate::settings::{get_settings, update_settings};
use anyhow::Result;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use hf_hub::api::tokio::{ApiBuilder, CancellationToken, Progress};
use hf_hub::{Cache, Repo, RepoType};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use specta::Type;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tar::Archive;
use tauri::{AppHandle, Emitter, Manager};

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub enum EngineType {
    /// Any GGML/GGUF model loaded through transcribe-cpp (Whisper, Parakeet,
    /// Voxtral, Qwen3-ASR, Nemotron, …). The architecture is auto-detected from
    /// the file, so this one variant covers the whole transcribe-cpp family.
    TranscribeCpp,
    Parakeet,
    Moonshine,
    MoonshineStreaming,
    SenseVoice,
    GigaAM,
    Canary,
    Cohere,
    /// Local text generation via llama.cpp, for transcript cleanup. Never a
    /// speech engine.
    LlamaCpp,
}

impl EngineType {
    /// Whether this engine transcribes speech. Local cleanup models share the
    /// registry (for download and path lookup by id) but are not speech models.
    pub fn is_speech(&self) -> bool {
        !matches!(self, EngineType::LlamaCpp)
    }
}

/// Why a model download failed, so the UI can say what to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DownloadFailureCause {
    Network,
    DiskSpace,
    Checksum,
    Other,
}

/// Payload of the `model-download-failed` event.
#[derive(Debug, Clone, Serialize, Type)]
pub struct ModelDownloadFailed {
    pub model_id: String,
    pub error: String,
    pub cause: DownloadFailureCause,
}

/// The downloaded bytes do not match the catalog's SHA-256.
#[derive(Debug)]
struct ChecksumMismatch(String);

impl std::fmt::Display for ChecksumMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChecksumMismatch {}

/// Maps a download error to its cause by walking the error's source chain.
pub fn download_failure_cause(err: &anyhow::Error) -> DownloadFailureCause {
    cause_in(err.as_ref()).unwrap_or(DownloadFailureCause::Other)
}

fn cause_in(err: &(dyn std::error::Error + 'static)) -> Option<DownloadFailureCause> {
    let mut next = Some(err);
    while let Some(e) = next {
        if e.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::StorageFull)
        {
            return Some(DownloadFailureCause::DiskSpace);
        }
        if e.is::<ChecksumMismatch>() {
            return Some(DownloadFailureCause::Checksum);
        }
        if e.is::<reqwest::Error>() {
            return Some(DownloadFailureCause::Network);
        }
        match e.downcast_ref::<hf_hub::api::tokio::ApiError>() {
            // hf-hub depends on its own reqwest (0.12), a different type from ours
            // (0.13), so its request errors are matched by variant, not by type.
            Some(hf_hub::api::tokio::ApiError::RequestError(_)) => {
                return Some(DownloadFailureCause::Network);
            }
            // hf-hub boxes the last chunk error here without exposing it as a source.
            Some(hf_hub::api::tokio::ApiError::TooManyRetries(inner)) => {
                return cause_in(inner.as_ref());
            }
            _ => {}
        }
        next = e.source();
    }
    None
}

/// Where a model comes from and how Coco Voice obtains it — the routing discriminant
/// for downloading and on-disk resolution.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub enum ModelSource {
    /// Direct HTTP download from a URL (current blob.handy.computer hosting).
    Url {
        url: String,
        /// Expected SHA-256 for integrity verification; `None` skips it.
        sha256: Option<String>,
    },
    /// A file inside a Hugging Face Hub repo, fetched via hf-hub into the shared
    /// HF cache (so other tools reuse it). The file within the repo is
    /// [`ModelInfo::filename`].
    HuggingFace {
        repo_id: String,
        revision: String,
        /// Expected SHA-256 of that file. `None` skips verification.
        sha256: Option<String>,
    },
    /// Already present on disk — a user-provided custom model, or one discovered
    /// in a shared cache. Nothing to download.
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub filename: String,
    pub source: ModelSource,
    pub size_mb: u64,
    pub is_downloaded: bool,
    pub is_downloading: bool,
    pub partial_size: u64,
    pub is_directory: bool,
    pub engine_type: EngineType,
    pub accuracy_score: f32,        // 0.0 to 1.0, higher is more accurate
    pub speed_score: f32,           // 0.0 to 1.0, higher is faster
    pub supports_translation: bool, // Whether the model supports translating to English
    pub is_recommended: bool,       // Whether this is the recommended model for new users
    /// Set only when the model was measured best in the bundled benchmark
    /// records; this alone decides the "Recommended" tag in the UI.
    pub measured_best: Option<crate::catalog::measured::MeasuredReason>,
    pub supported_languages: Vec<String>, // Languages this model can transcribe
    pub supports_language_selection: bool, // Whether the user can explicitly pick a language
    pub is_custom: bool,                  // Whether this is a user-provided custom model
    pub supports_streaming: bool, // Whether this model supports live streaming preview (transcribe-cpp)
    pub supports_language_detection: bool, // Whether the model can auto-detect language (gates the "Auto" option)
}

const CHINESE_LANGUAGE_CODE: &str = "zh";

fn recognition_language(language: &str) -> &str {
    match language {
        "zh-Hans" | "zh-Hant" => CHINESE_LANGUAGE_CODE,
        other => other,
    }
}

/// The base code Coco Voice matches a language *intent* on: a tag's primary subtag,
/// with any BCP-47 region or script suffix dropped (`en-US` → `en`, `zh-CN` →
/// `zh`, `zh-Hant` → `zh`). Bare and three-letter codes (`haw`) pass through
/// unchanged. Lets a bare intent (`en`) match a model that advertises full
/// locales (`en-US`) without discarding the real code the engine needs.
fn base_language(language: &str) -> &str {
    match language.split_once('-') {
        Some((base, _)) => base,
        None => language,
    }
}

fn canonicalize_supported_languages(languages: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut canonical = Vec::with_capacity(languages.len());

    for language in languages {
        let language = recognition_language(&language).to_string();
        if seen.insert(language.clone()) {
            canonical.push(language);
        }
    }

    canonical
}

/// One downloadable quantization of a model. Mirrors a `files[]` entry in
/// `catalog.json`, so it deserializes straight from the catalog.
#[derive(Debug, Clone, Deserialize)]
pub struct QuantFile {
    pub filename: String,
    pub quant: String,
    pub size_bytes: u64,
}

/// Pick the default quant among `files`: the one whose `quant` matches
/// `default_quant`, else the first file. The single source of the "which file do
/// we surface" rule — shared by [`ModelDescriptor::default_file`] and the
/// catalog's id construction so the two can never drift.
pub(crate) fn default_quant_file<'a>(
    files: &'a [QuantFile],
    default_quant: Option<&str>,
) -> Option<&'a QuantFile> {
    files
        .iter()
        .find(|f| Some(f.quant.as_str()) == default_quant)
        .or_else(|| files.first())
}

/// Live, on-disk status — the half of [`ModelInfo`] that isn't part of the
/// static spec. Kept separate so a descriptor stays purely descriptive and
/// status can be recomputed without rebuilding it.
#[derive(Debug, Clone, Default)]
pub struct DiskStatus {
    pub is_downloaded: bool,
    pub is_downloading: bool,
    pub partial_size: u64,
}

/// The spec of a bundled catalog model: everything in `catalog.json` normalised
/// into one shape, rendered into the frontend-facing [`ModelInfo`] via
/// [`ModelDescriptor::to_model_info`] by combining it with a [`DiskStatus`].
/// (The catalog is the only producer that routes through this; the legacy table
/// and on-disk scans build `ModelInfo` directly.)
#[derive(Debug, Clone)]
pub struct ModelDescriptor {
    pub id: String,
    pub source: ModelSource,
    pub name: String,
    pub maker: String,
    pub country: String,
    pub description: String,
    pub engine_type: EngineType,
    pub caps: CapabilityProbe,
    /// Catalog `family` (`voxtral`, `parakeet`, …). `None` when the row omits it.
    #[cfg_attr(not(feature = "meetings"), allow(dead_code))]
    pub family: Option<String>,
    pub files: Vec<QuantFile>,
    pub default_quant: Option<String>,
    pub speed_score: f32,
    pub accuracy_score: f32,
    /// Editorial sort priority across the whole catalog (lower = higher). Drives
    /// list ordering; independent of `recommended`.
    pub recommended_rank: Option<u32>,
    /// Whether this is part of the small curated set shown to new users in
    /// onboarding (and badged "Recommended"). A model can be ranked for ordering
    /// without being in this set.
    pub recommended: bool,
}

impl ModelDescriptor {
    /// The quant we surface for download/size: the declared default, else the
    /// first file.
    fn default_file(&self) -> Option<&QuantFile> {
        default_quant_file(&self.files, self.default_quant.as_deref())
    }

    /// Render the frontend-facing [`ModelInfo`] by combining this spec with live
    /// disk `status`.
    pub fn to_model_info(&self, status: &DiskStatus) -> ModelInfo {
        let file = self.default_file();
        let languages =
            canonicalize_supported_languages(self.caps.languages.clone().unwrap_or_default());
        ModelInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            filename: file.map(|f| f.filename.clone()).unwrap_or_default(),
            source: self.source.clone(),
            size_mb: file.map(|f| f.size_bytes / (1024 * 1024)).unwrap_or(0),
            is_downloaded: status.is_downloaded,
            is_downloading: status.is_downloading,
            partial_size: status.partial_size,
            is_directory: false,
            engine_type: self.engine_type.clone(),
            accuracy_score: self.accuracy_score,
            speed_score: self.speed_score,
            supports_translation: self.caps.supports_translation.unwrap_or(false),
            is_recommended: self.recommended,
            measured_best: None,
            supports_language_selection: languages.len() > 1,
            supported_languages: languages,
            // Catalog models are always HF-sourced downloads, never user-dropped
            // custom files (those bypass the descriptor and set this directly).
            is_custom: false,
            supports_streaming: self.caps.supports_streaming.unwrap_or(false),
            supports_language_detection: self.caps.supports_language_detect.unwrap_or(false),
        }
    }
}

/// Resolve the user's persisted language *intent* (`"auto"` or a language code)
/// into the language a given model will actually use.
///
/// The canonical coercion used on every transcription path: computed at the
/// point of use and **never written back** to settings, so the user's last
/// explicit intent survives switching to an incompatible model and back.
///
/// Matching is base-aware ([`base_language`]) and returns the model's own
/// *concrete* code, so a bare intent (`en`) resolves to the exact string the
/// engine's prompt table expects (`en-US`) for models that advertise full
/// BCP-47 locales. Chinese *script* intents (`zh-Hans`/`zh-Hant`) are the sole
/// exception: they pass through unchanged so the downstream Simplified /
/// Traditional output conversion still fires (the engine path collapses them to
/// a plain Chinese code separately).
pub fn effective_language(
    intent: &str,
    supported_languages: &[String],
    supports_language_detection: bool,
) -> String {
    if supported_languages.is_empty() {
        return intent.to_string();
    }

    if intent != "auto" {
        if let Some(code) = supported_languages
            .iter()
            .find(|language| base_language(language) == base_language(intent))
        {
            if intent == "zh-Hans" || intent == "zh-Hant" {
                return intent.to_string();
            }
            return code.clone();
        }
    }

    if supports_language_detection {
        return "auto".to_string();
    }

    // Model can't auto-detect and the intent isn't usable: fall back to a
    // concrete language (prefer English) so we never hand the engine "auto".
    if let Some(en) = supported_languages
        .iter()
        .find(|language| base_language(language) == "en")
    {
        return en.clone();
    }
    recognition_language(&supported_languages[0]).to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct DownloadProgress {
    pub model_id: String,
    pub downloaded: u64,
    pub total: u64,
    pub percentage: f64,
}

/// Marker file name for a verified download. The lowercase hex SHA-256 of the
/// model id is injective, so distinct ids never share a marker file, and the
/// name stays a single path component inside the models directory.
fn verified_marker_name(model_id: &str) -> String {
    format!("{:x}.verified", Sha256::digest(model_id.as_bytes()))
}

/// Identity of the blob a hash was computed against. Recorded in the verified
/// marker and compared on later loads so an in-place overwrite or a retargeted
/// snapshot symlink does not stay "verified" without another hash.
#[derive(Clone, Debug)]
struct BlobStamp {
    /// Canonical path opened for the hash. Not re-resolved afterwards.
    canonical_path: String,
    len: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    /// `(dev, ino)` of that open file. `None` off unix.
    dev_ino: Option<(u64, u64)>,
}

fn blob_stamp(path: &Path, meta: &fs::Metadata) -> Result<BlobStamp> {
    let modified = meta.modified()?;
    // A pre-epoch mtime clamps to 0 rather than failing: write and compare go through here alike.
    let since_epoch = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    #[cfg(unix)]
    let dev_ino = {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let dev_ino = None;
    Ok(BlobStamp {
        canonical_path: path.to_string_lossy().into_owned(),
        len: meta.len(),
        mtime_secs: since_epoch.as_secs(),
        mtime_nanos: since_epoch.subsec_nanos(),
        dev_ino,
    })
}

/// Marker lines: hash, blob basename, canonical path, length, mtime seconds,
/// mtime nanos, then dev and ino on unix. The old two-line marker has none of
/// the identity fields, so it does not verify.
fn format_verified_marker(expected_hash: &str, blob_name: &str, stamp: &BlobStamp) -> String {
    let mut out = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        expected_hash.trim(),
        blob_name,
        stamp.canonical_path,
        stamp.len,
        stamp.mtime_secs,
        stamp.mtime_nanos,
    );
    if let Some((dev, ino)) = stamp.dev_ino {
        out.push_str(&format!("\n{dev}\n{ino}"));
    }
    out
}

fn verified_marker_body(expected_hash: &str, stamp: &BlobStamp) -> String {
    let blob_name = Path::new(&stamp.canonical_path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    format_verified_marker(expected_hash, &blob_name, stamp)
}

fn verified_marker_matches(marker: &str, expected_sha256: &str, current: &BlobStamp) -> bool {
    let mut lines = marker.lines().map(str::trim);
    let Some(hash) = lines.next() else {
        return false;
    };
    // Basename is recorded but is not sufficient: the canonical path is the check.
    if lines.next().is_none() {
        return false;
    }
    let Some(path) = lines.next() else {
        return false;
    };
    let Some(len) = lines.next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    let Some(mtime_secs) = lines.next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    let Some(mtime_nanos) = lines.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    if !hash.eq_ignore_ascii_case(expected_sha256.trim())
        || path != current.canonical_path
        || len != current.len
        || mtime_secs != current.mtime_secs
        || mtime_nanos != current.mtime_nanos
    {
        return false;
    }
    #[cfg(unix)]
    {
        let Some((cur_dev, cur_ino)) = current.dev_ino else {
            return false;
        };
        let Some(dev) = lines.next().and_then(|s| s.parse::<u64>().ok()) else {
            return false;
        };
        let Some(ino) = lines.next().and_then(|s| s.parse::<u64>().ok()) else {
            return false;
        };
        if dev != cur_dev || ino != cur_ino {
            return false;
        }
    }
    true
}

/// SHA-256 of the canonical file at `path` compared with `expected`.
///
/// `Ok(true)` is a match and `Ok(false)` is not. `Err` is an I/O failure, which
/// is not a mismatch. Nothing is deleted: a mismatched file in the shared
/// Hugging Face cache may belong to another tool, and the download replaces it.
fn sha256_matches(path: &Path, expected: &str) -> Result<bool> {
    Ok(sha256_check(path, expected)?.0)
}

/// Same read as [`sha256_matches`]: `(matches, stamp, digest)`.
/// The stamp is taken from the file that was hashed, not a later stat.
fn sha256_check(path: &Path, expected: &str) -> Result<(bool, BlobStamp, String)> {
    let canonical = fs::canonicalize(path)?;
    let (actual, stamp) = ModelManager::compute_sha256(&canonical)?;
    let matches = actual.eq_ignore_ascii_case(expected.trim());
    Ok((matches, stamp, actual))
}

/// Pure decision for "is this Hugging Face model downloaded". Without a catalog
/// hash a cached file is enough. With one, the marker must name that hash and the
/// snapshot must still resolve to the same canonical blob (path, length, mtime,
/// and on unix dev/ino). An old two-line marker does not count.
fn is_hf_downloaded_pure(
    file_exists: bool,
    marker_contents: Option<&str>,
    expected_sha256: Option<&str>,
    current: Option<&BlobStamp>,
) -> bool {
    if !file_exists {
        return false;
    }
    let Some(expected) = expected_sha256 else {
        return true;
    };
    match (marker_contents, current) {
        (Some(marker), Some(stamp)) => verified_marker_matches(marker, expected, stamp),
        _ => false,
    }
}

/// Canonical path plus current length, mtime, and dev/ino. Does not hash.
fn snapshot_blob_stamp(snapshot: &Path) -> Option<BlobStamp> {
    let canonical = fs::canonicalize(snapshot).ok()?;
    let meta = fs::metadata(&canonical).ok()?;
    blob_stamp(&canonical, &meta).ok()
}

/// Cache discovery must not resurrect a repo the catalog dropped.
fn discovery_skips_hf_repo(withheld: bool, pin_rejected: bool) -> bool {
    withheld || pin_rejected
}

fn hf_repo_excluded_from_discovery(repo_id: &str) -> bool {
    discovery_skips_hf_repo(
        crate::catalog::repo_withheld(repo_id),
        crate::catalog::repo_pin_rejected(repo_id),
    )
}

/// Hold matches the model id, so a blob.handy.computer file and a Hugging Face
/// file with the same id are both covered. Registry ids are `{repo}/{file}`,
/// so a Hugging Face source is also matched on its repo id.
fn held_model(model_id: &str, source: &ModelSource, hold_ids: &[&str]) -> bool {
    if crate::catalog::id_on_hold(model_id, hold_ids) {
        return true;
    }
    matches!(
        source,
        ModelSource::HuggingFace { repo_id, .. } if crate::catalog::id_on_hold(repo_id, hold_ids)
    )
}

/// One Hugging Face file to fetch. Not a list: a miss is an error in the caller.
#[derive(Debug, PartialEq, Eq)]
struct HfFetchTarget {
    repo_id: String,
    revision: String,
    filename: String,
}

fn hf_fetch_target(model: &ModelInfo) -> Option<HfFetchTarget> {
    match &model.source {
        ModelSource::HuggingFace {
            repo_id, revision, ..
        } => Some(HfFetchTarget {
            repo_id: repo_id.clone(),
            revision: revision.clone(),
            filename: model.filename.clone(),
        }),
        ModelSource::Url { .. } | ModelSource::Local => None,
    }
}

/// Resolve a Hugging Face model file in the shared HF cache, if already present.
/// Uses hf-hub's stock location (HF_HOME or ~/.cache/huggingface/hub) so
/// downloads are shared with other tools.
///
/// hf-hub resolves through `refs/<revision>`. Catalog revisions are pinned
/// 40-hex commits, and a shared cache can hold `snapshots/<commit>/<file>`
/// (usually a symlink to `blobs/<sha>`) without that ref file. Then the
/// snapshot path is the file.
fn hf_cached_path(repo_id: &str, revision: &str, filename: &str) -> Option<PathBuf> {
    hf_cached_path_in(&Cache::from_env(), repo_id, revision, filename)
}

fn hf_cached_path_in(
    cache: &Cache,
    repo_id: &str,
    revision: &str,
    filename: &str,
) -> Option<PathBuf> {
    let hit = cache
        .repo(Repo::with_revision(
            repo_id.to_string(),
            RepoType::Model,
            revision.to_string(),
        ))
        .get(filename);
    if hit.is_some() {
        return hit;
    }
    hf_commit_snapshot(cache.path(), repo_id, revision, filename)
}

/// A relative path of normal segments. Empty, absolute, or `..` is rejected so
/// a cache join cannot leave `cache_root`.
fn is_plain_relative(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let path = Path::new(value);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

/// A catalog revision is a 40-hex commit. A branch name such as `main` is not
/// one, so it stays unresolved here (hf-hub resolves those through `refs/`).
fn is_pinned_revision(revision: &str) -> bool {
    revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `snapshots/<revision>/<filename>` under `cache_root` when `revision` is a
/// pinned commit, whether or not the file is there yet. `repo_id` and
/// `filename` must be plain relative paths.
fn hf_snapshot_path(
    cache_root: &Path,
    repo_id: &str,
    revision: &str,
    filename: &str,
) -> Option<PathBuf> {
    if !is_plain_relative(repo_id) || !is_plain_relative(filename) {
        return None;
    }
    if !is_pinned_revision(revision) {
        return None;
    }
    Some(
        cache_root
            .join(format!("models--{}", repo_id.replace('/', "--")))
            .join("snapshots")
            .join(revision)
            .join(filename),
    )
}

/// Returns [`hf_snapshot_path`] when that file is already there, else `None`.
fn hf_commit_snapshot(
    cache_root: &Path,
    repo_id: &str,
    revision: &str,
    filename: &str,
) -> Option<PathBuf> {
    let path = hf_snapshot_path(cache_root, repo_id, revision, filename)?;
    // `is_file` follows the snapshot symlink to the blob.
    path.is_file().then_some(path)
}

/// Repo a model id names, i.e. `{repo}/{filename}`. Catalog rows keep
/// `handy-computer/<repo>` as their id even after `source_repo` retargets the
/// download to another repo, so this is where an older download landed.
fn repo_from_model_id<'a>(model_id: &'a str, filename: &str) -> Option<&'a str> {
    let repo = model_id.strip_suffix(filename)?.strip_suffix('/')?;
    is_plain_relative(repo).then_some(repo)
}

/// Every `snapshots/<any>/<filename>` under `repo_id`'s cache folder.
fn hf_snapshot_candidates(cache_root: &Path, repo_id: &str, filename: &str) -> Vec<PathBuf> {
    if !is_plain_relative(repo_id) || !is_plain_relative(filename) {
        return Vec::new();
    }
    let snapshots = cache_root
        .join(format!("models--{}", repo_id.replace('/', "--")))
        .join("snapshots");
    let Ok(entries) = fs::read_dir(&snapshots) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path().join(filename))
        .filter(|path| path.is_file())
        .collect();
    found.sort();
    found
}

/// Pure lexical path normalization (resolves `.` and `..` without touching the filesystem
/// or following symlinks).
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Remove a single file or symlink entry without following it.
///
/// On Windows, directory symlinks require `fs::remove_dir` rather than `fs::remove_file`,
/// whereas Unix unlinks any symlink via `fs::remove_file`.
// ponytail: ceiling = single-user local HF cache with no concurrent process swapping the
// target path between symlink_metadata and remove_file/remove_dir; upgrade path = OS-level
// unlinkat(dirfd, name, 0).
fn remove_entry_no_follow(path: &Path, file_type: &fs::FileType) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if file_type.is_symlink_dir() {
            return fs::remove_dir(path);
        }
    }
    let _ = file_type;
    fs::remove_file(path)
}

/// Locate `(snapshot_dir, snapshots_dir, repo_dir)` structurally from a cached
/// snapshot file path (`<cache>/models--<org>--<repo>/snapshots/<rev>/<file>`).
fn find_hf_snapshot_layout(cached_file: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
    for snapshot_dir in cached_file.ancestors().skip(1) {
        let snapshots_dir = snapshot_dir.parent()?;
        if snapshots_dir.file_name() != Some(OsStr::new("snapshots")) {
            continue;
        }
        let repo_dir = snapshots_dir.parent()?;
        if repo_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("models--"))
        {
            return Some((
                snapshot_dir.to_path_buf(),
                snapshots_dir.to_path_buf(),
                repo_dir.to_path_buf(),
            ));
        }
    }
    None
}

/// Regular blob files directly inside `<repo_dir>/blobs` (never following symlinks).
struct RepoBlobsIndex {
    canon: PathBuf,
    lexical: PathBuf,
    regular_files: HashSet<OsString>,
    #[cfg(unix)]
    inode_to_name: HashMap<(u64, u64), OsString>,
}

impl RepoBlobsIndex {
    fn open(repo_dir: &Path, repo_canon: &Path) -> Option<Self> {
        let blobs_dir = repo_dir.join("blobs");
        let meta = fs::symlink_metadata(&blobs_dir).ok()?;
        if !meta.file_type().is_dir() {
            return None;
        }
        let canon = fs::canonicalize(&blobs_dir).ok()?;
        if !canon.starts_with(repo_canon) {
            return None;
        }
        let lexical = normalize_lexical(&blobs_dir);
        let mut regular_files = HashSet::new();
        #[cfg(unix)]
        let mut inode_to_name = HashMap::new();

        if let Ok(entries) = fs::read_dir(&canon) {
            for entry in entries.flatten() {
                let Ok(entry_meta) = fs::symlink_metadata(entry.path()) else {
                    continue;
                };
                if !entry_meta.file_type().is_file() {
                    continue;
                }
                let name = entry.file_name();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    inode_to_name.insert((entry_meta.dev(), entry_meta.ino()), name.clone());
                }
                regular_files.insert(name);
            }
        }

        Some(Self {
            canon,
            lexical,
            regular_files,
            #[cfg(unix)]
            inode_to_name,
        })
    }

    fn resolve_symlink_target(&self, dir_canon: &Path, raw_target: &Path) -> Option<OsString> {
        let lexical = if raw_target.is_absolute() {
            normalize_lexical(raw_target)
        } else {
            normalize_lexical(&dir_canon.join(raw_target))
        };
        let parent = lexical.parent()?;
        if parent != self.canon.as_path() && parent != self.lexical.as_path() {
            return None;
        }
        let name = lexical.file_name()?;
        self.regular_files
            .contains(name)
            .then(|| name.to_os_string())
    }
}

enum EntryBlobRef {
    /// Entry resolves cleanly to a regular blob file directly inside `<repo>/blobs`.
    Blob(OsString),
    /// Non-symlink entry that does not reference any repo blob.
    NotABlob,
    /// Unreadable symlink or symlink not directly resolving to a regular blob inside
    /// `<repo>/blobs` (e.g. symlinked subdirectory, multi-hop link, external or dangling link).
    Unaccountable,
}

fn classify_entry_blob_ref(
    path: &Path,
    dir_canon: &Path,
    meta: &fs::Metadata,
    blobs: &RepoBlobsIndex,
) -> EntryBlobRef {
    let ft = meta.file_type();
    if ft.is_symlink() {
        let Ok(raw_target) = fs::read_link(path) else {
            return EntryBlobRef::Unaccountable;
        };
        match blobs.resolve_symlink_target(dir_canon, &raw_target) {
            Some(blob_name) => EntryBlobRef::Blob(blob_name),
            None => EntryBlobRef::Unaccountable,
        }
    } else if ft.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Some(blob_name) = blobs.inode_to_name.get(&(meta.dev(), meta.ino())) {
                return EntryBlobRef::Blob(blob_name.clone());
            }
        }
        EntryBlobRef::NotABlob
    } else {
        EntryBlobRef::NotABlob
    }
}

/// Collect blob filenames in `blobs` referenced by entries under `dir` (recursing only
/// into real directories and resolving symlinks lexically without ever following a link
/// outside `<repo>/blobs`).
///
/// Returns `true` if any unreadable entry or unresolved symlink (e.g. a symlinked
/// subdirectory, multi-hop symlink, or dangling link) was encountered, signaling callers
/// to treat blobs conservatively as potentially shared.
// ponytail: ceiling = single-user local HF cache with no concurrent process replacing a
// real directory with a symlink between symlink_metadata and read_dir; upgrade path =
// OS-level directory-fd traversal (openat O_NOFOLLOW | O_DIRECTORY).
fn collect_snapshot_blob_refs(
    dir: &Path,
    dir_canon: &Path,
    blobs: &RepoBlobsIndex,
    out: &mut HashSet<OsString>,
) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    let mut unaccountable = false;
    for entry in entries {
        let Ok(entry) = entry else {
            unaccountable = true;
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            unaccountable = true;
            continue;
        };
        let ft = meta.file_type();
        // `FileType::is_dir()` is false for all symlinks, including Windows directory symlinks.
        if ft.is_dir() {
            if collect_snapshot_blob_refs(&path, &dir_canon.join(entry.file_name()), blobs, out) {
                unaccountable = true;
            }
        } else {
            match classify_entry_blob_ref(&path, dir_canon, &meta, blobs) {
                EntryBlobRef::Blob(blob_name) => {
                    out.insert(blob_name);
                }
                EntryBlobRef::NotABlob => {}
                EntryBlobRef::Unaccountable => {
                    unaccountable = true;
                }
            }
        }
    }
    unaccountable
}

/// Remove regular ref files under `<repo>/refs` whose trimmed content equals `deleted_rev`.
/// Never follows symlinks and never touches refs pointing to other revisions or foreign files.
// ponytail: ceiling = single-user local HF cache with no concurrent process replacing a
// refs subdirectory with a symlink between symlink_metadata and read_dir; upgrade path =
// OS-level directory-fd traversal (openat O_NOFOLLOW | O_DIRECTORY).
fn cleanup_dangling_refs(dir: &Path, deleted_rev: &str) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(entry_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        // `FileType::is_dir()` is false for all symlinks, including Windows directory symlinks.
        if entry_meta.file_type().is_dir() {
            cleanup_dangling_refs(&path, deleted_rev);
            let _ = fs::remove_dir(&path);
        } else if entry_meta.file_type().is_file() {
            if let Ok(content) = fs::read_to_string(&path) {
                if content.trim() == deleted_rev {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
}

/// Delete only the single cached file `snapshots/<rev>/<filename>` for `(repo_id, revision, filename)`
/// and its regular blob in `<repo>/blobs` if no remaining entry in any snapshot (including the rest
/// of `<rev>`) references it. Preserves sibling files in the same revision, other snapshots, shared
/// blobs, foreign files, and never follows symlinks outside the cache root.
fn delete_hf_cached_file(
    cache: &Cache,
    repo_id: &str,
    revision: &str,
    filename: &str,
) -> Result<bool> {
    let Some(cached_file) = hf_cached_path_in(cache, repo_id, revision, filename) else {
        return Ok(false);
    };
    let Some((snapshot_dir, snapshots_dir, repo_dir)) = find_hf_snapshot_layout(&cached_file)
    else {
        warn!(
            "Skipping HF cache delete: unexpected snapshot layout for {:?}",
            cached_file
        );
        return Ok(false);
    };

    let Ok(cache_root_canon) = fs::canonicalize(cache.path()) else {
        warn!(
            "Skipping HF cache delete: failed to canonicalize cache root {:?}",
            cache.path()
        );
        return Ok(false);
    };
    if !fs::symlink_metadata(&repo_dir).is_ok_and(|m| m.file_type().is_dir()) {
        warn!(
            "Skipping HF cache delete: repo path is not a real directory {:?}",
            repo_dir
        );
        return Ok(false);
    }
    let Ok(repo_canon) = fs::canonicalize(&repo_dir) else {
        warn!(
            "Skipping HF cache delete: failed to canonicalize repo dir {:?}",
            repo_dir
        );
        return Ok(false);
    };
    if !repo_canon.starts_with(&cache_root_canon) {
        warn!(
            "Skipping HF cache delete: repo dir {:?} resolves outside cache root",
            repo_dir
        );
        return Ok(false);
    }

    if !fs::symlink_metadata(&snapshots_dir).is_ok_and(|m| m.file_type().is_dir()) {
        warn!(
            "Skipping HF cache delete: snapshots path is not a real directory {:?}",
            snapshots_dir
        );
        return Ok(false);
    }
    let Ok(snapshots_canon) = fs::canonicalize(&snapshots_dir) else {
        warn!(
            "Skipping HF cache delete: failed to canonicalize snapshots dir {:?}",
            snapshots_dir
        );
        return Ok(false);
    };
    if !snapshots_canon.starts_with(&repo_canon) {
        warn!(
            "Skipping HF cache delete: snapshots dir {:?} resolves outside repo dir",
            snapshots_dir
        );
        return Ok(false);
    }

    let snap_meta = match fs::symlink_metadata(&snapshot_dir) {
        Ok(m) => m,
        Err(err) => {
            warn!(
                "Skipping HF cache delete: failed to stat snapshot {:?}: {}",
                snapshot_dir, err
            );
            return Ok(false);
        }
    };
    if snap_meta.file_type().is_symlink() {
        warn!(
            "Skipping HF cache delete (deleted=0): snapshot dir {:?} is a symlink; leaving it in place to protect other cached files",
            snapshot_dir
        );
        return Ok(false);
    }
    if !snap_meta.file_type().is_dir() {
        warn!(
            "Skipping HF cache delete: snapshot path is not a directory {:?}",
            snapshot_dir
        );
        return Ok(false);
    }
    let Ok(snapshot_canon) = fs::canonicalize(&snapshot_dir) else {
        warn!(
            "Skipping HF cache delete: failed to canonicalize snapshot dir {:?}",
            snapshot_dir
        );
        return Ok(false);
    };
    if !snapshot_canon.starts_with(&snapshots_canon) {
        warn!(
            "Skipping HF cache delete: snapshot dir {:?} resolves outside snapshots dir",
            snapshot_dir
        );
        return Ok(false);
    }

    let Some(our_rev_name) = snapshot_dir.file_name().map(OsStr::to_os_string) else {
        warn!(
            "Skipping HF cache delete: missing revision directory name for {:?}",
            snapshot_dir
        );
        return Ok(false);
    };

    let Ok(rel_file) = cached_file.strip_prefix(&snapshot_dir) else {
        warn!(
            "Skipping HF cache delete: cached file {:?} is not under snapshot dir {:?}",
            cached_file, snapshot_dir
        );
        return Ok(false);
    };
    let Some(file_parent) = cached_file.parent() else {
        warn!(
            "Skipping HF cache delete: cached file {:?} has no parent directory",
            cached_file
        );
        return Ok(false);
    };

    // Walk every intermediate directory between snapshot_dir and cached_file so a symlinked
    // subdirectory can never redirect file removal outside snapshot_dir.
    let mut cur_dir = snapshot_dir.clone();
    let mut cur_dir_canon = snapshot_canon.clone();
    if let Some(rel_parent) = rel_file.parent() {
        for comp in rel_parent.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(seg) => {
                    cur_dir.push(seg);
                    let Ok(meta) = fs::symlink_metadata(&cur_dir) else {
                        warn!(
                            "Skipping HF cache delete: failed to stat parent dir {:?}",
                            cur_dir
                        );
                        return Ok(false);
                    };
                    if !meta.file_type().is_dir() {
                        warn!(
                            "Skipping HF cache delete (deleted=0): intermediate path {:?} is not a real directory",
                            cur_dir
                        );
                        return Ok(false);
                    }
                    let Ok(next_canon) = fs::canonicalize(&cur_dir) else {
                        warn!(
                            "Skipping HF cache delete: failed to canonicalize parent dir {:?}",
                            cur_dir
                        );
                        return Ok(false);
                    };
                    if !next_canon.starts_with(&cur_dir_canon) {
                        warn!(
                            "Skipping HF cache delete: parent dir {:?} resolves outside snapshot dir",
                            cur_dir
                        );
                        return Ok(false);
                    }
                    cur_dir_canon = next_canon;
                }
                _ => {
                    warn!(
                        "Skipping HF cache delete: non-plain relative path {:?} under {:?}",
                        rel_file, snapshot_dir
                    );
                    return Ok(false);
                }
            }
        }
    }

    let entry_meta = match fs::symlink_metadata(&cached_file) {
        Ok(m) => m,
        Err(err) => {
            warn!(
                "Skipping HF cache delete: failed to stat cached file {:?}: {}",
                cached_file, err
            );
            return Ok(false);
        }
    };
    let entry_ft = entry_meta.file_type();
    if entry_ft.is_dir() {
        warn!(
            "Skipping HF cache delete (deleted=0): target {:?} is a directory",
            cached_file
        );
        return Ok(false);
    }

    let blobs_index = RepoBlobsIndex::open(&repo_dir, &repo_canon);
    let target_blob = blobs_index.as_ref().and_then(|blobs| {
        match classify_entry_blob_ref(&cached_file, &cur_dir_canon, &entry_meta, blobs) {
            EntryBlobRef::Blob(blob_name) => Some(blob_name),
            EntryBlobRef::NotABlob | EntryBlobRef::Unaccountable => None,
        }
    });

    info!("Deleting HF cached model file at: {:?}", cached_file);
    remove_entry_no_follow(&cached_file, &entry_ft)?;

    // Delete the target blob only if no remaining entry across all snapshots (including the
    // rest of our own revision directory) references it, and no entry was unaccountable.
    if let (Some(ref blobs), Some(ref blob_name)) = (&blobs_index, &target_blob) {
        let mut referenced_blobs = HashSet::new();
        let mut unaccountable = false;
        match fs::read_dir(&snapshots_dir) {
            Ok(entries) => {
                for entry in entries {
                    let Ok(entry) = entry else {
                        unaccountable = true;
                        break;
                    };
                    let name = entry.file_name();
                    let snap_path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&snap_path) else {
                        unaccountable = true;
                        break;
                    };
                    if meta.file_type().is_symlink() {
                        // Conservatively preserve the blob if any snapshot entry is a symlink
                        // we refuse to follow.
                        unaccountable = true;
                        break;
                    }
                    if !meta.file_type().is_dir() {
                        continue;
                    }
                    if collect_snapshot_blob_refs(
                        &snap_path,
                        &snapshots_canon.join(&name),
                        blobs,
                        &mut referenced_blobs,
                    ) {
                        // Conservatively preserve the blob if any snapshot contains unreadable
                        // entries or unresolved symlinks (e.g. a symlinked subdir or multi-hop link).
                        unaccountable = true;
                        break;
                    }
                }
            }
            Err(_) => {
                unaccountable = true;
            }
        }

        if !unaccountable && !referenced_blobs.contains(blob_name) {
            let blob_path = blobs.canon.join(blob_name);
            if fs::symlink_metadata(&blob_path).is_ok_and(|m| m.file_type().is_file()) {
                if let Err(err) = fs::remove_file(&blob_path) {
                    warn!(
                        "Failed to remove unreferenced HF cache blob at {:?}: {}",
                        blob_path, err
                    );
                }
            }
        }
    }

    // Tidy empty intermediate subdirectories bottom-up up to snapshot_dir using remove_dir only.
    let mut parent = file_parent;
    while parent != snapshot_dir.as_path() && parent.starts_with(&snapshot_dir) {
        if fs::remove_dir(parent).is_err() {
            break;
        }
        let Some(next) = parent.parent() else {
            break;
        };
        parent = next;
    }

    // Clean refs pointing at <rev> and tidy empty repo dirs only when snapshot_dir itself is gone.
    if fs::remove_dir(&snapshot_dir).is_ok() {
        if let Some(rev_str) = our_rev_name.to_str() {
            cleanup_dangling_refs(&repo_dir.join("refs"), rev_str);
        }
        // Tidy empty directories only; remove_dir refuses non-empty dirs so other
        // snapshots, shared blobs, refs, and foreign files stay untouched.
        let _ = fs::remove_dir(&snapshots_dir);
        let _ = fs::remove_dir(repo_dir.join("blobs"));
        let _ = fs::remove_dir(repo_dir.join("refs"));
        let _ = fs::remove_dir(&repo_dir);
    }

    Ok(true)
}

/// Hard-link `source` to `dest`, creating parents. A copy is the fallback for a
/// filesystem that cannot link.
fn link_or_copy(source: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::hard_link(source, dest).is_ok() {
        return Ok(());
    }
    // Copy beside the target, then rename, so no reader ever sees a partial file.
    let tmp = dest.with_extension("recovery-tmp");
    if let Err(e) = fs::copy(source, &tmp).and_then(|_| fs::rename(&tmp, dest)) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Stamp for a just-adopted snapshot. A hard link shares the inode of the file
/// that was hashed, so its identity is the same and nothing is hashed again. A
/// copy gets one hash of its own.
fn adopted_blob_stamp(dest: &Path, hashed: &BlobStamp, expected: &str) -> Option<BlobStamp> {
    let current = snapshot_blob_stamp(dest)?;
    if current.dev_ino.is_some()
        && current.dev_ino == hashed.dev_ino
        && current.len == hashed.len
        && current.mtime_secs == hashed.mtime_secs
        && current.mtime_nanos == hashed.mtime_nanos
    {
        return Some(current);
    }
    let Ok((true, stamp, _)) = sha256_check(dest, expected) else {
        return None;
    };
    Some(stamp)
}

/// Offline recovery for a file the fast check calls "not downloaded". No
/// network. Returns the stamp of the file now sitting at the pinned snapshot.
///
/// (a) and (c): the pinned snapshot is absent, but the shared cache may already
/// hold the same bytes under another snapshot of the download repo, or of the
/// repo the catalog id names when `source_repo` retargeted the download. Each
/// candidate is hashed once; the first match is hard-linked (copied when a link
/// fails) into the pinned snapshot. A candidate that does not match is left
/// where it is.
///
/// (b): the file is already at the pinned snapshot without a marker. It is
/// hashed once here, and a match is what the caller records.
fn recover_pinned_snapshot(
    cache_root: &Path,
    repo_id: &str,
    revision: &str,
    filename: &str,
    catalog_repo: Option<&str>,
    expected: &str,
) -> Option<BlobStamp> {
    let pinned = hf_snapshot_path(cache_root, repo_id, revision, filename)?;
    // (b) Already at the pinned path: verify once, adopt nothing.
    if pinned.is_file() {
        return match sha256_check(&pinned, expected) {
            Ok((true, stamp, _)) => Some(stamp),
            _ => None,
        };
    }
    // A directory or a dangling link is not ours to replace.
    if fs::symlink_metadata(&pinned).is_ok() {
        return None;
    }
    let mut repos = vec![repo_id];
    if let Some(other) = catalog_repo.filter(|repo| *repo != repo_id) {
        repos.push(other);
    }
    for repo in repos {
        for candidate in hf_snapshot_candidates(cache_root, repo, filename) {
            let Ok((true, stamp, _)) = sha256_check(&candidate, expected) else {
                continue; // a mismatch is never adopted and never deleted
            };
            if link_or_copy(Path::new(&stamp.canonical_path), &pinned).is_err() {
                continue;
            }
            match adopted_blob_stamp(&pinned, &stamp, expected) {
                Some(stamp) => return Some(stamp),
                None => {
                    let _ = fs::remove_file(&pinned); // not the bytes we hashed
                }
            }
        }
    }
    None
}

/// Friendly name advertised by GGUF metadata, if present. Empty strings are not
/// useful display names, so callers can keep their filename/repo fallback.
fn probed_display_name(probe: &CapabilityProbe) -> Option<String> {
    probe
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// Capability fields for a locally-discovered on-disk model, derived from its
/// GGUF header probe. Anything without readable GGUF metadata — a legacy `.bin`
/// file, or a header that simply omits a key — collapses to "no advertised
/// capability"; transcribe-cpp still reconciles the real values at load time.
/// Shared by both local discovery paths (custom models dir + HF cache) so they
/// surface capabilities identically.
struct LocalCaps {
    supports_streaming: bool,
    supports_translation: bool,
    supports_language_selection: bool,
    supports_language_detection: bool,
    supported_languages: Vec<String>,
}

fn local_caps(probe: &CapabilityProbe) -> LocalCaps {
    let languages = canonicalize_supported_languages(probe.languages.clone().unwrap_or_default());
    LocalCaps {
        supports_streaming: probe.supports_streaming.unwrap_or(false),
        supports_translation: probe.supports_translation.unwrap_or(false),
        // Only offer a language picker when there's more than one to choose.
        supports_language_selection: languages.len() > 1,
        supports_language_detection: probe.supports_language_detect.unwrap_or(false),
        supported_languages: languages,
    }
}

/// Bridges hf-hub's async download progress to Coco Voice's `model-download-progress`
/// event. hf-hub clones the reporter, so shared state lives behind an `Arc`.
#[derive(Clone)]
struct HfDownloadProgress {
    app_handle: AppHandle,
    model_id: String,
    state: Arc<Mutex<HfProgressState>>,
}

struct HfProgressState {
    total: u64,
    downloaded: u64,
    last_emit: Instant,
}

impl HfDownloadProgress {
    fn new(app_handle: AppHandle, model_id: String) -> Self {
        Self {
            app_handle,
            model_id,
            state: Arc::new(Mutex::new(HfProgressState {
                total: 0,
                downloaded: 0,
                last_emit: Instant::now(),
            })),
        }
    }

    fn emit(&self, downloaded: u64, total: u64) {
        let percentage = if total > 0 {
            (downloaded as f64 / total as f64) * 100.0
        } else {
            0.0
        };
        let _ = self.app_handle.emit(
            "model-download-progress",
            &DownloadProgress {
                model_id: self.model_id.clone(),
                downloaded,
                total,
                percentage,
            },
        );
    }
}

impl Progress for HfDownloadProgress {
    async fn init(&mut self, size: usize, _filename: &str) {
        {
            let mut st = self.state.lock().unwrap();
            st.total = size as u64;
            st.downloaded = 0;
            st.last_emit = Instant::now();
        }
        self.emit(0, size as u64);
    }

    async fn update(&mut self, size: usize) {
        let (downloaded, total, emit) = {
            let mut st = self.state.lock().unwrap();
            st.downloaded = st.downloaded.saturating_add(size as u64);
            let now = Instant::now();
            // Throttle to ~10 updates/sec, but always emit the final byte.
            let emit = now.duration_since(st.last_emit) >= Duration::from_millis(100)
                || (st.total > 0 && st.downloaded >= st.total);
            if emit {
                st.last_emit = now;
            }
            (st.downloaded, st.total, emit)
        };
        if emit {
            self.emit(downloaded, total);
        }
    }

    async fn finish(&mut self) {
        let total = {
            let st = self.state.lock().unwrap();
            st.total.max(st.downloaded)
        };
        self.emit(total, total);
    }
}

/// RAII guard that clears the `is_rescanning` single-flight flag on drop, so the
/// slot is released on every exit path (including early returns and `?`).
struct RescanGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for RescanGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// One in-flight download. `generation` is unique per start, so a finished task
/// can tell its own slot from a newer download of the same model id.
struct DownloadCancel {
    generation: u64,
    token: CancellationToken,
}

/// Removes `model_id` only when the stored generation is still `generation`.
/// A stale cleanup must leave the newer token in place. Returns whether this
/// generation owned the slot; only then should the caller clear `is_downloading`.
fn release_download_cancel(
    slots: &mut HashMap<String, DownloadCancel>,
    model_id: &str,
    generation: u64,
) -> bool {
    match slots.get(model_id) {
        Some(slot) if slot.generation == generation => {
            slots.remove(model_id);
            true
        }
        _ => false,
    }
}

/// Disk refresh may clear `is_downloading` only when this model has no live
/// cancel token. Another model's in-flight download stays busy.
fn refreshed_is_downloading(current: bool, has_live_cancel: bool) -> bool {
    if has_live_cancel {
        current
    } else {
        false
    }
}

/// Drop the cancel slot for `generation` and, only when it still owns the slot,
/// clear `is_downloading`. A newer download of the same model is left alone.
fn release_owned_download(
    models: &Mutex<HashMap<String, ModelInfo>>,
    slots: &Mutex<HashMap<String, DownloadCancel>>,
    model_id: &str,
    generation: u64,
) -> bool {
    let owned = {
        let mut slots = slots.lock().unwrap();
        release_download_cancel(&mut slots, model_id, generation)
    };
    if owned {
        if let Some(model) = models.lock().unwrap().get_mut(model_id) {
            model.is_downloading = false;
        }
    }
    owned
}

/// RAII guard that cleans up download state (`is_downloading` flag and cancel flag)
/// when dropped, unless explicitly disarmed. This ensures consistent cleanup on
/// every error path without requiring manual cleanup at each `?` or `return Err`.
/// The guard remembers the generation it registered and removes the map entry
/// only when that generation is still stored.
struct DownloadCleanup<'a> {
    available_models: &'a Mutex<HashMap<String, ModelInfo>>,
    cancel_flags: &'a Arc<Mutex<HashMap<String, DownloadCancel>>>,
    model_id: String,
    generation: u64,
    disarmed: bool,
}

impl<'a> Drop for DownloadCleanup<'a> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        release_owned_download(
            self.available_models,
            self.cancel_flags,
            &self.model_id,
            self.generation,
        );
    }
}

/// Production always stores the handle. Meeting tests build a manager that
/// never reads it, so the slot can be empty there.
struct AppSlot(Option<AppHandle>);

impl std::ops::Deref for AppSlot {
    type Target = AppHandle;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("model manager has no app handle")
    }
}

#[cfg(test)]
impl AppSlot {
    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) -> tauri::Result<()> {
        match &self.0 {
            Some(handle) => handle.emit(event, payload),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
impl ModelManager {
    pub(crate) fn for_test_in_dir(models_dir: PathBuf, models: HashMap<String, ModelInfo>) -> Self {
        Self {
            app_handle: AppSlot(None),
            models_dir,
            available_models: Mutex::new(models),
            cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            next_download_generation: AtomicU64::new(1),
            extracting_models: Arc::new(Mutex::new(HashSet::new())),
            is_rescanning: Arc::new(AtomicBool::new(false)),
            recovery_attempted: Mutex::new(HashSet::new()),
            hf_cache_root: None,
        }
    }

    pub(crate) fn for_test_in_dir_with_hf_cache(
        models_dir: PathBuf,
        hf_cache_root: PathBuf,
        models: HashMap<String, ModelInfo>,
    ) -> Self {
        Self {
            hf_cache_root: Some(hf_cache_root),
            ..Self::for_test_in_dir(models_dir, models)
        }
    }
}

pub struct ModelManager {
    app_handle: AppSlot,
    models_dir: PathBuf,
    available_models: Mutex<HashMap<String, ModelInfo>>,
    cancel_flags: Arc<Mutex<HashMap<String, DownloadCancel>>>,
    /// Monotonic id handed to each download so cleanup removes only that slot.
    next_download_generation: AtomicU64,
    extracting_models: Arc<Mutex<HashSet<String>>>,
    /// Single-flight guard for [`Self::rescan_local_models`] so concurrent
    /// refresh requests coalesce instead of scanning the disk in parallel.
    is_rescanning: Arc<AtomicBool>,
    /// Model ids that already spent their one offline recovery attempt, so a
    /// hash that did not match is not re-read on every status refresh.
    recovery_attempted: Mutex<HashSet<String>>,
    #[cfg(test)]
    hf_cache_root: Option<PathBuf>,
}

/// The hard-coded non-catalog models: the Whisper `.bin` files and the ONNX
/// engines, which no catalog entry describes. Pure: no app handle, no disk and
/// no network, so tests can read the table `new` registers.
/// Sorted by `id` so the order is stable; callers still key by `id`.
#[cfg(test)]
pub(crate) fn builtin_models() -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = ModelManager::builtin_table().into_values().collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models
}

impl ModelManager {
    /// The table behind `builtin_models`, keyed by id.
    fn builtin_table() -> HashMap<String, ModelInfo> {
        let mut available_models = HashMap::new();

        // Whisper supported languages (99 languages from tokenizer)
        let whisper_languages: Vec<String> = vec![
            "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar",
            "sv", "it", "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu",
            "ta", "no", "th", "ur", "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa",
            "lv", "bn", "sr", "az", "sl", "kn", "et", "mk", "br", "eu", "is", "hy", "ne", "mn",
            "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si", "km", "sn", "yo", "so", "af", "oc",
            "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo", "ht", "ps", "tk", "nn",
            "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln", "ha", "ba", "jw",
            "su", "yue",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "small".to_string(),
            ModelInfo {
                id: "small".to_string(),
                name: "Whisper Small".to_string(),
                description: "Fast and fairly accurate.".to_string(),
                filename: "ggml-small.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-small.bin".to_string(),
                    sha256: Some(
                        "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b"
                            .to_string(),
                    ),
                },
                size_mb: 465,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.60,
                speed_score: 0.85,
                supports_translation: true,
                is_recommended: false,
                measured_best: None,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Add downloadable models
        available_models.insert(
            "medium".to_string(),
            ModelInfo {
                id: "medium".to_string(),
                name: "Whisper Medium".to_string(),
                description: "Good accuracy, medium speed".to_string(),
                filename: "whisper-medium-q4_1.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/whisper-medium-q4_1.bin".to_string(),
                    sha256: Some(
                        "79283fc1f9fe12ca3248543fbd54b73292164d8df5a16e095e2bceeaaabddf57"
                            .to_string(),
                    ),
                },
                size_mb: 469,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.75,
                speed_score: 0.60,
                supports_translation: true,
                is_recommended: false,
                measured_best: None,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "turbo".to_string(),
            ModelInfo {
                id: "turbo".to_string(),
                name: "Whisper Turbo".to_string(),
                description: "Balanced accuracy and speed.".to_string(),
                filename: "ggml-large-v3-turbo.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-large-v3-turbo.bin".to_string(),
                    sha256: Some(
                        "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69"
                            .to_string(),
                    ),
                },
                size_mb: 1549,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.80,
                speed_score: 0.40,
                supports_translation: false, // Turbo doesn't support translation
                is_recommended: false,
                measured_best: None,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "large".to_string(),
            ModelInfo {
                id: "large".to_string(),
                name: "Whisper Large".to_string(),
                description: "Good accuracy, but slow.".to_string(),
                filename: "ggml-large-v3-q5_0.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-large-v3-q5_0.bin".to_string(),
                    sha256: Some(
                        "d75795ecff3f83b5faa89d1900604ad8c780abd5739fae406de19f23ecd98ad1"
                            .to_string(),
                    ),
                },
                size_mb: 1031,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.85,
                speed_score: 0.30,
                supports_translation: true,
                is_recommended: false,
                measured_best: None,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "breeze-asr".to_string(),
            ModelInfo {
                id: "breeze-asr".to_string(),
                name: "Breeze ASR".to_string(),
                description: "Optimized for Taiwanese Mandarin. Code-switching support."
                    .to_string(),
                filename: "breeze-asr-q5_k.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/breeze-asr-q5_k.bin".to_string(),
                    sha256: Some(
                        "8efbf0ce8a3f50fe332b7617da787fb81354b358c288b008d3bdef8359df64c6"
                            .to_string(),
                    ),
                },
                size_mb: 1030,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.85,
                speed_score: 0.35,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: whisper_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Add NVIDIA Parakeet models (directory-based)
        available_models.insert(
            "parakeet-tdt-0.6b-v2".to_string(),
            ModelInfo {
                id: "parakeet-tdt-0.6b-v2".to_string(),
                name: "Parakeet V2".to_string(),
                description: "English only. The best model for English speakers.".to_string(),
                filename: "parakeet-tdt-0.6b-v2-int8".to_string(), // Directory name
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/parakeet-v2-int8.tar.gz".to_string(),
                    sha256: Some(
                        "ac9b9429984dd565b25097337a887bb7f0f8ac393573661c651f0e7d31563991"
                            .to_string(),
                    ),
                },
                size_mb: 451,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Parakeet,
                accuracy_score: 0.85,
                speed_score: 0.85,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Parakeet V3 supported languages (25 EU languages + Russian/Ukrainian):
        // bg, hr, cs, da, nl, en, et, fi, fr, de, el, hu, it, lv, lt, mt, pl, pt, ro, sk, sl, es, sv, ru, uk
        let parakeet_v3_languages: Vec<String> = vec![
            "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv",
            "lt", "mt", "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "parakeet-tdt-0.6b-v3".to_string(),
            ModelInfo {
                id: "parakeet-tdt-0.6b-v3".to_string(),
                name: "Parakeet V3".to_string(),
                description: "Fast and accurate. Supports 25 European languages.".to_string(),
                filename: "parakeet-tdt-0.6b-v3-int8".to_string(), // Directory name
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/parakeet-v3-int8.tar.gz".to_string(),
                    sha256: Some(
                        "43d37191602727524a7d8c6da0eef11c4ba24320f5b4730f1a2497befc2efa77"
                            .to_string(),
                    ),
                },
                size_mb: 456,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Parakeet,
                accuracy_score: 0.80,
                speed_score: 0.85,
                supports_translation: false,
                is_recommended: true,
                measured_best: None,
                supported_languages: parakeet_v3_languages,
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "moonshine-base".to_string(),
            ModelInfo {
                id: "moonshine-base".to_string(),
                name: "Moonshine Base".to_string(),
                description: "Very fast, English only. Handles accents well.".to_string(),
                filename: "moonshine-base".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/moonshine-base.tar.gz".to_string(),
                    sha256: Some(
                        "04bf6ab012cfceebd4ac7cf88c1b31d027bbdd3cd704649b692e2e935236b7e8"
                            .to_string(),
                    ),
                },
                size_mb: 55,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Moonshine,
                accuracy_score: 0.70,
                speed_score: 0.90,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "moonshine-tiny-streaming-en".to_string(),
            ModelInfo {
                id: "moonshine-tiny-streaming-en".to_string(),
                name: "Moonshine V2 Tiny".to_string(),
                description: "Ultra-fast, English only".to_string(),
                filename: "moonshine-tiny-streaming-en".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/moonshine-tiny-streaming-en.tar.gz"
                        .to_string(),
                    sha256: Some(
                        "465addcfca9e86117415677dfdc98b21edc53537210333a3ecdb58509a80abaf"
                            .to_string(),
                    ),
                },
                size_mb: 31,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::MoonshineStreaming,
                accuracy_score: 0.55,
                speed_score: 0.95,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "moonshine-small-streaming-en".to_string(),
            ModelInfo {
                id: "moonshine-small-streaming-en".to_string(),
                name: "Moonshine V2 Small".to_string(),
                description: "Fast, English only. Good balance of speed and accuracy.".to_string(),
                filename: "moonshine-small-streaming-en".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/moonshine-small-streaming-en.tar.gz"
                        .to_string(),
                    sha256: Some(
                        "dbb3e1c1832bd88a4ac712f7449a136cc2c9a18c5fe33a12ed1b7cb1cfe9cdd5"
                            .to_string(),
                    ),
                },
                size_mb: 99,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::MoonshineStreaming,
                accuracy_score: 0.65,
                speed_score: 0.90,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "moonshine-medium-streaming-en".to_string(),
            ModelInfo {
                id: "moonshine-medium-streaming-en".to_string(),
                name: "Moonshine V2 Medium".to_string(),
                description: "English only. High quality.".to_string(),
                filename: "moonshine-medium-streaming-en".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/moonshine-medium-streaming-en.tar.gz"
                        .to_string(),
                    sha256: Some(
                        "07a66f3bff1c77e75a2f637e5a263928a08baae3c29c4c053fc968a9a9373d13"
                            .to_string(),
                    ),
                },
                size_mb: 192,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::MoonshineStreaming,
                accuracy_score: 0.75,
                speed_score: 0.80,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // GigaAM v3 supported languages
        let gigaam_languages: Vec<String> = vec!["ru"].into_iter().map(String::from).collect();

        available_models.insert(
            "gigaam-v3-e2e-ctc".to_string(),
            ModelInfo {
                id: "gigaam-v3-e2e-ctc".to_string(),
                name: "GigaAM v3".to_string(),
                description: "Russian speech recognition. Fast and accurate.".to_string(),
                filename: "giga-am-v3-int8".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/giga-am-v3-int8.tar.gz".to_string(),
                    sha256: Some(
                        "d872462268430db140b69b72e0fc4b787b194c1dbe51b58de39444d55b6da45b"
                            .to_string(),
                    ),
                },
                size_mb: 151,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::GigaAM,
                accuracy_score: 0.85,
                speed_score: 0.75,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: gigaam_languages,
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Canary 180m Flash supported languages (4 languages)
        let canary_flash_languages: Vec<String> = vec!["en", "de", "es", "fr"]
            .into_iter()
            .map(String::from)
            .collect();

        available_models.insert(
            "canary-180m-flash".to_string(),
            ModelInfo {
                id: "canary-180m-flash".to_string(),
                name: "Canary 180M Flash".to_string(),
                description: "Very fast. English, German, Spanish, French. Supports translation."
                    .to_string(),
                filename: "canary-180m-flash".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/canary-180m-flash.tar.gz".to_string(),
                    sha256: Some(
                        "6d9cfca6118b296e196eaedc1c8fa9788305a7b0f1feafdb6dc91932ab6e53f7"
                            .to_string(),
                    ),
                },
                size_mb: 146,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Canary,
                accuracy_score: 0.75,
                speed_score: 0.85,
                supports_translation: true,
                is_recommended: false,
                measured_best: None,
                supported_languages: canary_flash_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                // Canary (NeMo) requires an explicit source language — no auto-detect.
                supports_language_detection: false,
            },
        );

        // Canary 1B v2 supported languages (25 EU languages)
        let canary_1b_languages: Vec<String> = vec![
            "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv",
            "lt", "mt", "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "canary-1b-v2".to_string(),
            ModelInfo {
                id: "canary-1b-v2".to_string(),
                name: "Canary 1B v2".to_string(),
                description: "Accurate multilingual. 25 European languages. Supports translation."
                    .to_string(),
                filename: "canary-1b-v2".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/canary-1b-v2.tar.gz".to_string(),
                    sha256: Some(
                        "02305b2a25f9cf3e7deaffa7f94df00efa44f442cd55c101c2cb9c000f904666"
                            .to_string(),
                    ),
                },
                size_mb: 691,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Canary,
                accuracy_score: 0.85,
                speed_score: 0.70,
                supports_translation: true,
                is_recommended: false,
                measured_best: None,
                supported_languages: canary_1b_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                // Canary (NeMo) requires an explicit source language — no auto-detect.
                supports_language_detection: false,
            },
        );

        let cohere_languages: Vec<String> = vec![
            "en", "fr", "de", "it", "es", "pt", "el", "nl", "pl", "zh", "ja", "ko", "vi", "ar",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "cohere-int8".to_string(),
            ModelInfo {
                id: "cohere-int8".to_string(),
                name: "Cohere".to_string(),
                description: "A large, slower, but very accurate multilingual model.".to_string(),
                filename: "cohere-int8".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/cohere-int8.tar.gz".to_string(),
                    sha256: Some(
                        "ea2257d52434f3644574f187dcdcf666e302cd11b92866116ab8e14cd9c887f0"
                            .to_string(),
                    ),
                },
                size_mb: 1708,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Cohere,
                accuracy_score: 0.90,
                speed_score: 0.60,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: cohere_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models
    }

    pub fn new(app_handle: &AppHandle) -> Result<Self> {
        // Create models directory in app data
        let models_dir = crate::portable::app_data_dir(app_handle)
            .map_err(|e| anyhow::anyhow!("Failed to get app data dir: {}", e))?
            .join("models");

        if !models_dir.exists() {
            fs::create_dir_all(&models_dir)?;
        }

        let mut available_models = Self::builtin_table();

        // Seed the bundled offline catalog before the on-disk scans, so a model
        // already in the HF cache dedups onto its richer catalog entry (the scans
        // only insert ids not already present) instead of showing as a bare cache
        // find. Additive — see `seed_catalog_models`.
        Self::seed_catalog_models(&mut available_models);
        #[cfg(feature = "speaker-split")]
        Self::seed_speaker_models(&mut available_models);

        // Auto-discover custom transcribe-cpp models (.bin / .gguf) in the models directory
        if let Err(e) = Self::discover_custom_transcribe_models(&models_dir, &mut available_models)
        {
            warn!("Failed to discover custom models: {}", e);
        }

        // Auto-discover transcribe-cpp GGUF models already in the shared HF cache.
        Self::discover_hf_cache_models(&mut available_models);

        let manager = Self {
            app_handle: AppSlot(Some(app_handle.clone())),
            models_dir,
            available_models: Mutex::new(available_models),
            cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            next_download_generation: AtomicU64::new(1),
            extracting_models: Arc::new(Mutex::new(HashSet::new())),
            is_rescanning: Arc::new(AtomicBool::new(false)),
            recovery_attempted: Mutex::new(HashSet::new()),
            #[cfg(test)]
            hf_cache_root: None,
        };

        // Migrate any bundled models to user directory
        manager.migrate_bundled_models()?;

        // Migrate GigaAM from single-file to directory format
        manager.migrate_gigaam_to_directory()?;

        // Check which models are already downloaded
        manager.update_download_status()?;

        // Auto-select a model if none is currently selected
        manager.auto_select_model_if_needed()?;

        Ok(manager)
    }

    /// Empty registry for tests. Does not scan disk or the network.
    /// The app slot stays empty: meeting tests never call a method that emits.
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn for_test() -> Self {
        Self {
            app_handle: AppSlot(None),
            models_dir: std::env::temp_dir(),
            available_models: Mutex::new(HashMap::new()),
            cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            next_download_generation: AtomicU64::new(1),
            extracting_models: Arc::new(Mutex::new(HashSet::new())),
            is_rescanning: Arc::new(AtomicBool::new(false)),
            recovery_attempted: Mutex::new(HashSet::new()),
            #[cfg(test)]
            hf_cache_root: None,
        }
    }

    fn hf_cache(&self) -> Cache {
        #[cfg(test)]
        if let Some(root) = &self.hf_cache_root {
            return Cache::new(root.clone());
        }
        Cache::from_env()
    }

    pub fn get_available_models(&self) -> Vec<ModelInfo> {
        let mut list: Vec<ModelInfo> = {
            let models = self.available_models.lock().unwrap();
            Self::speech_models(&models)
        };
        // Only a model measured best in the bundled benchmark records is tagged.
        crate::catalog::measured::tag_measured_best(
            &mut list,
            &crate::catalog::measured::BUNDLED_RUNS,
        );
        // Stable, reasonable order: catalog editorial rank first (lower = higher
        // priority), then any other recommended model, then by accuracy, speed,
        // and name. `ModelInfo` doesn't carry rank, so resolve it by id from the
        // catalog here.
        list.sort_by(|a, b| {
            b.measured_best
                .is_some()
                .cmp(&a.measured_best.is_some())
                .then(crate::catalog::rank_of(&a.id).cmp(&crate::catalog::rank_of(&b.id)))
                .then((!a.is_recommended).cmp(&(!b.is_recommended)))
                .then(b.accuracy_score.total_cmp(&a.accuracy_score))
                .then(b.speed_score.total_cmp(&a.speed_score))
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    /// The registry entries offered as speech models (every list, picker and
    /// auto-selection). Local cleanup models are left out; look them up by id.
    /// Passes [`crate::catalog::LEGAL_HOLD_IDS`] to [`Self::offered_speech_models`].
    fn speech_models(models: &HashMap<String, ModelInfo>) -> Vec<ModelInfo> {
        Self::offered_speech_models(models, crate::catalog::LEGAL_HOLD_IDS)
    }

    /// Speech models whose id is not on `hold_ids`, whatever the source host.
    fn offered_speech_models(
        models: &HashMap<String, ModelInfo>,
        hold_ids: &[&str],
    ) -> Vec<ModelInfo> {
        models
            .values()
            .filter(|model| {
                model.engine_type.is_speech() && !held_model(&model.id, &model.source, hold_ids)
            })
            .cloned()
            .collect()
    }

    /// Seed the bundled catalog ([`crate::catalog::CATALOG`]) into the registry,
    /// inserting each model whose id isn't already present (additive).
    ///
    /// Catalog (`.gguf`, `HuggingFace`) and legacy (`.bin`/ONNX, `Url`) entries
    /// stay SEPARATE — different files, ids, and runtimes. Nothing is merged or
    /// removed; the UI just hides not-on-disk `Url` entries to deprecate legacy
    /// downloads, while already-downloaded ones stay runnable. Runs before the
    /// on-disk scans so a cached model dedups onto its catalog entry.
    fn seed_catalog_models(available_models: &mut HashMap<String, ModelInfo>) {
        use std::collections::hash_map::Entry;
        let mut added = 0usize;
        for desc in crate::catalog::CATALOG.iter() {
            if let Entry::Vacant(slot) = available_models.entry(desc.id.clone()) {
                slot.insert(desc.to_model_info(&DiskStatus::default()));
                added += 1;
            }
        }
        info!("Seeded {} catalog model(s) into the registry", added);
    }

    #[cfg(feature = "speaker-split")]
    pub const PYANNOTE_SEGMENTATION_MODEL_ID: &'static str = "pyannote-segmentation-3-0";
    #[cfg(feature = "speaker-split")]
    pub const PYANNOTE_SEGMENTATION_URL: &'static str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2";
    #[cfg(feature = "speaker-split")]
    pub const PYANNOTE_SEGMENTATION_ARCHIVE_SHA256: &'static str =
        "24615ee884c897d9d2ba09bb4d30da6bb1b15e685065962db5b02e76e4996488";
    #[cfg(feature = "speaker-split")]
    pub const PYANNOTE_SEGMENTATION_ONNX_SHA256: &'static str =
        "220ad67ca923bef2fa91f2390c786097bf305bceb5e261d4af67b38e938e1079";
    #[cfg(feature = "speaker-split")]
    pub const WESPEAKER_EMBEDDING_MODEL_ID: &'static str = "wespeaker-voxceleb-resnet34";
    #[cfg(feature = "speaker-split")]
    pub const WESPEAKER_EMBEDDING_URL: &'static str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/wespeaker_en_voxceleb_resnet34.onnx";
    #[cfg(feature = "speaker-split")]
    pub const WESPEAKER_EMBEDDING_SHA256: &'static str =
        "5ef208a9da1453335308a6b6f4e6dfbd7e183a38b604de0a57664f45d257fe94";

    #[cfg(feature = "speaker-split")]
    pub(crate) fn seed_speaker_models(available_models: &mut HashMap<String, ModelInfo>) {
        let base = ModelDescriptor {
            id: String::new(),
            source: ModelSource::Local,
            name: String::new(),
            maker: "unknown".into(),
            country: "unknown".into(),
            description: String::new(),
            engine_type: EngineType::LlamaCpp,
            caps: CapabilityProbe::default(),
            family: None,
            files: Vec::new(),
            default_quant: None,
            speed_score: 0.0,
            accuracy_score: 0.0,
            recommended_rank: None,
            recommended: false,
        }
        .to_model_info(&DiskStatus::default());
        for (id, name, filename, url, sha, size_mb, is_dir) in [
            (
                Self::PYANNOTE_SEGMENTATION_MODEL_ID,
                "pyannote-segmentation-3.0",
                "sherpa-onnx-pyannote-segmentation-3-0",
                Self::PYANNOTE_SEGMENTATION_URL,
                Self::PYANNOTE_SEGMENTATION_ARCHIVE_SHA256,
                6,
                true,
            ),
            (
                Self::WESPEAKER_EMBEDDING_MODEL_ID,
                "WeSpeaker ResNet34",
                "wespeaker_en_voxceleb_resnet34.onnx",
                Self::WESPEAKER_EMBEDDING_URL,
                Self::WESPEAKER_EMBEDDING_SHA256,
                25,
                false,
            ),
        ] {
            let mut m = base.clone();
            m.id = id.into();
            m.name = name.into();
            m.filename = filename.into();
            m.source = ModelSource::Url {
                url: url.into(),
                sha256: Some(sha.into()),
            };
            m.size_mb = size_mb;
            m.is_directory = is_dir;
            available_models.insert(m.id.clone(), m);
        }
    }

    #[cfg(feature = "speaker-split")]
    pub(crate) fn verify_speaker_model_file(
        path: &Path,
        expected_sha256: &str,
        model_id: &str,
    ) -> Result<()> {
        Self::verify_sha256(path, Some(expected_sha256), model_id).map(|_| ())
    }

    /// Claim the single rescan slot. Returns a guard that releases it on drop,
    /// or `None` if a rescan is already running (callers should just skip).
    fn try_start_rescan(&self) -> Option<RescanGuard> {
        if self.is_rescanning.swap(true, Ordering::SeqCst) {
            None
        } else {
            Some(RescanGuard {
                flag: self.is_rescanning.clone(),
            })
        }
    }

    /// Re-run the local discovery scans (custom models dir + shared HF cache) so
    /// models dropped in or downloaded outside Coco Voice show up without a restart.
    /// The merge is additive: only new ids are inserted, so existing entries keep
    /// their values — including runtime-probed capabilities from
    /// [`Self::set_runtime_capabilities`]. It then runs [`Self::update_download_status`],
    /// which recomputes disk-derived flags for *every* entry. A model that still
    /// has a live cancel token keeps its `is_downloading` flag.
    ///
    /// The disk walk and 64 KiB header probes run against a cloned snapshot
    /// *off-lock* so readers never block on I/O; only the brief merge takes the
    /// registry lock. Concurrent calls coalesce via [`Self::try_start_rescan`].
    pub fn rescan_local_models(&self) -> Result<()> {
        let _guard = match self.try_start_rescan() {
            Some(g) => g,
            None => {
                debug!("Model rescan already in progress; skipping");
                return Ok(());
            }
        };

        // Snapshot the current registry and discover against the copy off-lock.
        // The discover_* helpers are purely additive (they skip ids already in
        // the map), so the snapshot ends up as {current} ∪ {newly-found}.
        let mut snapshot = self.available_models.lock().unwrap().clone();
        if let Err(e) = Self::discover_custom_transcribe_models(&self.models_dir, &mut snapshot) {
            warn!("Rescan: failed to discover custom models: {}", e);
        }
        Self::discover_hf_cache_models(&mut snapshot);

        // Merge only the genuinely-new ids back into the live registry. `or_insert`
        // leaves every existing entry exactly as it was.
        let mut added = 0usize;
        {
            let mut live = self.available_models.lock().unwrap();
            for (id, info) in snapshot {
                if let std::collections::hash_map::Entry::Vacant(entry) = live.entry(id) {
                    entry.insert(info);
                    added += 1;
                }
            }
        }

        self.update_download_status()?;
        self.auto_select_model_if_needed()?;
        if added > 0 {
            info!("Model rescan discovered {} new model(s)", added);
        }
        let _ = self.app_handle.emit("models-updated", ());
        Ok(())
    }

    pub fn get_model_info(&self, model_id: &str) -> Option<ModelInfo> {
        let models = self.available_models.lock().unwrap();
        models.get(model_id).cloned()
    }

    /// Reconcile a model's advertised capabilities with the ground truth from the
    /// loaded model (transcribe-cpp's GGUF-derived capabilities), overwriting the
    /// pre-download view (catalog metadata or a header probe — see
    /// [`super::model_capabilities`]).
    ///
    /// This corrects the header probe's gaps. It matters most for **streaming**
    /// (transcribe-cpp infers it at load for parakeet/streaming families, where
    /// the flat GGUF key can be absent, and it gates whether streaming is even
    /// attempted — see `actions.rs`) and for **language detection** / the
    /// **supported-language set**, which feed [`effective_language`]; a mislabeled
    /// header would otherwise coerce an "auto" intent to a forced language for good.
    /// Translate is reconciled too for badge accuracy, though run paths re-read it
    /// live regardless.
    pub fn set_runtime_capabilities(
        &self,
        model_id: &str,
        supports_streaming: bool,
        supports_translation: bool,
        supports_language_detection: bool,
        supported_languages: Vec<String>,
    ) {
        let supported_languages = canonicalize_supported_languages(supported_languages);
        let mut models = self.available_models.lock().unwrap();
        if let Some(model) = models.get_mut(model_id) {
            model.supports_streaming = supports_streaming;
            model.supports_translation = supports_translation;
            model.supports_language_detection = supports_language_detection;
            // An empty set means the model is language-agnostic — but it is also
            // what a failed capability read leaves behind, so keep the probed /
            // catalog list rather than blanking a known one to nothing.
            if !supported_languages.is_empty() {
                model.supports_language_selection = supported_languages.len() > 1;
                model.supported_languages = supported_languages;
            }
        }
    }

    fn migrate_bundled_models(&self) -> Result<()> {
        // Check for bundled models and copy them to user directory
        let bundled_models = ["ggml-small.bin"]; // Add other bundled models here if any

        for filename in &bundled_models {
            let bundled_path = self.app_handle.path().resolve(
                format!("resources/models/{}", filename),
                tauri::path::BaseDirectory::Resource,
            );

            if let Ok(bundled_path) = bundled_path {
                if bundled_path.exists() {
                    let user_path = self.models_dir.join(filename);

                    // Only copy if user doesn't already have the model
                    if !user_path.exists() {
                        info!("Migrating bundled model {} to user directory", filename);
                        fs::copy(&bundled_path, &user_path)?;
                        info!("Successfully migrated {}", filename);
                    }
                }
            }
        }

        Ok(())
    }

    /// Migrate GigaAM from the old single-file format (giga-am-v3.int8.onnx)
    /// to the new directory format (giga-am-v3-int8/model.int8.onnx + vocab.txt).
    /// This was required by the transcribe-rs 0.3.x upgrade.
    fn migrate_gigaam_to_directory(&self) -> Result<()> {
        let old_file = self.models_dir.join("giga-am-v3.int8.onnx");
        let new_dir = self.models_dir.join("giga-am-v3-int8");

        if !old_file.exists() || new_dir.exists() {
            return Ok(());
        }

        info!("Migrating GigaAM from single-file to directory format");

        let vocab_path = self
            .app_handle
            .path()
            .resolve(
                "resources/models/gigaam_vocab.txt",
                tauri::path::BaseDirectory::Resource,
            )
            .map_err(|e| anyhow::anyhow!("Failed to resolve GigaAM vocab path: {}", e))?;

        info!(
            "Resolved vocab path: {:?} (exists: {})",
            vocab_path,
            vocab_path.exists()
        );
        info!("Old file: {:?} (exists: {})", old_file, old_file.exists());
        info!("New dir: {:?} (exists: {})", new_dir, new_dir.exists());

        fs::create_dir_all(&new_dir)?;
        fs::rename(&old_file, new_dir.join("model.int8.onnx"))?;
        fs::copy(&vocab_path, new_dir.join("vocab.txt"))?;

        // Clean up old partial file if it exists
        let old_partial = self.models_dir.join("giga-am-v3.int8.onnx.partial");
        if old_partial.exists() {
            let _ = fs::remove_file(&old_partial);
        }

        info!("GigaAM migration complete");
        Ok(())
    }

    fn verified_marker_path(&self, model_id: &str) -> PathBuf {
        self.models_dir.join(verified_marker_name(model_id))
    }

    /// Reads the shared HF cache and this model's verified marker, then applies
    /// [`is_hf_downloaded_pure`]. When that says no and the catalog pins a hash,
    /// [`recover_pinned_snapshot`] gets one offline chance to verify or adopt a
    /// copy already in the cache, and the marker is written the same way a
    /// download writes it.
    fn hf_is_downloaded(
        &self,
        model_id: &str,
        repo_id: &str,
        revision: &str,
        filename: &str,
        sha256: Option<&str>,
    ) -> bool {
        let cache = self.hf_cache();
        let snapshot = hf_cached_path_in(&cache, repo_id, revision, filename);
        // Stat the resolved blob. Do not hash it again (models are multi-GB).
        let current = snapshot.as_ref().and_then(|p| snapshot_blob_stamp(p));
        let marker_path = self.verified_marker_path(model_id);
        let marker = fs::read_to_string(&marker_path).ok();
        if is_hf_downloaded_pure(
            snapshot.is_some(),
            marker.as_deref(),
            sha256,
            current.as_ref(),
        ) {
            return true;
        }
        // Slow path only: the fast rule said not downloaded. Without a catalog
        // hash there is nothing to verify against. Hash at most once per file
        // per run, so a mismatch is not re-read on every status refresh.
        let Some(expected) = sha256 else {
            return false;
        };
        if !self.claim_recovery_attempt(model_id) {
            return false;
        }
        let Some(stamp) = recover_pinned_snapshot(
            cache.path(),
            repo_id,
            revision,
            filename,
            repo_from_model_id(model_id, filename),
            expected,
        ) else {
            return false;
        };
        if let Err(e) = fs::write(&marker_path, verified_marker_body(expected, &stamp)) {
            warn!(
                "Could not write verification marker for {}: {}",
                model_id, e
            );
            let _ = fs::remove_file(&marker_path);
            return false;
        }
        info!("HF model {} verified from the shared cache", model_id);
        true
    }

    /// True the first time this id reaches the slow path in this run.
    fn claim_recovery_attempt(&self, model_id: &str) -> bool {
        self.recovery_attempted
            .lock()
            .unwrap()
            .insert(model_id.to_string())
    }

    fn update_download_status(&self) -> Result<()> {
        // Lock order: cancel_flags, then available_models. Hold the cancel map
        // until the model flags are written. Dropping it first lets a download
        // register its token and set is_downloading in the gap, and this
        // refresh would clear that download from a stale snapshot.
        // release_owned_download, cancel_download, and both download starts
        // take cancel_flags and drop it before available_models. Nothing takes
        // available_models and then cancel_flags while still holding it.
        let cancels = self.cancel_flags.lock().unwrap();
        let mut models = self.available_models.lock().unwrap();

        for model in models.values_mut() {
            if let ModelSource::HuggingFace {
                repo_id,
                revision,
                sha256,
            } = &model.source
            {
                model.is_downloaded = self.hf_is_downloaded(
                    &model.id,
                    repo_id,
                    revision,
                    &model.filename,
                    sha256.as_deref(),
                );
                model.is_downloading =
                    refreshed_is_downloading(model.is_downloading, cancels.contains_key(&model.id));
                model.partial_size = 0;
                continue;
            }
            if model.is_directory {
                // For directory-based models, check if the directory exists
                let model_path = self.models_dir.join(&model.filename);
                let partial_path = self.models_dir.join(format!("{}.partial", &model.filename));
                let extracting_path = self
                    .models_dir
                    .join(format!("{}.extracting", &model.filename));

                // Clean up any leftover .extracting directories from interrupted extractions
                // But only if this model is NOT currently being extracted
                let is_currently_extracting = {
                    let extracting = self.extracting_models.lock().unwrap();
                    extracting.contains(&model.id)
                };
                if extracting_path.exists() && !is_currently_extracting {
                    warn!("Cleaning up interrupted extraction for model: {}", model.id);
                    let _ = fs::remove_dir_all(&extracting_path);
                }

                model.is_downloaded = model_path.exists() && model_path.is_dir();
                model.is_downloading =
                    refreshed_is_downloading(model.is_downloading, cancels.contains_key(&model.id));

                // Get partial file size if it exists (for the .tar.gz being downloaded)
                if partial_path.exists() {
                    model.partial_size = partial_path.metadata().map(|m| m.len()).unwrap_or(0);
                } else {
                    model.partial_size = 0;
                }
            } else {
                // For file-based models (existing logic)
                let model_path = self.models_dir.join(&model.filename);
                let partial_path = self.models_dir.join(format!("{}.partial", &model.filename));

                model.is_downloaded = model_path.exists();
                model.is_downloading =
                    refreshed_is_downloading(model.is_downloading, cancels.contains_key(&model.id));

                // Get partial file size if it exists
                if partial_path.exists() {
                    model.partial_size = partial_path.metadata().map(|m| m.len()).unwrap_or(0);
                } else {
                    model.partial_size = 0;
                }
            }
        }

        Ok(())
    }

    fn auto_select_model_if_needed(&self) -> Result<()> {
        let settings = get_settings(&self.app_handle);
        // The model list scan below can be slow. Decide from this snapshot,
        // then re-read under the lock and write only selected_model.
        let mut selected_model = settings.selected_model.clone();

        // Clear stale selection: selected model is set but doesn't exist
        // in available_models (e.g. deleted custom model file), or is a local
        // cleanup model, which is not a speech model.
        if !selected_model.is_empty() {
            let models = self.available_models.lock().unwrap();
            let usable = models
                .get(&selected_model)
                .is_some_and(|model| model.engine_type.is_speech());
            drop(models);

            if !usable {
                info!(
                    "Selected model '{}' is missing or not a speech model, clearing selection",
                    selected_model
                );
                selected_model.clear();
                update_settings(&self.app_handle, |s| s.selected_model = String::new());
            }
        }

        // If onboarding is still pending, do not auto-select just because a
        // compatible model exists on disk or in the shared HF cache. The
        // onboarding model step should present that choice explicitly.
        if !settings.onboarding_completed {
            debug!("Skipping model auto-selection until onboarding is complete");
            return Ok(());
        }

        // If no model is selected, pick the first downloaded one using the same
        // ranked order the UI receives.
        if selected_model.is_empty() {
            if let Some(available_model) = self
                .get_available_models()
                .into_iter()
                .find(|model| model.is_downloaded)
            {
                info!(
                    "Auto-selecting model: {} ({})",
                    available_model.id, available_model.name
                );

                let id = available_model.id.clone();
                update_settings(&self.app_handle, |s| s.selected_model = id);

                info!("Successfully auto-selected model: {}", available_model.id);
            }
        }

        Ok(())
    }

    /// Discover custom Whisper-family models in the models directory: legacy
    /// GGML `.bin` files and `.gguf` files (both load through transcribe-cpp).
    /// Skips files that match predefined model filenames.
    fn discover_custom_transcribe_models(
        models_dir: &Path,
        available_models: &mut HashMap<String, ModelInfo>,
    ) -> Result<()> {
        if !models_dir.exists() {
            return Ok(());
        }

        // Collect filenames of predefined transcribe-cpp file-based models to skip
        let predefined_filenames: HashSet<String> = available_models
            .values()
            .filter(|m| matches!(m.engine_type, EngineType::TranscribeCpp) && !m.is_directory)
            .map(|m| m.filename.clone())
            .collect();

        // Scan models directory for .bin / .gguf files
        for entry in fs::read_dir(models_dir)? {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    warn!("Failed to read directory entry: {}", e);
                    continue;
                }
            };

            let path = entry.path();

            // Skip directories; the .bin / .gguf extension filter is below.
            if !path.is_file() {
                continue;
            }

            let filename = match path.file_name().and_then(|s| s.to_str()) {
                Some(name) => name.to_string(),
                None => continue,
            };

            // Skip hidden files
            if filename.starts_with('.') {
                continue;
            }

            // Only process Whisper-family model files: legacy GGML `.bin` or
            // GGUF `.gguf` (both load through transcribe-cpp). Anything else —
            // including `.partial` downloads like "model.bin.partial" — is
            // skipped, since it ends in neither extension. The model ID is the
            // filename with its extension removed.
            let (model_id, is_gguf) = if let Some(stem) = filename.strip_suffix(".bin") {
                (stem.to_string(), false)
            } else if let Some(stem) = filename.strip_suffix(".gguf") {
                (stem.to_string(), true)
            } else {
                continue;
            };

            // Skip predefined model files
            if predefined_filenames.contains(&filename) {
                continue;
            }

            // Skip if model ID already exists (shouldn't happen, but be safe)
            if available_models.contains_key(&model_id) {
                continue;
            }

            // Generate display name: replace - and _ with space, capitalize words
            let fallback_display_name = model_id
                .replace(['-', '_'], " ")
                .split_whitespace()
                .map(|word| {
                    let mut chars = word.chars();
                    match chars.next() {
                        None => String::new(),
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");

            // Get file size in MB
            let size_mb = match path.metadata() {
                Ok(meta) => meta.len() / (1024 * 1024),
                Err(e) => {
                    warn!("Failed to get metadata for {}: {}", filename, e);
                    0
                }
            };

            // Probe GGUF headers for advertised capabilities so a dropped-in
            // model surfaces streaming / translation / languages just like a
            // Coco Voice-downloaded one. Legacy `.bin` files have no GGUF header, so
            // they stay "unknown" until transcribe-cpp reconciles them at load.
            let probe = if is_gguf {
                GgufHeaderProber.probe_file(&path)
            } else {
                CapabilityProbe::default()
            };
            let caps = local_caps(&probe);
            let display_name = probed_display_name(&probe).unwrap_or(fallback_display_name);

            info!(
                "Discovered custom transcribe-cpp model: {} ({}, {} MB, streaming={})",
                model_id, filename, size_mb, caps.supports_streaming
            );

            available_models.insert(
                model_id.clone(),
                ModelInfo {
                    id: model_id,
                    name: display_name,
                    description: "Not officially supported".to_string(),
                    filename,
                    source: ModelSource::Local, // already on disk; nothing to download
                    size_mb,
                    is_downloaded: true, // Already present on disk
                    is_downloading: false,
                    partial_size: 0,
                    is_directory: false,
                    engine_type: EngineType::TranscribeCpp,
                    accuracy_score: 0.0, // Sentinel: UI hides score bars when both are 0
                    speed_score: 0.0,
                    supports_translation: caps.supports_translation,
                    is_recommended: false,
                    measured_best: None,
                    supported_languages: caps.supported_languages,
                    supports_language_selection: caps.supports_language_selection,
                    is_custom: true,
                    supports_streaming: caps.supports_streaming,
                    supports_language_detection: caps.supports_language_detection,
                },
            );
        }

        Ok(())
    }

    /// Discover transcribe-cpp-compatible GGUF models already present in the
    /// shared Hugging Face cache, so models downloaded by Coco Voice (or any other
    /// tool) appear in "Your Models" without re-downloading. Only architectures
    /// transcribe-cpp recognises are surfaced; arbitrary (e.g. LLM) GGUFs that
    /// share the cache are ignored.
    fn discover_hf_cache_models(available_models: &mut HashMap<String, ModelInfo>) {
        Self::discover_hf_cache_models_in(
            Cache::from_env().path(),
            available_models,
            hf_repo_excluded_from_discovery,
        );
    }

    /// Scan a Hugging Face cache root (`<cache>/models--*`) for GGUF snapshots.
    /// Split from [`Self::discover_hf_cache_models`] so it can be tested against
    /// a synthetic cache directory. `excluded` drops withheld and bad-pin repos.
    fn discover_hf_cache_models_in(
        cache_root: &Path,
        available_models: &mut HashMap<String, ModelInfo>,
        excluded: impl Fn(&str) -> bool,
    ) {
        if !cache_root.is_dir() {
            return;
        }

        // Repo+file pairs already represented (e.g. recommended/added models) so
        // the same file is not listed twice.
        let known_hf: HashSet<(String, String)> = available_models
            .values()
            .filter_map(|m| match &m.source {
                ModelSource::HuggingFace { repo_id, .. } => {
                    Some((repo_id.clone(), m.filename.clone()))
                }
                _ => None,
            })
            .collect();

        let prober = GgufHeaderProber;

        let entries = match fs::read_dir(cache_root) {
            Ok(entries) => entries,
            Err(_) => return,
        };

        for entry in entries.flatten() {
            let folder = entry.file_name();
            let folder = folder.to_string_lossy();
            let Some(rest) = folder.strip_prefix("models--") else {
                continue;
            };
            // Reverse hf-hub's `org/name` -> `models--org--name` folder naming.
            let repo_id = rest.replace("--", "/");

            if excluded(&repo_id) {
                continue;
            }

            let refs_dir = entry.path().join("refs");
            let Some(revision) = Self::pick_hf_revision(&refs_dir) else {
                continue;
            };
            let Ok(commit) = fs::read_to_string(refs_dir.join(&revision)) else {
                continue;
            };
            let snapshot = entry.path().join("snapshots").join(commit.trim());
            let Ok(files) = fs::read_dir(&snapshot) else {
                continue;
            };

            for file in files.flatten() {
                let fname = file.file_name().to_string_lossy().to_string();
                if !fname.ends_with(".gguf") {
                    continue;
                }
                if known_hf.contains(&(repo_id.clone(), fname.clone())) {
                    continue;
                }
                let model_id = format!("{}/{}", repo_id, fname);
                if available_models.contains_key(&model_id) {
                    continue;
                }

                let path = snapshot.join(&fname);
                let probe = prober.probe_file(&path);
                // Only surface models transcribe-cpp recognises.
                if probe.verdict != Compatibility::Compatible {
                    continue;
                }
                let caps = local_caps(&probe);

                let size_mb = path
                    .metadata()
                    .map(|m| m.len() / (1024 * 1024))
                    .unwrap_or(0);
                let display = probed_display_name(&probe)
                    .unwrap_or_else(|| fname.trim_end_matches(".gguf").to_string());

                info!("Discovered HF cache model: {} ({})", model_id, repo_id);
                available_models.insert(
                    model_id.clone(),
                    ModelInfo {
                        id: model_id,
                        name: display,
                        description: format!("From Hugging Face cache: {}", repo_id),
                        filename: fname,
                        source: ModelSource::HuggingFace {
                            repo_id: repo_id.clone(),
                            revision: revision.clone(),
                            // Discovered files have no catalog pin.
                            sha256: None,
                        },
                        size_mb,
                        is_downloaded: true,
                        is_downloading: false,
                        partial_size: 0,
                        is_directory: false,
                        engine_type: EngineType::TranscribeCpp,
                        accuracy_score: 0.0,
                        speed_score: 0.0,
                        supports_translation: caps.supports_translation,
                        is_recommended: false,
                        measured_best: None,
                        supported_languages: caps.supported_languages,
                        supports_language_selection: caps.supports_language_selection,
                        is_custom: false,
                        supports_streaming: caps.supports_streaming,
                        supports_language_detection: caps.supports_language_detection,
                    },
                );
            }
        }
    }

    /// Pick a cache ref to resolve a snapshot from, preferring `main`.
    fn pick_hf_revision(refs_dir: &Path) -> Option<String> {
        if refs_dir.join("main").is_file() {
            return Some("main".to_string());
        }
        fs::read_dir(refs_dir).ok()?.flatten().find_map(|e| {
            if e.path().is_file() {
                e.file_name().to_str().map(str::to_string)
            } else {
                None
            }
        })
    }

    /// Verifies the SHA256 of `path` against `expected_sha256` (if provided).
    /// A confirmed mismatch is cleaned up by [`Self::remove_corrupt`] and returns an
    /// error; an I/O error while hashing deletes nothing.
    /// When `expected_sha256` is `None` (custom user models) verification is skipped.
    ///
    /// The returned stamp describes the canonical file that was hashed. Callers
    /// record that stamp; they must not resolve the path again.
    fn verify_sha256(
        path: &Path,
        expected_sha256: Option<&str>,
        model_id: &str,
    ) -> Result<Option<BlobStamp>> {
        let Some(expected) = expected_sha256 else {
            return Ok(None);
        };
        // One resolution inside `sha256_check`. `remove_corrupt` still receives
        // the original snapshot link so it can tell our repo from the target.
        match sha256_check(path, expected) {
            Ok((true, stamp, _)) => {
                info!("SHA256 verified for model {}", model_id);
                Ok(Some(stamp))
            }
            Ok((false, stamp, actual)) => {
                warn!(
                    "SHA256 mismatch for model {}: expected {}, got {}",
                    model_id, expected, actual
                );
                Self::remove_corrupt(path, expected.trim(), &stamp);
                Err(ChecksumMismatch(format!(
                    "Download verification failed for model {}: file is corrupt (expected {}, got {}). Please delete the model and download again.",
                    model_id, expected, actual
                ))
                .into())
            }
            Err(e) => Err(anyhow::anyhow!(
                "Failed to verify download for model {}: {}. Please retry.",
                model_id,
                e
            )),
        }
    }

    /// Cleans up after a confirmed hash mismatch.
    ///
    /// Unlinks the blob only when its canonical path is
    /// `<this repo>/blobs/<expected>` (`models--<org>--<name>` taken from `path`,
    /// without trusting where a snapshot symlink points) and, on unix, dev/ino
    /// still match the hashed file. Otherwise only the snapshot link or our own
    /// partial is removed. Off unix the blob is never unlinked.
    fn remove_corrupt(path: &Path, expected: &str, stamp: &BlobStamp) {
        if let Some(blob) = Self::repo_blob_to_unlink(path, expected, stamp) {
            if let Err(e) = fs::remove_file(&blob) {
                warn!("Failed to remove corrupt blob {:?}: {}", blob, e);
            }
            if blob != path {
                let _ = fs::remove_file(path);
            }
            return;
        }
        // A hash-named regular file outside this repo's blobs dir may be shared.
        let hash_named_file = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(expected))
            && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file());
        if !hash_named_file {
            let _ = fs::remove_file(path);
        }
    }

    /// Blob to delete, or `None` when only the snapshot link / partial may go.
    /// Always `None` off unix.
    fn repo_blob_to_unlink(path: &Path, expected: &str, stamp: &BlobStamp) -> Option<PathBuf> {
        #[cfg(not(unix))]
        {
            let _ = (path, expected, stamp);
            None
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (dev, ino) = stamp.dev_ino?;
            // Ancestors of the path we were given, not of the symlink target.
            let repo = path.ancestors().skip(1).find(|anc| {
                anc.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.starts_with("models--"))
                    && anc.is_dir()
            })?;
            let blobs_canon = fs::canonicalize(repo.join("blobs")).ok()?;
            let resolved = fs::canonicalize(path).ok()?;
            let parent_canon = fs::canonicalize(resolved.parent()?).ok()?;
            if parent_canon != blobs_canon {
                return None;
            }
            let name = resolved.file_name().and_then(|n| n.to_str())?;
            if !name.eq_ignore_ascii_case(expected) {
                return None;
            }
            let meta = fs::metadata(&resolved).ok()?;
            if meta.dev() != dev || meta.ino() != ino {
                return None;
            }
            Some(resolved)
        }
    }

    /// Computes the SHA256 hex digest of a file, reading in 64KB chunks to handle large models.
    /// The stamp is taken from the opened file, at `path` as given (already canonical
    /// when the caller resolved a snapshot).
    fn compute_sha256(path: &Path) -> Result<(String, BlobStamp)> {
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        let stamp = blob_stamp(path, &meta)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 65536];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok((format!("{:x}", hasher.finalize()), stamp))
    }

    /// Hashes a freshly downloaded HF file against the catalog hash, off the
    /// async executor. On success it writes the verified marker so later checks
    /// skip the hashing; on failure the model is left not downloaded and without
    /// a marker.
    async fn verify_hf_download(
        &self,
        model_id: &str,
        path: PathBuf,
        expected: String,
    ) -> Result<()> {
        let _ = self.app_handle.emit("model-verification-started", model_id);
        info!("Verifying SHA256 for model {}...", model_id);
        let (verify_expected, verify_model_id) = (expected.clone(), model_id.to_string());
        let verified = tokio::task::spawn_blocking(move || {
            Self::verify_sha256(&path, Some(&verify_expected), &verify_model_id)
        })
        .await
        .map_err(|e| anyhow::anyhow!("SHA256 task panicked: {}", e))?;

        let marker_path = self.verified_marker_path(model_id);
        // `stamp` is the file that was hashed. Do not canonicalize again here.
        let result = verified.and_then(|stamp| {
            let Some(stamp) = stamp else {
                return Ok(());
            };
            fs::write(&marker_path, verified_marker_body(&expected, &stamp)).map_err(|e| {
                anyhow::anyhow!(
                    "Could not write verification marker for {}: {}",
                    model_id,
                    e
                )
            })
        });
        if let Err(e) = result {
            let _ = fs::remove_file(&marker_path); // a stale marker must not outlive a failed check
            if let Some(model) = self.available_models.lock().unwrap().get_mut(model_id) {
                model.is_downloaded = false;
            }
            return Err(e);
        }

        let _ = self
            .app_handle
            .emit("model-verification-completed", model_id);
        Ok(())
    }

    /// Download a Hugging Face-sourced model into the shared HF cache via
    /// hf-hub, reporting progress through the same `model-download-progress`
    /// event the URL path uses. Relies on hf-hub's stock token + cache (no
    /// custom environment wiring). A snapshot already in that cache whose
    /// catalog hash matches is verified and kept, with no network call.
    async fn download_hf_model(
        &self,
        model_info: &ModelInfo,
        fetch: HfFetchTarget,
        expected_sha256: Option<String>,
    ) -> Result<()> {
        let model_id = model_info.id.clone();
        let HfFetchTarget {
            repo_id,
            revision,
            filename,
        } = fetch;

        // Already in the shared cache (possibly from another tool) and, when the
        // catalog pins a hash, verified by us? Done.
        if self.hf_is_downloaded(
            &model_id,
            &repo_id,
            &revision,
            &filename,
            expected_sha256.as_deref(),
        ) {
            self.update_download_status()?;
            let _ = self.app_handle.emit("model-download-complete", &model_id);
            return Ok(());
        }

        // On disk, but not marked verified. Hash it before any connection.
        // `Ok(true)` writes the same marker a download does. `Ok(false)` is a
        // byte mismatch: the shared-cache file stays (another tool may own it)
        // and the download below replaces it. `Err` is I/O, not a mismatch.
        // No catalog hash: the check above already decided.
        if let Some(expected) = expected_sha256.clone() {
            if let Some(path) = hf_cached_path(&repo_id, &revision, &filename) {
                let path_for_hash = path;
                let expected_for_hash = expected.clone();
                let _ = self
                    .app_handle
                    .emit("model-verification-started", &model_id);
                info!("Verifying SHA256 for model {}...", model_id);
                let checked = tokio::task::spawn_blocking(move || {
                    sha256_check(&path_for_hash, &expected_for_hash)
                })
                .await
                .map_err(|e| anyhow::anyhow!("SHA256 task panicked: {}", e))?;
                // Only `Ok(false)` means the bytes differ. `sha256_check` is the
                // read behind `sha256_matches`, kept here so the stamp is from
                // that same open.
                match checked {
                    Ok((true, stamp, _)) => {
                        let marker_path = self.verified_marker_path(&model_id);
                        if let Err(e) =
                            fs::write(&marker_path, verified_marker_body(&expected, &stamp))
                        {
                            let _ = fs::remove_file(&marker_path);
                            if let Some(model) =
                                self.available_models.lock().unwrap().get_mut(&model_id)
                            {
                                model.is_downloaded = false;
                            }
                            let _ = self
                                .app_handle
                                .emit("model-verification-completed", &model_id);
                            return Err(anyhow::anyhow!(
                                "Could not write verification marker for {}: {}",
                                model_id,
                                e
                            ));
                        }
                        let _ = self
                            .app_handle
                            .emit("model-verification-completed", &model_id);
                        self.update_download_status()?;
                        let _ = self.app_handle.emit("model-download-complete", &model_id);
                        info!("HF model {} verified from shared cache", model_id);
                        return Ok(());
                    }
                    Ok((false, _, actual)) => {
                        warn!(
                            "SHA256 mismatch for model {}: expected {}, got {}. Leaving the cached file in place.",
                            model_id, expected, actual
                        );
                        let marker_path = self.verified_marker_path(&model_id);
                        let _ = fs::remove_file(&marker_path);
                        if let Some(model) =
                            self.available_models.lock().unwrap().get_mut(&model_id)
                        {
                            model.is_downloaded = false;
                        }
                        // Verification ran. Clear it so the download can show progress.
                        let _ = self
                            .app_handle
                            .emit("model-verification-completed", &model_id);
                    }
                    Err(e) => {
                        let marker_path = self.verified_marker_path(&model_id);
                        let _ = fs::remove_file(&marker_path);
                        if let Some(model) =
                            self.available_models.lock().unwrap().get_mut(&model_id)
                        {
                            model.is_downloaded = false;
                        }
                        let _ = self
                            .app_handle
                            .emit("model-verification-completed", &model_id);
                        return Err(anyhow::anyhow!(
                            "Failed to verify download for model {}: {}. Please retry.",
                            model_id,
                            e
                        ));
                    }
                }
            }
        }

        // Register before marking so a status refresh in between sees the live
        // token and does not clear is_downloading. The guard removes this
        // generation only, on every exit path.
        let (generation, cancel_token) = self.register_download_cancel(&model_id);
        let mut cleanup = DownloadCleanup {
            available_models: &self.available_models,
            cancel_flags: &self.cancel_flags,
            model_id: model_id.clone(),
            generation,
            disarmed: false,
        };
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(&model_id) {
                model.is_downloading = true;
            }
        }

        info!(
            "Downloading HF model {} from {}@{} ({})",
            model_id, repo_id, revision, filename
        );

        // Download chunks in parallel (default is 1 = sequential). Throughput
        // scales near-linearly with this count because each connection is capped
        // (~8 MB/s observed per stream), so we stack several to approach the
        // link's real bandwidth. 8 stays light on CPU/RAM (~80 MB peak buffers)
        // even on older machines and is browser-like in connection count.
        let api = ApiBuilder::from_env()
            .with_progress(false)
            .with_max_files(8)
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to init Hugging Face API: {}", e))?;
        let repo = api.repo(Repo::with_revision(repo_id, RepoType::Model, revision));
        let progress = HfDownloadProgress::new(self.app_handle.clone(), model_id.clone());
        match repo
            .download_with_progress_cancellable(&filename, progress, cancel_token.clone())
            .await
        {
            Ok(path) => {
                // hf-hub renames the temp file into the cache before it returns.
                // Check the bytes here, before update_download_status marks the
                // model downloaded. No catalog hash keeps the old behaviour.
                if let Some(expected) = expected_sha256 {
                    self.verify_hf_download(&model_id, path, expected).await?;
                }
            }
            Err(hf_hub::api::tokio::ApiError::Cancelled) => {
                // User cancelled. hf-hub leaves the partially downloaded
                // `.sync.part` in the shared cache, so a later attempt resumes
                // instead of restarting. This generation's guard clears
                // is_downloading only while its token is still the stored one.
                // `cancel_download` already emitted `model-download-cancelled`.
                info!("HF download cancelled for: {}", model_id);
                return Ok(());
            }
            Err(e) => {
                // Keep `e` as the source so the failure cause can be read from it.
                let message = format!("Hugging Face download failed: {}", e);
                return Err(anyhow::Error::new(e).context(message));
            }
        }

        cleanup.disarmed = true;
        // hf-hub already renamed the temp file into the cache, and
        // verify_hf_download (when a hash is pinned) has passed. Keep those
        // bytes: deleting a verified file would force a full re-download.
        // cancel_download already emitted model-download-cancelled, so a
        // cancel after the rename emits nothing here. The file stays, and
        // update_download_status reports it downloaded.
        let cancelled = cancel_token.is_cancelled();
        let owned = release_owned_download(
            &self.available_models,
            &self.cancel_flags,
            &model_id,
            generation,
        );
        self.update_download_status()?;
        if owned && !cancelled {
            let _ = self.app_handle.emit("model-download-complete", &model_id);
        }
        if cancelled {
            info!("HF download cancelled after verify for: {}", model_id);
        } else {
            info!("HF model {} downloaded", model_id);
        }
        Ok(())
    }

    pub async fn download_model(&self, model_id: &str) -> Result<()> {
        let model_info = {
            let models = self.available_models.lock().unwrap();
            models.get(model_id).cloned()
        };

        let model_info =
            model_info.ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        // Before any Hugging Face or direct-URL request.
        if held_model(model_id, &model_info.source, crate::catalog::LEGAL_HOLD_IDS) {
            return Err(anyhow::anyhow!(
                "Model {} is on legal hold and cannot be downloaded",
                model_id
            ));
        }

        // Licence withhold. A three-part id names a catalog repo; a Hugging Face
        // source is checked on its repo. The hold list itself is `held_model`.
        let id_withheld = match model_id.splitn(3, '/').collect::<Vec<_>>().as_slice() {
            [org, name, _file] => crate::catalog::repo_withheld(&format!("{org}/{name}")),
            _ => false,
        };
        let source_withheld = matches!(&model_info.source,
            ModelSource::HuggingFace { repo_id, .. } if crate::catalog::repo_withheld(repo_id));
        if id_withheld || source_withheld {
            return Err(anyhow::anyhow!(
                "Model {} is withheld (legal hold or license not cleared)",
                model_id
            ));
        }

        let (url, expected_sha256) = match &model_info.source {
            ModelSource::Url { url, sha256 } => (url.clone(), sha256.clone()),
            ModelSource::HuggingFace { sha256, .. } => {
                let Some(fetch) = hf_fetch_target(&model_info) else {
                    return Err(anyhow::anyhow!("No download source for model"));
                };
                return self
                    .download_hf_model(&model_info, fetch, sha256.clone())
                    .await;
            }
            ModelSource::Local => {
                return Err(anyhow::anyhow!("No download source for model"));
            }
        };
        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));

        // Don't download if complete version already exists
        if model_path.exists() {
            // Clean up any partial file that might exist
            if partial_path.exists() {
                let _ = fs::remove_file(&partial_path);
            }
            self.update_download_status()?;
            return Ok(());
        }

        // Check if we have a partial download to resume
        let mut resume_from = if partial_path.exists() {
            let size = partial_path.metadata()?.len();
            info!("Resuming download of model {} from byte {}", model_id, size);
            size
        } else {
            info!("Starting fresh download of model {} from {}", model_id, url);
            0
        };

        // Register before marking so a status refresh in between sees the live
        // token. The guard removes this generation only.
        let (generation, cancel_token) = self.register_download_cancel(model_id);
        let mut cleanup = DownloadCleanup {
            available_models: &self.available_models,
            cancel_flags: &self.cancel_flags,
            model_id: model_id.to_string(),
            generation,
            disarmed: false,
        };
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(model_id) {
                model.is_downloading = true;
            }
        }

        // Create HTTP client with range request for resuming
        let client = reqwest::Client::new();
        let mut request = client.get(&url);

        if resume_from > 0 {
            request = request.header("Range", format!("bytes={}-", resume_from));
        }

        let mut response = request.send().await?;

        // If we tried to resume but server returned 200 (not 206 Partial Content),
        // the server doesn't support range requests. Delete partial file and restart
        // fresh to avoid file corruption (appending full file to partial).
        if resume_from > 0 && response.status() == reqwest::StatusCode::OK {
            warn!(
                "Server doesn't support range requests for model {}, restarting download",
                model_id
            );
            drop(response);
            let _ = fs::remove_file(&partial_path);

            // Reset resume_from since we're starting fresh
            resume_from = 0;

            // Restart download without range header
            response = client.get(&url).send().await?;
        }

        // Check for success or partial content status
        if !response.status().is_success()
            && response.status() != reqwest::StatusCode::PARTIAL_CONTENT
        {
            return Err(anyhow::anyhow!(
                "Failed to download model: HTTP {}",
                response.status()
            ));
        }

        let total_size = if resume_from > 0 {
            // For resumed downloads, add the resume point to content length
            resume_from + response.content_length().unwrap_or(0)
        } else {
            response.content_length().unwrap_or(0)
        };

        let mut downloaded = resume_from;
        let mut stream = response.bytes_stream();

        // Open file for appending if resuming, or create new if starting fresh
        let mut file = if resume_from > 0 {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&partial_path)?
        } else {
            std::fs::File::create(&partial_path)?
        };

        // Emit initial progress
        let initial_progress = DownloadProgress {
            model_id: model_id.to_string(),
            downloaded,
            total: total_size,
            percentage: if total_size > 0 {
                (downloaded as f64 / total_size as f64) * 100.0
            } else {
                0.0
            },
        };
        let _ = self
            .app_handle
            .emit("model-download-progress", &initial_progress);

        // Throttle progress events to max 10/sec (100ms intervals)
        let mut last_emit = Instant::now();
        let throttle_duration = Duration::from_millis(100);

        // Download with progress
        while let Some(chunk) = stream.next().await {
            // Check if download was cancelled
            if cancel_token.is_cancelled() {
                drop(file);
                info!("Download cancelled for: {}", model_id);
                // Keep partial file for resume functionality.
                // Guard handles is_downloading + cancel_flags cleanup on drop.
                return Ok(());
            }

            let chunk = chunk?;

            file.write_all(&chunk)?;
            downloaded += chunk.len() as u64;

            let percentage = if total_size > 0 {
                (downloaded as f64 / total_size as f64) * 100.0
            } else {
                0.0
            };

            // Emit progress event (throttled to avoid UI freeze)
            if last_emit.elapsed() >= throttle_duration {
                let progress = DownloadProgress {
                    model_id: model_id.to_string(),
                    downloaded,
                    total: total_size,
                    percentage,
                };
                let _ = self.app_handle.emit("model-download-progress", &progress);
                last_emit = Instant::now();
            }
        }

        // Emit final progress to ensure 100% is shown
        let final_progress = DownloadProgress {
            model_id: model_id.to_string(),
            downloaded,
            total: total_size,
            percentage: if total_size > 0 {
                (downloaded as f64 / total_size as f64) * 100.0
            } else {
                100.0
            },
        };
        let _ = self
            .app_handle
            .emit("model-download-progress", &final_progress);

        file.flush()?;
        drop(file); // Ensure file is closed before moving

        // Verify downloaded file size matches expected size
        if total_size > 0 {
            let actual_size = partial_path.metadata()?.len();
            if actual_size != total_size {
                // Download is incomplete/corrupted - delete partial and return error
                let _ = fs::remove_file(&partial_path);
                return Err(anyhow::anyhow!(
                    "Download incomplete: expected {} bytes, got {} bytes",
                    total_size,
                    actual_size
                ));
            }
        }

        // Verify SHA256 checksum. Runs in a blocking thread so the async executor is not
        // stalled while hashing large model files (up to 1.6 GB). A hash mismatch deletes
        // the partial inside verify_sha256 so the next attempt starts fresh; a read error
        // deletes nothing.
        let _ = self.app_handle.emit("model-verification-started", model_id);
        info!("Verifying SHA256 for model {}...", model_id);
        let verify_path = partial_path.clone();
        let verify_expected = expected_sha256.clone();
        let verify_model_id = model_id.to_string();
        let verify_result = tokio::task::spawn_blocking(move || {
            Self::verify_sha256(&verify_path, verify_expected.as_deref(), &verify_model_id)
        })
        .await
        .map_err(|e| anyhow::anyhow!("SHA256 task panicked: {}", e))?;
        verify_result?;
        let _ = self
            .app_handle
            .emit("model-verification-completed", model_id);

        // Handle directory-based models (extract tar.gz) vs file-based models
        if model_info.is_directory {
            // Track that this model is being extracted
            {
                let mut extracting = self.extracting_models.lock().unwrap();
                extracting.insert(model_id.to_string());
            }

            // Emit extraction started event
            let _ = self.app_handle.emit("model-extraction-started", model_id);
            info!("Extracting archive for directory-based model: {}", model_id);

            // Use a temporary extraction directory to ensure atomic operations
            let temp_extract_dir = self
                .models_dir
                .join(format!("{}.extracting", &model_info.filename));
            let final_model_dir = self.models_dir.join(&model_info.filename);

            // Clean up any previous incomplete extraction
            if temp_extract_dir.exists() {
                let _ = fs::remove_dir_all(&temp_extract_dir);
            }

            // Create temporary extraction directory
            fs::create_dir_all(&temp_extract_dir)?;

            // Extract to the temporary directory first
            let unpack_res: std::io::Result<()> = if url.ends_with(".tar.bz2") {
                std::process::Command::new("tar")
                    .args(["-xjf"])
                    .arg(&partial_path)
                    .arg("-C")
                    .arg(&temp_extract_dir)
                    .status()
                    .and_then(|s| {
                        s.success()
                            .then_some(())
                            .ok_or_else(|| std::io::Error::other("tar failed"))
                    })
            } else {
                Archive::new(GzDecoder::new(File::open(&partial_path)?)).unpack(&temp_extract_dir)
            };
            unpack_res.map_err(|e| {
                let error_msg = format!("Failed to extract archive: {}", e);
                // Clean up failed extraction
                let _ = fs::remove_dir_all(&temp_extract_dir);
                // Delete the corrupt partial file so the next download attempt starts fresh
                // instead of resuming from a broken archive (issue #858).
                let _ = fs::remove_file(&partial_path);
                // Remove from extracting set
                {
                    let mut extracting = self.extracting_models.lock().unwrap();
                    extracting.remove(model_id);
                }
                let _ = self.app_handle.emit(
                    "model-extraction-failed",
                    &serde_json::json!({
                        "model_id": model_id,
                        "error": error_msg
                    }),
                );
                anyhow::anyhow!(error_msg)
            })?;

            // Find the actual extracted directory (archive might have a nested structure)
            let extracted_dirs: Vec<_> = fs::read_dir(&temp_extract_dir)?
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
                .collect();

            if extracted_dirs.len() == 1 {
                // Single directory extracted, move it to the final location
                let source_dir = extracted_dirs[0].path();
                if final_model_dir.exists() {
                    fs::remove_dir_all(&final_model_dir)?;
                }
                fs::rename(&source_dir, &final_model_dir)?;
                // Clean up temp directory
                let _ = fs::remove_dir_all(&temp_extract_dir);
            } else {
                // Multiple items or no directories, rename the temp directory itself
                if final_model_dir.exists() {
                    fs::remove_dir_all(&final_model_dir)?;
                }
                fs::rename(&temp_extract_dir, &final_model_dir)?;
            }

            info!("Successfully extracted archive for model: {}", model_id);
            // Remove from extracting set
            {
                let mut extracting = self.extracting_models.lock().unwrap();
                extracting.remove(model_id);
            }
            // Emit extraction completed event
            let _ = self.app_handle.emit("model-extraction-completed", model_id);

            // Remove the downloaded tar.gz file
            let _ = fs::remove_file(&partial_path);
        } else {
            // Move partial file to final location for file-based models
            fs::rename(&partial_path, &model_path)?;
        }

        // Size check and verify_sha256 already returned Ok, and the partial
        // was renamed into place above (file, or extracted directory). Keep
        // that file: it is the finished model. cancel_download already emitted
        // model-download-cancelled, so a cancel after the rename emits nothing
        // here. The file stays, and a later status refresh reports it downloaded.
        cleanup.disarmed = true;
        let cancelled = cancel_token.is_cancelled();
        let owned = release_owned_download(
            &self.available_models,
            &self.cancel_flags,
            model_id,
            generation,
        );
        if owned {
            if let Some(model) = self.available_models.lock().unwrap().get_mut(model_id) {
                model.is_downloaded = true;
                model.partial_size = 0;
            }
            if !cancelled {
                let _ = self.app_handle.emit("model-download-complete", model_id);
            }
        }

        if cancelled {
            info!("Download cancelled after verify for: {}", model_id);
        } else if owned {
            info!(
                "Successfully downloaded model {} to {:?}",
                model_id, model_path
            );
        }

        Ok(())
    }

    pub fn delete_model(&self, model_id: &str) -> Result<()> {
        debug!("ModelManager: delete_model called for: {}", model_id);

        let model_info = {
            let models = self.available_models.lock().unwrap();
            models.get(model_id).cloned()
        };

        let model_info =
            model_info.ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        debug!("ModelManager: Found model info: {:?}", model_info);

        if let ModelSource::HuggingFace {
            repo_id, revision, ..
        } = &model_info.source
        {
            // Cached at <cache>/models--org--name/snapshots/<rev>/<file>; remove only this
            // model's file entry and its blob if no remaining snapshot entry uses it.
            let cache = self.hf_cache();
            let deleted = delete_hf_cached_file(&cache, repo_id, revision, &model_info.filename)?;
            if !deleted {
                return Err(anyhow::anyhow!("No model files found to delete"));
            }
            // Only once the files are gone, so a failed delete keeps the model verified.
            let _ = fs::remove_file(self.verified_marker_path(model_id));
            self.update_download_status()?;
            let _ = self.app_handle.emit("model-deleted", model_id);
            return Ok(());
        }

        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));
        debug!("ModelManager: Model path: {:?}", model_path);
        debug!("ModelManager: Partial path: {:?}", partial_path);

        let mut deleted_something = false;

        if model_info.is_directory {
            // Delete complete model directory if it exists
            if model_path.exists() && model_path.is_dir() {
                info!("Deleting model directory at: {:?}", model_path);
                fs::remove_dir_all(&model_path)?;
                info!("Model directory deleted successfully");
                deleted_something = true;
            }
        } else {
            // Delete complete model file if it exists
            if model_path.exists() {
                info!("Deleting model file at: {:?}", model_path);
                fs::remove_file(&model_path)?;
                info!("Model file deleted successfully");
                deleted_something = true;
            }
        }

        // Delete partial file if it exists (same for both types)
        if partial_path.exists() {
            info!("Deleting partial file at: {:?}", partial_path);
            fs::remove_file(&partial_path)?;
            info!("Partial file deleted successfully");
            deleted_something = true;
        }

        if !deleted_something {
            return Err(anyhow::anyhow!("No model files found to delete"));
        }

        // Custom models should be removed from the list entirely since they
        // have no download URL and can't be re-downloaded
        if model_info.is_custom {
            let mut models = self.available_models.lock().unwrap();
            models.remove(model_id);
            debug!("ModelManager: removed custom model from available models");
        } else {
            // Update download status (marks predefined models as not downloaded)
            self.update_download_status()?;
            debug!("ModelManager: download status updated");
        }

        // Emit event to notify UI
        let _ = self.app_handle.emit("model-deleted", model_id);

        Ok(())
    }

    pub fn get_model_path(&self, model_id: &str) -> Result<PathBuf> {
        let model_info = self
            .get_model_info(model_id)
            .ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        if !model_info.is_downloaded {
            return Err(anyhow::anyhow!("Model not available: {}", model_id));
        }

        // Ensure we don't return partial files/directories
        if model_info.is_downloading {
            return Err(anyhow::anyhow!(
                "Model is currently downloading: {}",
                model_id
            ));
        }

        if let ModelSource::HuggingFace {
            repo_id,
            revision,
            sha256,
        } = &model_info.source
        {
            // Re-check the pin at load time: the HF cache is shared with other tools.
            if sha256.is_some()
                && !self.hf_is_downloaded(
                    model_id,
                    repo_id,
                    revision,
                    &model_info.filename,
                    sha256.as_deref(),
                )
            {
                return Err(anyhow::anyhow!(
                    "Model {} no longer matches its verified download; download it again",
                    model_id
                ));
            }
            return hf_cached_path_in(&self.hf_cache(), repo_id, revision, &model_info.filename)
                .ok_or_else(|| {
                    anyhow::anyhow!("Complete model file not found in HF cache: {}", model_id)
                });
        }

        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));

        if model_info.is_directory {
            // For directory-based models, ensure the directory exists and is complete
            if model_path.exists() && model_path.is_dir() && !partial_path.exists() {
                Ok(model_path)
            } else {
                Err(anyhow::anyhow!(
                    "Complete model directory not found: {}",
                    model_id
                ))
            }
        } else {
            // For file-based models (existing logic)
            if model_path.exists() && !partial_path.exists() {
                Ok(model_path)
            } else {
                Err(anyhow::anyhow!(
                    "Complete model file not found: {}",
                    model_id
                ))
            }
        }
    }

    /// Assigns a fresh generation and stores its cancel token under `model_id`,
    /// replacing any previous download of that model.
    fn register_download_cancel(&self, model_id: &str) -> (u64, CancellationToken) {
        let generation = self
            .next_download_generation
            .fetch_add(1, Ordering::Relaxed);
        let token = CancellationToken::new();
        self.cancel_flags.lock().unwrap().insert(
            model_id.to_string(),
            DownloadCancel {
                generation,
                token: token.clone(),
            },
        );
        (generation, token)
    }

    pub fn cancel_download(&self, model_id: &str) -> Result<()> {
        debug!("ModelManager: cancel_download called for: {}", model_id);

        // Trigger the cancellation token to stop the download. The HF path
        // aborts its in-flight chunk tasks and unwinds promptly; the URL path
        // observes it on the next chunk of its stream loop. The token stays in
        // the map until that generation's cleanup runs, so a newer download is
        // not removed by the one we just cancelled.
        {
            let flags = self.cancel_flags.lock().unwrap();
            if let Some(slot) = flags.get(model_id) {
                slot.token.cancel();
                info!("Cancellation token triggered for: {}", model_id);
            } else {
                warn!("No active download found for: {}", model_id);
            }
        }

        // Update state immediately for UI responsiveness
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(model_id) {
                model.is_downloading = false;
            }
        }

        // Update download status to reflect current state
        self.update_download_status()?;

        // Emit cancellation event so all UI components can clear their state
        let _ = self.app_handle.emit("model-download-cancelled", model_id);

        info!("Download cancellation initiated for: {}", model_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn download_failures_map_to_a_typed_cause() {
        let full = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::StorageFull))
            .context("writing the partial file");
        assert_eq!(
            download_failure_cause(&full),
            DownloadFailureCause::DiskSpace
        );

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("model.bin");
        fs::write(&path, b"not the model").unwrap();
        let mismatch = ModelManager::verify_sha256(&path, Some(&"0".repeat(64)), "m").unwrap_err();
        assert_eq!(
            download_failure_cause(&mismatch),
            DownloadFailureCause::Checksum
        );

        // A builder error is still a reqwest::Error; no network call is made.
        let request = reqwest::Client::new().get("not a url").build().unwrap_err();
        assert_eq!(
            download_failure_cause(&anyhow::Error::new(request)),
            DownloadFailureCause::Network
        );

        // hf-hub carries its own reqwest (0.12), not the 0.13 this crate uses, so its
        // errors are built with the 0.12 dev-dependency. Neither call touches the network.
        let hf_request = || {
            hf_hub::api::tokio::ApiError::from(
                reqwest_hf::Client::new()
                    .get("not a url")
                    .build()
                    .unwrap_err(),
            )
        };
        assert_eq!(
            download_failure_cause(&anyhow::Error::new(hf_request()).context("Hugging Face")),
            DownloadFailureCause::Network
        );
        let retries = hf_hub::api::tokio::ApiError::TooManyRetries(Box::new(hf_request()));
        assert_eq!(
            download_failure_cause(&anyhow::Error::new(retries).context("Hugging Face download")),
            DownloadFailureCause::Network
        );

        let other = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(download_failure_cause(&other), DownloadFailureCause::Other);
        assert_eq!(
            download_failure_cause(&anyhow::anyhow!("Model not found: x")),
            DownloadFailureCause::Other
        );
    }

    #[test]
    fn verified_marker_is_one_file_in_the_models_dir() {
        let name =
            verified_marker_name("handy-computer/whisper-small-gguf/whisper-small-Q8_0.gguf");
        assert_eq!(
            name,
            "f122d7e798dac0c2a776216a28eb93d0ab2146a37864ebc0a5d3290ef786d23e.verified"
        );
        assert!(!name.contains('/'));
        assert_ne!(
            verified_marker_name("a/b/c"),
            verified_marker_name("a__b/c")
        );
    }

    fn sample_stamp(path: &str, len: u64, mtime_secs: u64) -> BlobStamp {
        BlobStamp {
            canonical_path: path.to_string(),
            len,
            mtime_secs,
            mtime_nanos: 0,
            dev_ino: Some((7, 9)),
        }
    }

    #[test]
    fn test_is_hf_downloaded_pure() {
        let path = "/cache/models--org--name/blobs/blob123";
        let stamp = sample_stamp(path, 4, 10);
        let marker = format_verified_marker("abc", "blob123", &stamp);

        // no hash -> file exists decides
        assert!(is_hf_downloaded_pure(true, None, None, None));
        assert!(!is_hf_downloaded_pure(false, None, None, None));

        // hash + matching identity -> downloaded
        assert!(is_hf_downloaded_pure(
            true,
            Some(&marker),
            Some("abc"),
            Some(&stamp)
        ));

        // same basename, different canonical path -> not
        let other = sample_stamp("/cache/models--other--repo/blobs/blob123", 4, 10);
        assert!(!is_hf_downloaded_pure(
            true,
            Some(&marker),
            Some("abc"),
            Some(&other)
        ));

        // matching marker but the snapshot blob cannot be resolved -> not
        assert!(!is_hf_downloaded_pure(
            true,
            Some(&marker),
            Some("abc"),
            None
        ));

        // uppercase/whitespace hash in marker or catalog -> still matches
        let upper = format_verified_marker(" ABC ", "blob123", &stamp);
        assert!(is_hf_downloaded_pure(
            true,
            Some(&upper),
            Some("abc"),
            Some(&stamp)
        ));
        assert!(is_hf_downloaded_pure(
            true,
            Some(&marker),
            Some(" ABC "),
            Some(&stamp)
        ));

        // hash + missing marker -> not
        assert!(!is_hf_downloaded_pure(
            true,
            None,
            Some("abc"),
            Some(&stamp)
        ));

        // hash + stale marker hash -> not
        let stale = format_verified_marker("def", "blob123", &stamp);
        assert!(!is_hf_downloaded_pure(
            true,
            Some(&stale),
            Some("abc"),
            Some(&stamp)
        ));

        // hash + matching marker but file missing -> not
        assert!(!is_hf_downloaded_pure(
            false,
            Some(&marker),
            Some("abc"),
            Some(&stamp)
        ));

        // old two-line marker is not verified
        assert!(!is_hf_downloaded_pure(
            true,
            Some("abc\nblob123"),
            Some("abc"),
            Some(&stamp)
        ));
    }

    const PINNED_REV: &str = "bc640142c66e1fdd12af0bd68f40445458f3869b";

    fn qwen_snapshot(root: &Path, revision: &str, filename: &str) -> PathBuf {
        let repo = root.join("models--Qwen--Qwen3-4B-GGUF");
        let snap = repo.join("snapshots").join(revision);
        fs::create_dir_all(&snap).unwrap();
        let snapshot_file = snap.join(filename);
        // The real cache stores this name as a symlink to blobs/<sha>.
        #[cfg(unix)]
        {
            let blobs = repo.join("blobs");
            fs::create_dir_all(&blobs).unwrap();
            let blob = blobs.join("abc123");
            fs::write(&blob, b"gguf").unwrap();
            std::os::unix::fs::symlink(&blob, &snapshot_file).unwrap();
        }
        #[cfg(not(unix))]
        {
            fs::write(&snapshot_file, b"gguf").unwrap();
        }
        snapshot_file
    }

    #[test]
    fn pinned_commit_snapshot_resolves_without_refs() {
        let tmp = TempDir::new().unwrap();
        let filename = "Qwen3-4B-Q4_K_M.gguf";
        let snapshot_file = qwen_snapshot(tmp.path(), PINNED_REV, filename);
        // No refs/ directory. hf-hub's lookup would miss this.
        let got = hf_commit_snapshot(tmp.path(), "Qwen/Qwen3-4B-GGUF", PINNED_REV, filename)
            .expect("snapshot file");
        assert_eq!(got, snapshot_file);
    }

    #[test]
    fn branch_revision_without_refs_is_none() {
        let tmp = TempDir::new().unwrap();
        let filename = "Qwen3-4B-Q4_K_M.gguf";
        qwen_snapshot(tmp.path(), "main", filename);
        assert!(hf_commit_snapshot(tmp.path(), "Qwen/Qwen3-4B-GGUF", "main", filename).is_none());
    }

    #[test]
    fn pinned_commit_without_snapshot_file_is_none() {
        let tmp = TempDir::new().unwrap();
        assert!(hf_commit_snapshot(
            tmp.path(),
            "Qwen/Qwen3-4B-GGUF",
            PINNED_REV,
            "Qwen3-4B-Q4_K_M.gguf",
        )
        .is_none());
    }

    fn fake_cache_snapshot(
        root: &Path,
        repo_id: &str,
        revision: &str,
        filename: &str,
        bytes: &[u8],
    ) -> PathBuf {
        let path = root
            .join(format!("models--{}", repo_id.replace('/', "--")))
            .join("snapshots")
            .join(revision)
            .join(filename);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn adopts_same_hash_file_from_another_snapshot_of_the_same_repo() {
        let tmp = TempDir::new().unwrap();
        let repo = "handy-computer/whisper-tiny-gguf";
        let filename = "whisper-tiny-Q8_0.gguf";
        let bytes = b"fake gguf bytes";
        let sha = digest(bytes);
        // Downloaded under `main` before the row was pinned to a commit.
        let main = fake_cache_snapshot(tmp.path(), repo, "main", filename, bytes);

        let pinned = hf_snapshot_path(tmp.path(), repo, PINNED_REV, filename).unwrap();
        assert!(!pinned.exists());
        let stamp = recover_pinned_snapshot(tmp.path(), repo, PINNED_REV, filename, None, &sha)
            .expect("adopted from the other snapshot");

        assert_eq!(fs::read(&pinned).unwrap(), bytes.to_vec());
        assert_eq!(
            fs::canonicalize(&pinned).unwrap(),
            PathBuf::from(&stamp.canonical_path)
        );
        assert!(main.is_file(), "the original snapshot is left in place");
        assert!(is_hf_downloaded_pure(
            pinned.is_file(),
            Some(&verified_marker_body(&sha, &stamp)),
            Some(&sha),
            Some(&snapshot_blob_stamp(&pinned).unwrap())
        ));
    }

    #[test]
    fn verifies_once_and_writes_marker_when_a_row_gains_a_hash() {
        let tmp = TempDir::new().unwrap();
        let repo = "handy-computer/whisper-tiny-gguf";
        let filename = "whisper-tiny-Q8_0.gguf";
        let bytes = b"fake gguf bytes";
        let sha = digest(bytes);
        let pinned = fake_cache_snapshot(tmp.path(), repo, PINNED_REV, filename, bytes);

        // A hash appeared on the row, so the marker-less file is not downloaded yet.
        let current = snapshot_blob_stamp(&pinned).unwrap();
        assert!(!is_hf_downloaded_pure(
            true,
            None,
            Some(&sha),
            Some(&current)
        ));

        let stamp = recover_pinned_snapshot(tmp.path(), repo, PINNED_REV, filename, None, &sha)
            .expect("verified in place");
        // Verified where it already was: nothing was linked or copied.
        assert_eq!(
            fs::canonicalize(&pinned).unwrap(),
            PathBuf::from(&stamp.canonical_path)
        );
        // The marker the caller writes is what makes the pure rule say downloaded.
        assert!(is_hf_downloaded_pure(
            true,
            Some(&verified_marker_body(&sha, &stamp)),
            Some(&sha),
            Some(&snapshot_blob_stamp(&pinned).unwrap())
        ));
    }

    #[test]
    fn adopts_same_hash_file_from_the_old_repo_after_a_switch() {
        let tmp = TempDir::new().unwrap();
        let old_repo = "handy-computer/whisper-tiny-gguf";
        let new_repo = "coco-research/whisper-tiny-gguf";
        let filename = "whisper-tiny-Q8_0.gguf";
        let bytes = b"fake gguf bytes";
        let sha = digest(bytes);
        let old = fake_cache_snapshot(tmp.path(), old_repo, PINNED_REV, filename, bytes);
        // The catalog id still names the old repo; `source_repo` moved the download.
        let model_id = format!("{old_repo}/{filename}");
        let catalog_repo = repo_from_model_id(&model_id, filename);
        assert_eq!(catalog_repo, Some(old_repo));

        let pinned = hf_snapshot_path(tmp.path(), new_repo, PINNED_REV, filename).unwrap();
        assert!(!pinned.exists());
        let stamp = recover_pinned_snapshot(
            tmp.path(),
            new_repo,
            PINNED_REV,
            filename,
            catalog_repo,
            &sha,
        )
        .expect("adopted from the old repo");

        assert_eq!(fs::read(&pinned).unwrap(), bytes.to_vec());
        assert!(old.is_file(), "the old copy is left in place");
        assert!(is_hf_downloaded_pure(
            true,
            Some(&verified_marker_body(&sha, &stamp)),
            Some(&sha),
            Some(&snapshot_blob_stamp(&pinned).unwrap())
        ));
    }

    #[test]
    fn never_adopts_a_file_whose_hash_differs() {
        let tmp = TempDir::new().unwrap();
        let repo = "handy-computer/whisper-tiny-gguf";
        let filename = "whisper-tiny-Q8_0.gguf";
        let sha = digest(b"the bytes the catalog pins");
        let wrong = fake_cache_snapshot(tmp.path(), repo, "main", filename, b"other bytes");

        assert!(
            recover_pinned_snapshot(tmp.path(), repo, PINNED_REV, filename, None, &sha).is_none()
        );

        let pinned = hf_snapshot_path(tmp.path(), repo, PINNED_REV, filename).unwrap();
        assert!(!pinned.exists(), "nothing was adopted");
        assert_eq!(fs::read(&wrong).unwrap(), b"other bytes".to_vec());
        assert!(!is_hf_downloaded_pure(false, None, Some(&sha), None));
    }

    #[test]
    fn sha256_matches_catalog_hash_and_rejects_different_bytes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("blob");
        fs::write(&path, b"hello").unwrap();
        let (digest, _) = ModelManager::compute_sha256(&fs::canonicalize(&path).unwrap()).unwrap();
        assert_eq!(sha256_matches(&path, &digest).unwrap(), true);
        fs::write(&path, b"hello!").unwrap();
        assert_eq!(sha256_matches(&path, &digest).unwrap(), false);
        assert!(path.is_file(), "a mismatch must not delete the file");
    }

    #[test]
    fn commit_snapshot_rejects_parent_segment() {
        let tmp = TempDir::new().unwrap();
        // `snapshots/<rev>/../x` is `snapshots/x`, outside the commit directory.
        let outside = tmp
            .path()
            .join("models--Qwen--Qwen3-4B-GGUF")
            .join("snapshots")
            .join("x");
        fs::create_dir_all(outside.parent().unwrap()).unwrap();
        fs::write(&outside, b"nope").unwrap();
        assert!(hf_commit_snapshot(tmp.path(), "Qwen/Qwen3-4B-GGUF", PINNED_REV, "../x").is_none());
    }

    #[test]
    fn marker_rejects_len_or_mtime_change_and_old_two_line_marker() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("blob");
        fs::write(&path, b"hello").unwrap();
        let set_mtime = |secs| {
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        set_mtime(1_700_000_000);

        let canonical = fs::canonicalize(&path).unwrap();
        let (digest, stamp) = ModelManager::compute_sha256(&canonical).unwrap();
        let blob_name = canonical
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let marker = format_verified_marker(&digest, &blob_name, &stamp);
        let current = snapshot_blob_stamp(&path).unwrap();
        assert!(is_hf_downloaded_pure(
            true,
            Some(&marker),
            Some(&digest),
            Some(&current)
        ));
        assert!(
            !is_hf_downloaded_pure(
                true,
                Some(&format!("{digest}\n{blob_name}")),
                Some(&digest),
                Some(&current)
            ),
            "an old two-line marker is not verified"
        );

        // Length changed, mtime restored: still not the verified blob.
        fs::write(&path, b"hello!").unwrap();
        set_mtime(1_700_000_000);
        let changed_len = snapshot_blob_stamp(&path).unwrap();
        assert_ne!(changed_len.len, stamp.len);
        assert_eq!(changed_len.mtime_secs, stamp.mtime_secs);
        assert!(!is_hf_downloaded_pure(
            true,
            Some(&marker),
            Some(&digest),
            Some(&changed_len)
        ));

        // Same bytes, different mtime.
        fs::write(&path, b"hello").unwrap();
        set_mtime(1_800_000_000);
        let changed_mtime = snapshot_blob_stamp(&path).unwrap();
        assert_eq!(changed_mtime.len, stamp.len);
        assert_ne!(changed_mtime.mtime_secs, stamp.mtime_secs);
        assert!(!is_hf_downloaded_pure(
            true,
            Some(&marker),
            Some(&digest),
            Some(&changed_mtime)
        ));
    }

    #[test]
    fn test_effective_language_accepts_chinese_script_intent_for_zh_capability() {
        let languages = vec!["zh".to_string()];

        assert_eq!(effective_language("zh-Hans", &languages, false), "zh-Hans");
        assert_eq!(effective_language("zh-Hant", &languages, false), "zh-Hant");
    }

    #[test]
    fn test_effective_language_falls_back_to_canonical_chinese() {
        let languages = vec!["zh-Hant".to_string()];

        assert_eq!(effective_language("auto", &languages, false), "zh");
    }

    #[test]
    fn test_effective_language_resolves_bare_intent_to_concrete_locale() {
        // A model advertising full BCP-47 locales (e.g. Nemotron Streaming):
        // a bare intent must resolve to the exact code the engine expects, not
        // be handed back as the bare form the prompt table may not contain.
        let languages = vec![
            "en-US".to_string(),
            "en-GB".to_string(),
            "es-ES".to_string(),
            "zh-CN".to_string(),
            "ja-JP".to_string(),
        ];

        assert_eq!(effective_language("en", &languages, true), "en-US");
        assert_eq!(effective_language("es", &languages, true), "es-ES");
        // `zh`/`ja` have no bare entry in this model's table; resolve to locale.
        assert_eq!(effective_language("zh", &languages, true), "zh-CN");
        assert_eq!(effective_language("ja", &languages, true), "ja-JP");
        // An unsupported intent still auto-detects when the model can.
        assert_eq!(effective_language("fr", &languages, true), "auto");
    }

    #[test]
    fn test_effective_language_preserves_chinese_script_intent_for_locale_model() {
        // Script intents survive so Simplified/Traditional output conversion
        // still fires, even when the model advertises a regioned Chinese code.
        let languages = vec!["en-US".to_string(), "zh-CN".to_string()];

        assert_eq!(effective_language("zh-Hans", &languages, true), "zh-Hans");
        assert_eq!(effective_language("zh-Hant", &languages, true), "zh-Hant");
    }

    #[test]
    fn test_canonicalize_supported_languages_collapses_chinese_scripts() {
        let languages = canonicalize_supported_languages(
            vec!["en", "zh", "zh-Hans", "zh-Hant", "yue"]
                .into_iter()
                .map(String::from)
                .collect(),
        );

        assert_eq!(languages, vec!["en", "zh", "yue"]);
    }

    fn build_test_gguf_string_metadata(kvs: &[(&str, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"GGUF");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&(kvs.len() as u64).to_le_bytes());
        for (key, value) in kvs {
            push_gguf_str(&mut out, key);
            out.extend_from_slice(&8u32.to_le_bytes()); // GGUF string value type.
            push_gguf_str(&mut out, value);
        }
        out
    }

    #[test]
    fn test_discover_custom_transcribe_models() {
        let temp_dir = TempDir::new().unwrap();
        let models_dir = temp_dir.path().to_path_buf();

        // Create test .bin files
        let mut custom_file = File::create(models_dir.join("my-custom-model.bin")).unwrap();
        custom_file.write_all(b"fake model data").unwrap();

        let mut another_file = File::create(models_dir.join("whisper_medical_v2.bin")).unwrap();
        another_file.write_all(b"another fake model").unwrap();

        // Custom GGUF model (also supported by transcribe-cpp)
        let mut gguf_file = File::create(models_dir.join("my-gguf-model.gguf")).unwrap();
        gguf_file
            .write_all(&build_test_gguf_string_metadata(&[(
                "general.name",
                "Friendly GGUF Name",
            )]))
            .unwrap();

        // Create files that should be ignored
        File::create(models_dir.join(".hidden-model.bin")).unwrap(); // Hidden file
        File::create(models_dir.join("readme.txt")).unwrap(); // Non-model file
        File::create(models_dir.join("ggml-small.bin")).unwrap(); // Predefined filename
        File::create(models_dir.join("download.bin.partial")).unwrap(); // Partial download
        fs::create_dir(models_dir.join("some-directory.bin")).unwrap(); // Directory

        // Set up available_models with a predefined Whisper model
        let mut models = HashMap::new();
        models.insert(
            "small".to_string(),
            ModelInfo {
                id: "small".to_string(),
                name: "Whisper Small".to_string(),
                description: "Test".to_string(),
                filename: "ggml-small.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://example.com".to_string(),
                    sha256: None,
                },
                size_mb: 100,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.5,
                speed_score: 0.5,
                supports_translation: true,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                // Legacy entry: preserve the historical "Auto offered" behavior.
                // (Catalog GGUFs and on-disk probes derive this from metadata.)
                supports_language_detection: true,
            },
        );

        // Discover custom models
        ModelManager::discover_custom_transcribe_models(&models_dir, &mut models).unwrap();

        // Should have discovered 2 custom models (my-custom-model and whisper_medical_v2)
        assert!(models.contains_key("my-custom-model"));
        assert!(models.contains_key("whisper_medical_v2"));

        // Verify custom model properties
        let custom = models.get("my-custom-model").unwrap();
        assert_eq!(custom.name, "My Custom Model");
        assert_eq!(custom.filename, "my-custom-model.bin");
        assert!(matches!(custom.source, ModelSource::Local)); // Custom models have no remote source
        assert!(custom.is_downloaded);
        assert!(custom.is_custom);
        assert_eq!(custom.accuracy_score, 0.0);
        assert_eq!(custom.speed_score, 0.0);
        assert!(custom.supported_languages.is_empty());

        // Verify underscore handling
        let medical = models.get("whisper_medical_v2").unwrap();
        assert_eq!(medical.name, "Whisper Medical V2");

        // Verify .gguf models are discovered too (extension stripped for the id)
        assert!(models.contains_key("my-gguf-model"));
        let gguf = models.get("my-gguf-model").unwrap();
        assert_eq!(gguf.filename, "my-gguf-model.gguf");
        assert_eq!(gguf.name, "Friendly GGUF Name");
        assert!(gguf.is_custom);
        assert!(matches!(gguf.engine_type, EngineType::TranscribeCpp));

        // Should NOT have discovered hidden, non-model, predefined, partial, or directories
        assert!(!models.contains_key(".hidden-model"));
        assert!(!models.contains_key("readme"));
        assert!(!models.contains_key("download.bin"));
        assert!(!models.contains_key("some-directory"));
    }

    #[test]
    fn test_discover_custom_models_empty_dir() {
        let temp_dir = TempDir::new().unwrap();
        let models_dir = temp_dir.path().to_path_buf();

        let mut models = HashMap::new();
        let count_before = models.len();

        ModelManager::discover_custom_transcribe_models(&models_dir, &mut models).unwrap();

        // No new models should be added
        assert_eq!(models.len(), count_before);
    }

    #[test]
    fn test_discover_custom_models_nonexistent_dir() {
        let models_dir = PathBuf::from("/nonexistent/path/that/does/not/exist");

        let mut models = HashMap::new();
        let count_before = models.len();

        // Should not error, just return Ok
        let result = ModelManager::discover_custom_transcribe_models(&models_dir, &mut models);
        assert!(result.is_ok());
        assert_eq!(models.len(), count_before);
    }

    /// Fails if `id` stops being a builtin download from blob.handy.computer,
    /// so the hold test cannot drift onto an id the app does not ship.
    fn assert_builtin_blob_model(id: &str, url: &str) {
        assert!(url.starts_with("https://blob.handy.computer/"), "{url}");
        let src = include_str!("model.rs");
        assert!(
            src.contains(&format!("id: \"{id}\".to_string(),")),
            "{id} is not a builtin model id"
        );
        assert!(
            src.contains(&format!("url: \"{url}\".to_string(),")),
            "{url} is not a builtin download url"
        );
    }

    fn blob_model(id: &str, url: &str) -> ModelInfo {
        ModelInfo {
            id: id.to_string(),
            name: id.to_string(),
            description: String::new(),
            filename: format!("{id}.bin"),
            source: ModelSource::Url {
                url: url.to_string(),
                sha256: None,
            },
            size_mb: 1,
            is_downloaded: false,
            is_downloading: false,
            partial_size: 0,
            is_directory: false,
            engine_type: EngineType::TranscribeCpp,
            accuracy_score: 0.5,
            speed_score: 0.5,
            supports_translation: false,
            is_recommended: false,
            measured_best: None,
            supported_languages: vec!["en".to_string()],
            supports_language_selection: false,
            is_custom: false,
            supports_streaming: false,
            supports_language_detection: false,
        }
    }

    #[test]
    fn held_blob_handy_entry_is_not_offered_and_download_is_refused() {
        const HELD: &str = "small";
        const HELD_URL: &str = "https://blob.handy.computer/ggml-small.bin";
        const ALLOWED: &str = "medium";
        const ALLOWED_URL: &str = "https://blob.handy.computer/whisper-medium-q4_1.bin";
        assert_builtin_blob_model(HELD, HELD_URL);
        assert_builtin_blob_model(ALLOWED, ALLOWED_URL);

        let held = blob_model(HELD, HELD_URL);
        let allowed = blob_model(ALLOWED, ALLOWED_URL);
        let mut models = HashMap::new();
        models.insert(HELD.to_string(), held.clone());
        models.insert(ALLOWED.to_string(), allowed.clone());

        // No blob id is on LEGAL_HOLD_IDS today. Pass a list that names one.
        let hold: &[&str] = &[HELD];
        let offered = ModelManager::offered_speech_models(&models, hold);
        assert!(
            offered.iter().all(|m| m.id != HELD),
            "held blob id must not be offered"
        );
        assert!(
            offered.iter().any(|m| m.id == ALLOWED),
            "an allowed blob entry must still be offered"
        );
        assert!(
            held_model(HELD, &held.source, hold),
            "held blob download must be refused before any network request"
        );
        assert!(held_model(HELD, &held.source, &["SMALL"]));
        assert!(!held_model(ALLOWED, &allowed.source, hold));

        let today = ModelManager::offered_speech_models(&models, crate::catalog::LEGAL_HOLD_IDS);
        assert!(today.iter().any(|m| m.id == HELD));
        assert!(today.iter().any(|m| m.id == ALLOWED));
        assert!(!held_model(
            HELD,
            &held.source,
            crate::catalog::LEGAL_HOLD_IDS
        ));

        // download_model consults the hold list before either network client.
        let src = include_str!("model.rs");
        let start = src
            .find("pub async fn download_model")
            .expect("download_model");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    pub ")
            .map(|i| i + 1)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        let hold_at = body.find("held_model(").expect("hold check");
        let hf_at = body.find("download_hf_model(").expect("hf download");
        let http_at = body.find("reqwest::Client::new()").expect("url download");
        assert!(
            hold_at < hf_at && hold_at < http_at,
            "hold check must run before any download request"
        );
    }

    #[test]
    fn held_hugging_face_id_is_still_refused() {
        let repo = "handy-computer/SenseVoiceSmall-gguf";
        assert!(crate::catalog::model_on_legal_hold(repo));
        let source = ModelSource::HuggingFace {
            repo_id: repo.to_string(),
            revision: "main".to_string(),
            sha256: None,
        };
        let model_id = format!("{repo}/model.gguf");
        assert!(held_model(
            &model_id,
            &source,
            crate::catalog::LEGAL_HOLD_IDS
        ));
        let mut info = blob_model(&model_id, "https://example.invalid/not-fetched");
        info.source = source;
        let mut models = HashMap::new();
        models.insert(model_id, info);
        let offered = ModelManager::offered_speech_models(&models, crate::catalog::LEGAL_HOLD_IDS);
        assert!(
            offered.is_empty(),
            "held Hugging Face repo must not be offered"
        );
    }

    fn hf_model(id: &str, repo_id: &str, revision: &str, filename: &str) -> ModelInfo {
        let mut model = blob_model(id, "https://example.invalid/not-fetched");
        model.filename = filename.to_string();
        model.source = ModelSource::HuggingFace {
            repo_id: repo_id.to_string(),
            revision: revision.to_string(),
            sha256: None,
        };
        model
    }

    #[test]
    fn catalog_hugging_face_model_fetches_its_own_repo_and_pinned_revision() {
        let revision = "8b01fc77ac169a0a05c5c0332bbfe54acf65c26f";
        let model = hf_model(
            "handy-computer/canary-180m-flash-gguf/canary-180m-flash-Q4_K_M.gguf",
            "handy-computer/canary-180m-flash-gguf",
            revision,
            "canary-180m-flash-Q4_K_M.gguf",
        );
        assert_eq!(
            hf_fetch_target(&model),
            Some(HfFetchTarget {
                repo_id: "handy-computer/canary-180m-flash-gguf".to_string(),
                revision: revision.to_string(),
                filename: "canary-180m-flash-Q4_K_M.gguf".to_string(),
            })
        );
    }

    #[test]
    fn source_repo_fetches_that_repo_only() {
        let revision = "bc640142c66e1fdd12af0bd68f40445458f3869b";
        let model = hf_model(
            "handy-computer/example-gguf/example.gguf",
            "coco-research/example-gguf",
            revision,
            "example.gguf",
        );
        assert_eq!(
            hf_fetch_target(&model),
            Some(HfFetchTarget {
                repo_id: "coco-research/example-gguf".to_string(),
                revision: revision.to_string(),
                filename: "example.gguf".to_string(),
            })
        );
    }

    #[test]
    fn failed_hf_download_is_an_error_with_no_second_fetch() {
        assert!(hf_fetch_target(&blob_model(
            "small",
            "https://blob.handy.computer/ggml-small.bin",
        ))
        .is_none());

        let src = include_str!("model.rs");
        let at = src.find("fn hf_fetch_target(").expect("hf_fetch_target");
        let decision = &src[at..];
        let decision = &decision[..decision.find("\nfn hf_cached_path").expect("next")];
        assert!(!decision.contains("Vec") && !decision.contains("blob.handy.computer"));

        let start = src
            .find("async fn download_hf_model")
            .expect("download_hf_model");
        let body = &src[start..];
        let body = &body[..body
            .find("\n    pub async fn download_model")
            .expect("next")];
        assert_eq!(
            body.matches("download_with_progress_cancellable(").count(),
            1
        );
        // The download's own error arm: the first `Err(e) =>` after the single fetch call
        // (the verification of an existing file has an earlier one).
        let call_at = body
            .find("download_with_progress_cancellable(")
            .expect("fetch call");
        let err_at = call_at + body[call_at..].find("Err(e) =>").expect("error arm");
        let err_arm = &body[err_at..body.find("cleanup.disarmed").expect("success path")];
        assert!(err_arm.contains("return Err("));
        assert!(!err_arm.contains("download_with_progress"));
        assert!(!err_arm.contains("blob.handy.computer"));
    }

    #[test]
    fn test_local_cleanup_models_are_registered_but_not_speech_models() {
        let mut models = HashMap::new();
        ModelManager::seed_catalog_models(&mut models);
        #[cfg(feature = "speaker-split")]
        ModelManager::seed_speaker_models(&mut models);
        let speech = ModelManager::speech_models(&models);

        assert!(!speech.is_empty(), "speech models must still be listed");
        for id in ["Qwen/Qwen3-4B-GGUF/Qwen3-4B-Q4_K_M.gguf"] {
            // Registered with EngineType::LlamaCpp so get_model_info() returns it for
            // Models and Voice -> Words and clean-up download controls...
            let info = models.get(id).expect("{id} is not registered");
            assert!(matches!(info.engine_type, EngineType::LlamaCpp));
            // ...but never offered as a speech model.
            assert!(speech.iter().all(|m| m.id != id), "{id} is listed");
        }
        #[cfg(feature = "speaker-split")]
        for id in [
            ModelManager::PYANNOTE_SEGMENTATION_MODEL_ID,
            ModelManager::WESPEAKER_EMBEDDING_MODEL_ID,
        ] {
            assert!(
                speech.iter().all(|m| m.id != id),
                "speaker-split model {id} leaked into speech models"
            );
        }
        assert!(speech.iter().all(|m| m.engine_type.is_speech()));
    }

    // ── SHA256 verification tests ─────────────────────────────────────────────

    /// Helper: write `data` to a temp file and return (TempDir, path).
    /// TempDir must be kept alive for the duration of the test.
    fn write_temp_file(data: &[u8]) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("model.partial");
        let mut f = File::create(&path).unwrap();
        f.write_all(data).unwrap();
        (dir, path)
    }

    #[test]
    fn test_verify_sha256_skipped_when_none() {
        // Custom models have no expected hash — verification must be a no-op.
        let (_dir, path) = write_temp_file(b"anything");
        assert!(ModelManager::verify_sha256(&path, None, "custom").is_ok());
        assert!(
            path.exists(),
            "file must be untouched when verification is skipped"
        );
    }

    #[test]
    fn test_verify_sha256_passes_on_correct_hash() {
        // Compute the real hash so the test is self-consistent.
        let (_dir, path) = write_temp_file(b"hello world");
        let (actual, _) = ModelManager::compute_sha256(&path).unwrap();
        assert!(
            ModelManager::verify_sha256(&path, Some(&actual), "test_model").is_ok(),
            "should pass when hash matches"
        );
        assert!(
            path.exists(),
            "file must be kept on successful verification"
        );
    }

    #[test]
    fn test_verify_sha256_fails_and_deletes_partial_on_mismatch() {
        let (_dir, path) = write_temp_file(b"this is not the real model");
        let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";

        let (actual, _) = ModelManager::compute_sha256(&path).unwrap();
        let result = ModelManager::verify_sha256(&path, Some(wrong_hash), "bad_model");

        assert!(result.is_err(), "mismatch must return an error");
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("corrupt"),
            "error message should mention corruption"
        );
        assert!(
            message.contains(wrong_hash) && message.contains(&actual),
            "error must name the expected and actual hash, got {message}"
        );
        assert!(
            !path.exists(),
            "partial file must be deleted after hash mismatch"
        );
    }

    #[test]
    fn tampered_fixture_is_refused_and_not_marked_downloaded() {
        // verify_sha256 is the check download_hf_model runs before anything is
        // marked downloaded. A mismatch returns Err and removes the blob, and
        // no verified marker is written, so the pure downloaded decision is false.
        let (_dir, path) = write_temp_file(b"tampered fixture");
        let expected = "0000000000000000000000000000000000000000000000000000000000000000";

        let result = ModelManager::verify_sha256(&path, Some(expected), "tampered");

        assert!(
            result.is_err(),
            "bytes that do not match the pin are refused"
        );
        assert!(!path.exists(), "the bad blob is removed");
        assert!(
            !is_hf_downloaded_pure(path.exists(), None, Some(expected), None),
            "a refused file is not marked downloaded"
        );
    }

    #[test]
    fn test_verify_sha256_fails_and_deletes_partial_when_file_missing() {
        // Simulate a partial file that was already removed (e.g. disk full mid-download).
        let dir = TempDir::new().unwrap();
        let missing_path = dir.path().join("gone.partial");
        // Don't create the file — it should not exist.

        let result =
            ModelManager::verify_sha256(&missing_path, Some("anyexpectedhash"), "missing_model");

        assert!(result.is_err(), "missing file must return an error");
    }

    #[test]
    fn test_verify_sha256_read_error_does_not_remove_anything() {
        let dir = TempDir::new().unwrap();
        let dir_path = dir.path().join("a_directory");
        std::fs::create_dir(&dir_path).unwrap();

        let result = ModelManager::verify_sha256(&dir_path, Some("anyexpectedhash"), "dir_model");
        assert!(result.is_err());
        // The directory should still exist since read errors must not delete anything
        assert!(dir_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_verify_sha256_read_error_keeps_a_removable_link() {
        // A directory cannot be unlinked anyway, so also cover a path that can be:
        // opening a dangling link fails, and that read error must leave it alone.
        let dir = TempDir::new().unwrap();
        let link = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("missing"), &link).unwrap();

        let result = ModelManager::verify_sha256(&link, Some("anyexpectedhash"), "link_model");
        assert!(result.is_err());
        assert!(link.is_symlink(), "a read error must not delete the link");
    }

    #[cfg(unix)] // blob removal needs a dev/ino match, which is unix-only
    #[test]
    fn test_verify_sha256_defence_in_depth() {
        let dir = TempDir::new().unwrap();
        let expected_hash = "0000000000000000000000000000000000000000000000000000000000000000";

        let blobs_dir = dir.path().join("models--org--name").join("blobs");
        fs::create_dir_all(&blobs_dir).unwrap();
        let blob_path = blobs_dir.join(expected_hash);
        let mut f = File::create(&blob_path).unwrap();
        f.write_all(b"wrong content").unwrap();
        drop(f);

        let result = ModelManager::verify_sha256(&blob_path, Some(expected_hash), "test_model");
        assert!(result.is_err());
        assert!(
            !blob_path.exists(),
            "file inside 'blobs' directory should be removed"
        );

        let not_blobs_dir = dir.path().join("not_blobs");
        fs::create_dir(&not_blobs_dir).unwrap();
        let kept_path = not_blobs_dir.join(expected_hash);
        let mut f = File::create(&kept_path).unwrap();
        f.write_all(b"wrong content").unwrap();
        drop(f);

        let result = ModelManager::verify_sha256(&kept_path, Some(expected_hash), "test_model");
        assert!(result.is_err());
        assert!(
            kept_path.exists(),
            "file NOT inside 'blobs' directory should be kept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_verify_sha256_mismatch_removes_blob_named_after_hash() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";
        let repo = dir.path().join("models--org--name");
        let blobs_dir = repo.join("blobs");
        fs::create_dir_all(&blobs_dir).unwrap();
        let blob_path = blobs_dir.join(wrong_hash);
        let mut f = File::create(&blob_path).unwrap();
        f.write_all(b"this is not the real model").unwrap();
        drop(f);
        let snap = repo.join("snapshots").join("rev");
        fs::create_dir_all(&snap).unwrap();
        let link_path = snap.join("model.gguf");
        symlink(&blob_path, &link_path).unwrap();

        let result = ModelManager::verify_sha256(&link_path, Some(wrong_hash), "bad_model");
        assert!(result.is_err());
        assert!(!link_path.exists(), "snapshot link must be deleted");
        assert!(
            !blob_path.exists(),
            "blob named after expected hash must be deleted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_verify_sha256_mismatch_keeps_hash_blob_outside_blobs_dir() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";
        let blob_path = dir.path().join(wrong_hash);
        let mut f = File::create(&blob_path).unwrap();
        f.write_all(b"this is not the real model").unwrap();
        drop(f);
        let link_path = dir.path().join("snapshot_link");
        symlink(&blob_path, &link_path).unwrap();

        let result = ModelManager::verify_sha256(&link_path, Some(wrong_hash), "bad_model");
        assert!(result.is_err());
        assert!(!link_path.exists(), "snapshot link must be deleted");
        assert!(
            blob_path.exists(),
            "blob outside 'blobs' directory must be kept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_verify_sha256_mismatch_keeps_blob_with_other_name() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";
        let blob_path = dir.path().join("some_other_name");
        let mut f = File::create(&blob_path).unwrap();
        f.write_all(b"this is not the real model").unwrap();
        drop(f);
        let link_path = dir.path().join("snapshot_link");
        symlink(&blob_path, &link_path).unwrap();

        let result = ModelManager::verify_sha256(&link_path, Some(wrong_hash), "bad_model");
        assert!(result.is_err());
        assert!(!link_path.exists(), "snapshot link must be deleted");
        assert!(blob_path.exists(), "blob with different name must be kept");
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_corrupt_keeps_blob_replaced_after_hash() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let expected = "0000000000000000000000000000000000000000000000000000000000000000";
        let repo = dir.path().join("models--org--name");
        let blobs_dir = repo.join("blobs");
        fs::create_dir_all(&blobs_dir).unwrap();
        let blob_path = blobs_dir.join(expected);
        fs::write(&blob_path, b"corrupt bytes we hashed").unwrap();
        let snap = repo.join("snapshots").join("rev");
        fs::create_dir_all(&snap).unwrap();
        let link_path = snap.join("model.gguf");
        symlink(&blob_path, &link_path).unwrap();

        let (_actual, stamp) = ModelManager::compute_sha256(&link_path).unwrap();

        let staged = dir.path().join("staged-valid");
        let valid = b"valid blob swapped in by rename";
        fs::write(&staged, valid).unwrap();
        fs::rename(&staged, &blob_path).unwrap();

        ModelManager::remove_corrupt(&link_path, expected, &stamp);

        assert_eq!(
            fs::read(&blob_path).unwrap(),
            valid.to_vec(),
            "a blob replaced after hashing must not be deleted"
        );
        assert!(
            !link_path.exists(),
            "the snapshot link is removed when the blob inode no longer matches"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remove_corrupt_keeps_hash_named_blob_outside_this_repo() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let expected = "0000000000000000000000000000000000000000000000000000000000000000";
        let ours = dir.path().join("models--org--ours");
        let theirs = dir.path().join("models--org--theirs");
        fs::create_dir_all(ours.join("blobs")).unwrap();
        fs::create_dir_all(theirs.join("blobs")).unwrap();
        let their_blob = theirs.join("blobs").join(expected);
        fs::write(&their_blob, b"another repo's blob").unwrap();
        let snap = ours.join("snapshots").join("rev");
        fs::create_dir_all(&snap).unwrap();
        let link_path = snap.join("model.gguf");
        symlink(&their_blob, &link_path).unwrap();

        let (_actual, stamp) = ModelManager::compute_sha256(&link_path).unwrap();
        ModelManager::remove_corrupt(&link_path, expected, &stamp);

        assert!(
            their_blob.exists(),
            "a hash-named blob outside this repo's blobs dir must not be removed"
        );
        assert!(!link_path.exists(), "only the snapshot link is removed");
    }

    fn push_gguf_str(out: &mut Vec<u8>, val: &str) {
        out.extend_from_slice(&(val.len() as u64).to_le_bytes());
        out.extend_from_slice(val.as_bytes());
    }

    fn write_synthetic_gguf(path: &Path, arch: &str, languages: &[&str]) {
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(&0x4655_4747u32.to_le_bytes()); // magic "GGUF"
        out.extend_from_slice(&3u32.to_le_bytes()); // version
        out.extend_from_slice(&0u64.to_le_bytes()); // tensor_count
        out.extend_from_slice(&2u64.to_le_bytes()); // kv_count
                                                    // general.architecture : string
        push_gguf_str(&mut out, "general.architecture");
        out.extend_from_slice(&8u32.to_le_bytes()); // STRING
        push_gguf_str(&mut out, arch);
        // general.languages : array<string>
        push_gguf_str(&mut out, "general.languages");
        out.extend_from_slice(&9u32.to_le_bytes()); // ARRAY
        out.extend_from_slice(&8u32.to_le_bytes()); // elem STRING
        out.extend_from_slice(&(languages.len() as u64).to_le_bytes());
        for l in languages {
            push_gguf_str(&mut out, l);
        }
        fs::write(path, out).unwrap();
    }

    #[test]
    fn test_discover_hf_cache_models_filters_by_arch() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        // ASR repo: a whisper gguf -> should be discovered.
        let repo = root.join("models--handy-computer--whisper-test");
        fs::create_dir_all(repo.join("snapshots").join("abc123")).unwrap();
        fs::create_dir_all(repo.join("refs")).unwrap();
        fs::write(repo.join("refs").join("main"), "abc123").unwrap();
        write_synthetic_gguf(
            &repo
                .join("snapshots")
                .join("abc123")
                .join("whisper-q8.gguf"),
            "whisper",
            &["en", "de"],
        );

        // Non-ASR (llama) gguf -> must be ignored.
        let repo2 = root.join("models--someone--llama-7b");
        fs::create_dir_all(repo2.join("snapshots").join("def456")).unwrap();
        fs::create_dir_all(repo2.join("refs")).unwrap();
        fs::write(repo2.join("refs").join("main"), "def456").unwrap();
        write_synthetic_gguf(
            &repo2.join("snapshots").join("def456").join("llama-q8.gguf"),
            "llama",
            &[],
        );

        let mut models = HashMap::new();
        ModelManager::discover_hf_cache_models_in(
            root,
            &mut models,
            hf_repo_excluded_from_discovery,
        );

        let id = "handy-computer/whisper-test/whisper-q8.gguf";
        let m = models.get(id).expect("whisper gguf should be discovered");
        assert!(m.is_downloaded);
        assert!(
            matches!(&m.source, ModelSource::HuggingFace { repo_id, revision, sha256 }
            if repo_id == "handy-computer/whisper-test" && revision == "main" && sha256.is_none())
        );
        assert_eq!(
            m.supported_languages,
            vec!["en".to_string(), "de".to_string()]
        );
        assert!(
            !models.contains_key("someone/llama-7b/llama-q8.gguf"),
            "non-ASR gguf must be ignored"
        );
    }

    #[test]
    fn discover_skips_pin_rejected_repo() {
        assert!(discovery_skips_hf_repo(false, true));
        assert!(discovery_skips_hf_repo(true, false));
        assert!(!discovery_skips_hf_repo(false, false));
        assert!(hf_repo_excluded_from_discovery(
            "handy-computer/SenseVoiceSmall-gguf"
        ));
        assert!(!hf_repo_excluded_from_discovery("org/good"));

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for (folder, rev, file) in [
            ("models--org--good", "aaa", "good.gguf"),
            ("models--org--badpin", "bbb", "bad.gguf"),
        ] {
            let repo = root.join(folder);
            fs::create_dir_all(repo.join("snapshots").join(rev)).unwrap();
            fs::create_dir_all(repo.join("refs")).unwrap();
            fs::write(repo.join("refs").join("main"), rev).unwrap();
            write_synthetic_gguf(
                &repo.join("snapshots").join(rev).join(file),
                "whisper",
                &["en"],
            );
        }

        let mut models = HashMap::new();
        ModelManager::discover_hf_cache_models_in(root, &mut models, |repo_id| {
            discovery_skips_hf_repo(false, repo_id.eq_ignore_ascii_case("org/badpin"))
        });

        assert!(models.contains_key("org/good/good.gguf"));
        assert!(
            !models.contains_key("org/badpin/bad.gguf"),
            "a repo dropped for a bad pin must not be rediscovered"
        );
    }

    #[test]
    fn stale_cleanup_does_not_remove_newer_cancel_token() {
        let mut slots = HashMap::new();
        let newer = CancellationToken::new();
        slots.insert(
            "small".to_string(),
            DownloadCancel {
                generation: 2,
                token: newer.clone(),
            },
        );

        assert!(!release_download_cancel(&mut slots, "small", 1));

        let slot = slots.get("small").expect("newer token stays");
        assert_eq!(slot.generation, 2);
        assert!(!slot.token.is_cancelled());
        assert!(!newer.is_cancelled());
    }

    #[test]
    fn matching_cleanup_removes_its_cancel_token() {
        let mut slots = HashMap::new();
        slots.insert(
            "small".to_string(),
            DownloadCancel {
                generation: 2,
                token: CancellationToken::new(),
            },
        );

        assert!(release_download_cancel(&mut slots, "small", 2));
        assert!(!slots.contains_key("small"));
    }

    #[test]
    fn refreshed_is_downloading_keeps_a_busy_flag_only_with_a_live_cancel() {
        // Pure helper. ModelManager::update_download_status needs an AppHandle.
        assert!(refreshed_is_downloading(true, true));
        assert!(!refreshed_is_downloading(true, false));
        assert!(!refreshed_is_downloading(false, false));
    }

    #[test]
    fn ac_a7_partial_file_cleaned_up_after_mid_download_network_drop() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = tempfile::tempdir().expect("tempdir for AC-A7");
        let models_dir = dir.path().to_path_buf();

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept client");
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let headers = "HTTP/1.1 200 OK\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n";
            stream.write_all(headers.as_bytes()).expect("write headers");
            let partial_chunk = vec![0xABu8; 4096];
            stream
                .write_all(&partial_chunk)
                .expect("write partial body");
            stream.flush().expect("flush partial body");
            drop(stream);
        });

        let model_id = "ac-a7-test";
        let filename = "ac-a7-test.bin";
        let scheme = "http";
        let url = format!("{scheme}://{addr}/{filename}");
        let mut models = HashMap::new();
        models.insert(
            model_id.to_string(),
            ModelInfo {
                id: model_id.to_string(),
                name: "AC-A7 Test Model".to_string(),
                description: "Loopback drop test model".to_string(),
                filename: filename.to_string(),
                source: ModelSource::Url { url, sha256: None },
                size_mb: 1,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.5,
                speed_score: 0.5,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: false,
            },
        );

        let manager = ModelManager::for_test_in_dir(models_dir.clone(), models);
        let download_res = tauri::async_runtime::block_on(manager.download_model(model_id));
        server.join().expect("server thread joined cleanly");

        let err = download_res.expect_err("mid-stream disconnect must fail download");
        assert_eq!(
            download_failure_cause(&err),
            DownloadFailureCause::Network,
            "mid-stream disconnect must classify as Network, got error: {err:#}"
        );

        let partial_path = models_dir.join(format!("{filename}.partial"));
        let model_path = models_dir.join(filename);
        assert!(
            partial_path.exists(),
            ".partial file must exist after mid-stream disconnect"
        );
        let partial_bytes = fs::metadata(&partial_path).expect("partial metadata").len();
        assert!(
            partial_bytes > 0,
            ".partial file must contain non-zero downloaded bytes"
        );
        assert!(
            !model_path.exists(),
            "complete model file must not exist after failed download"
        );

        manager
            .delete_model(model_id)
            .expect("delete_model must clean up partial file and return Ok(())");
        assert!(
            !partial_path.exists(),
            ".partial file must be removed after delete_model"
        );
        assert!(
            !model_path.exists(),
            "model file must not exist after delete_model"
        );
        let remaining_files = fs::read_dir(&models_dir).expect("read models_dir").count();
        assert_eq!(
            remaining_files, 0,
            "models_dir must have zero files remaining after delete_model"
        );

        println!(
            "AC_A7_RUST_PROOF: partial_bytes={partial_bytes} cause=Network deleted_ok=true remaining_files={remaining_files}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_hf_model_same_revision_removes_only_deleted_file_and_its_blob() {
        use std::os::unix::fs::symlink;

        let hf_home = TempDir::new().unwrap();
        let cache_root = hf_home.path().join("hub");
        let models_dir = TempDir::new().unwrap();

        let repo_id = "org/multi-quant-model";
        let rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let repo_dir = cache_root.join("models--org--multi-quant-model");
        let blobs_dir = repo_dir.join("blobs");
        let refs_dir = repo_dir.join("refs");
        let snap_dir = repo_dir.join("snapshots").join(rev);
        fs::create_dir_all(&blobs_dir).unwrap();
        fs::create_dir_all(&refs_dir).unwrap();
        fs::create_dir_all(&snap_dir).unwrap();

        let blob_a = blobs_dir.join("blob_q4");
        let blob_b = blobs_dir.join("blob_q8");
        let blob_c = blobs_dir.join("blob_tokenizer");
        fs::write(&blob_a, b"q4-weights").unwrap();
        fs::write(&blob_b, b"q8-weights").unwrap();
        fs::write(&blob_c, b"tokenizer-json").unwrap();

        let q4_link = snap_dir.join("model-Q4.gguf");
        let q8_link = snap_dir.join("model-Q8.gguf");
        let tok_link = snap_dir.join("tokenizer.json");
        symlink("../../blobs/blob_q4", &q4_link).unwrap();
        symlink("../../blobs/blob_q8", &q8_link).unwrap();
        symlink("../../blobs/blob_tokenizer", &tok_link).unwrap();

        let ref_main = refs_dir.join("main");
        fs::write(&ref_main, rev).unwrap();

        let mut models = HashMap::new();
        models.insert(
            "test-hf-q4".to_string(),
            ModelInfo {
                id: "test-hf-q4".to_string(),
                name: "Test Q4".to_string(),
                description: "Same revision Q4 model".to_string(),
                filename: "model-Q4.gguf".to_string(),
                source: ModelSource::HuggingFace {
                    repo_id: repo_id.to_string(),
                    revision: rev.to_string(),
                    sha256: None,
                },
                size_mb: 1,
                is_downloaded: true,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.5,
                speed_score: 0.5,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: false,
            },
        );

        let manager = ModelManager::for_test_in_dir_with_hf_cache(
            models_dir.path().to_path_buf(),
            cache_root,
            models,
        );
        manager
            .delete_model("test-hf-q4")
            .expect("delete_model for Q4 must succeed");

        assert!(
            !manager
                .get_model_info("test-hf-q4")
                .expect("Q4 still registered")
                .is_downloaded,
            "Q4 must be marked not downloaded"
        );
        assert!(
            fs::symlink_metadata(&q4_link).is_err(),
            "deleted Q4 link must be removed"
        );
        assert!(!blob_a.exists(), "Q4 sole blob must be removed");

        assert!(
            fs::symlink_metadata(&q8_link).is_ok(),
            "sibling Q8 quant in same revision must stay"
        );
        assert!(
            fs::symlink_metadata(&tok_link).is_ok(),
            "tokenizer.json in same revision must stay"
        );
        assert_eq!(fs::read(&blob_b).expect("Q8 blob must stay"), b"q8-weights");
        assert_eq!(
            fs::read(&blob_c).expect("tokenizer blob must stay"),
            b"tokenizer-json"
        );
        assert!(
            snap_dir.is_dir(),
            "revision directory must stay while sibling files remain"
        );
        assert_eq!(
            fs::read_to_string(&ref_main).expect("refs/main must stay while revision remains"),
            rev
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_hf_model_preserves_shared_blobs_other_snapshots_foreign_files_and_external_symlinks()
    {
        use std::os::unix::fs::symlink;

        let hf_home = TempDir::new().unwrap();
        let cache_root = hf_home.path().join("hub");
        let outside = TempDir::new().unwrap();
        let models_dir = TempDir::new().unwrap();

        let repo_id = "org/shared-model";
        let our_rev = "1111111111111111111111111111111111111111";
        let other_rev = "2222222222222222222222222222222222222222";
        let filename = "model.gguf";

        let repo_dir = cache_root.join("models--org--shared-model");
        let blobs_dir = repo_dir.join("blobs");
        let refs_dir = repo_dir.join("refs");
        let our_snap = repo_dir.join("snapshots").join(our_rev);
        let our_nested = our_snap.join("nested");
        let other_snap = repo_dir.join("snapshots").join(other_rev);

        fs::create_dir_all(&blobs_dir).unwrap();
        fs::create_dir_all(&refs_dir).unwrap();
        fs::create_dir_all(&our_nested).unwrap();
        fs::create_dir_all(&other_snap).unwrap();

        // Blobs: sole to our model file, nested extra.bin in same rev, shared tokenizer, other rev, foreign.
        let only_ours_blob = blobs_dir.join("aaaa_only_ours");
        let only_ours_nested_blob = blobs_dir.join("bbbb_only_ours_nested");
        let shared_blob = blobs_dir.join("cccc_shared_blob");
        let other_only_blob = blobs_dir.join("dddd_other_only");
        let foreign_blob = blobs_dir.join("eeee_foreign_unreferenced");
        fs::write(&only_ours_blob, b"ours-model-bytes").unwrap();
        fs::write(&only_ours_nested_blob, b"ours-nested-bytes").unwrap();
        fs::write(&shared_blob, b"shared-tokenizer-bytes").unwrap();
        fs::write(&other_only_blob, b"other-model-bytes").unwrap();
        fs::write(&foreign_blob, b"foreign-blob-bytes").unwrap();

        // Foreign files in repo dir and cache root.
        let repo_foreign = repo_dir.join("foreign-note.txt");
        let cache_foreign = cache_root.join("foreign-cache-file.txt");
        fs::write(&repo_foreign, b"do-not-delete-repo-foreign").unwrap();
        fs::write(&cache_foreign, b"do-not-delete-cache-foreign").unwrap();

        // Refs: main points to other_rev (must stay).
        let ref_main = refs_dir.join("main");
        fs::write(&ref_main, other_rev).unwrap();

        // Our snapshot symlinks: our model file + sibling files in same rev (must stay).
        symlink("../../blobs/aaaa_only_ours", our_snap.join(filename)).unwrap();
        symlink(
            "../../blobs/cccc_shared_blob",
            our_snap.join("tokenizer.json"),
        )
        .unwrap();
        symlink(
            "../../../blobs/bbbb_only_ours_nested",
            our_nested.join("extra.bin"),
        )
        .unwrap();

        // Other snapshot symlinks (shares shared_blob and holds its own blob).
        symlink("../../blobs/dddd_other_only", other_snap.join("other.gguf")).unwrap();
        symlink(
            "../../blobs/cccc_shared_blob",
            other_snap.join("tokenizer.json"),
        )
        .unwrap();

        let model_id = "test-hf-shared-delete";
        let mut models = HashMap::new();
        models.insert(
            model_id.to_string(),
            ModelInfo {
                id: model_id.to_string(),
                name: "Test HF Model".to_string(),
                description: "HF cache delete test".to_string(),
                filename: filename.to_string(),
                source: ModelSource::HuggingFace {
                    repo_id: repo_id.to_string(),
                    revision: our_rev.to_string(),
                    sha256: None,
                },
                size_mb: 1,
                is_downloaded: true,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.5,
                speed_score: 0.5,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: false,
            },
        );

        let manager = ModelManager::for_test_in_dir_with_hf_cache(
            models_dir.path().to_path_buf(),
            cache_root.clone(),
            models,
        );
        manager
            .delete_model(model_id)
            .expect("delete_model must succeed");

        assert!(
            !manager
                .get_model_info(model_id)
                .expect("model still registered")
                .is_downloaded,
            "model must be marked not downloaded after delete_model"
        );

        // Only our model file and its sole blob are gone.
        assert!(
            fs::symlink_metadata(our_snap.join(filename)).is_err(),
            "deleted model file entry must be removed"
        );
        assert!(
            !only_ours_blob.exists(),
            "blob referenced solely by deleted model file must be removed"
        );

        // Same-revision sibling files (tokenizer.json, nested/extra.bin) and their blobs stay.
        assert!(
            our_snap.is_dir(),
            "revision directory must stay while sibling files remain"
        );
        assert!(
            fs::symlink_metadata(our_snap.join("tokenizer.json")).is_ok(),
            "same-revision tokenizer.json must stay"
        );
        assert!(
            fs::symlink_metadata(our_nested.join("extra.bin")).is_ok(),
            "same-revision nested/extra.bin must stay"
        );
        assert_eq!(
            fs::read(&only_ours_nested_blob).expect("nested/extra.bin blob must stay"),
            b"ours-nested-bytes"
        );

        // Shared blob, other snapshot, and foreign files stay intact.
        assert_eq!(
            fs::read(&shared_blob).expect("shared blob must stay"),
            b"shared-tokenizer-bytes"
        );
        assert_eq!(
            fs::read(&other_only_blob).expect("other snapshot blob must stay"),
            b"other-model-bytes"
        );
        assert_eq!(
            fs::read(&foreign_blob).expect("unreferenced foreign blob must stay"),
            b"foreign-blob-bytes"
        );
        assert!(
            other_snap.join("other.gguf").exists(),
            "other snapshot must stay intact"
        );
        assert!(
            other_snap.join("tokenizer.json").exists(),
            "other snapshot shared symlink must stay intact"
        );
        assert_eq!(
            fs::read_to_string(&ref_main).expect("unrelated ref must stay"),
            other_rev
        );
        assert_eq!(
            fs::read(&repo_foreign).expect("foreign file in repo dir must stay"),
            b"do-not-delete-repo-foreign"
        );
        assert_eq!(
            fs::read(&cache_foreign).expect("foreign file in cache root must stay"),
            b"do-not-delete-cache-foreign"
        );

        // External symlinks: deleting a file symlink pointing outside removes only the link,
        // and an unresolved external dir symlink in the same rev preserves external targets and blobs.
        let outside_file = outside.path().join("secret.txt");
        let outside_subdir = outside.path().join("external_subdir");
        fs::create_dir_all(&outside_subdir).unwrap();
        let outside_nested_file = outside_subdir.join("keep.txt");
        fs::write(&outside_file, b"outside-secret").unwrap();
        fs::write(&outside_nested_file, b"outside-nested-secret").unwrap();

        let ext_repo = cache_root.join("models--org--ext-symlinks");
        let ext_blobs = ext_repo.join("blobs");
        let ext_snap = ext_repo.join("snapshots").join(our_rev);
        fs::create_dir_all(&ext_blobs).unwrap();
        fs::create_dir_all(&ext_snap).unwrap();
        let ext_blob = ext_blobs.join("kept_due_to_escape_dir");
        fs::write(&ext_blob, b"conservative-keep").unwrap();
        symlink(&outside_file, ext_snap.join("escape_file.gguf")).unwrap();
        symlink(&outside_subdir, ext_snap.join("escape_dir")).unwrap();
        symlink(
            "../../blobs/kept_due_to_escape_dir",
            ext_snap.join("real.gguf"),
        )
        .unwrap();

        let deleted_ext = delete_hf_cached_file(
            &Cache::new(cache_root.clone()),
            "org/ext-symlinks",
            our_rev,
            "escape_file.gguf",
        )
        .expect("deleting external file symlink must remove only link");
        assert!(deleted_ext);
        assert!(fs::symlink_metadata(ext_snap.join("escape_file.gguf")).is_err());
        assert_eq!(
            fs::read(&outside_file).expect("external symlink file target must stay"),
            b"outside-secret"
        );

        let deleted_real = delete_hf_cached_file(
            &Cache::new(cache_root),
            "org/ext-symlinks",
            our_rev,
            "real.gguf",
        )
        .expect("deleting file beside external dir symlink must succeed");
        assert!(deleted_real);
        assert!(fs::symlink_metadata(ext_snap.join("real.gguf")).is_err());
        assert!(fs::symlink_metadata(ext_snap.join("escape_dir")).is_ok());
        assert_eq!(
            fs::read(&outside_nested_file).expect("external symlink dir target must stay"),
            b"outside-nested-secret"
        );
        assert_eq!(
            fs::read(&ext_blob).expect(
                "blob must be conservatively preserved when same rev has unresolved symlink"
            ),
            b"conservative-keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_hf_model_never_follows_symlinked_snapshot_or_blob_outside_cache_and_tidies_empty_repo(
    ) {
        use std::os::unix::fs::symlink;

        let cache_dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let models_dir = TempDir::new().unwrap();
        let rev = "3333333333333333333333333333333333333333";

        // Case 1: snapshot symlink points to a symlink inside blobs/ targeting outside cache.
        let repo1 = cache_dir.path().join("models--org--symlink-blob");
        let blobs1 = repo1.join("blobs");
        let snap1 = repo1.join("snapshots").join(rev);
        fs::create_dir_all(&blobs1).unwrap();
        fs::create_dir_all(&snap1).unwrap();
        let external_blob_target = outside.path().join("external-blob.bin");
        fs::write(&external_blob_target, b"external-blob-secret").unwrap();
        symlink(&external_blob_target, blobs1.join("tricky_link")).unwrap();
        symlink("../../blobs/tricky_link", snap1.join("model.gguf")).unwrap();

        let deleted1 = delete_hf_cached_file(
            &Cache::new(cache_dir.path().to_path_buf()),
            "org/symlink-blob",
            rev,
            "model.gguf",
        )
        .expect("delete with symlinked blob must succeed");
        assert!(deleted1);
        assert!(fs::symlink_metadata(&snap1).is_err());
        assert_eq!(
            fs::read(&external_blob_target).expect("external target via blobs symlink must stay"),
            b"external-blob-secret"
        );

        // Case 2: snapshots/<rev> itself is a symlink to an external directory: leave the
        // link in place and return the existing "No model files found to delete" error.
        let repo2 = cache_dir.path().join("models--org--symlink-snap");
        let snaps2 = repo2.join("snapshots");
        fs::create_dir_all(&snaps2).unwrap();
        let external_snap_dir = outside.path().join("external-snap");
        fs::create_dir_all(&external_snap_dir).unwrap();
        let external_snap_model = external_snap_dir.join("model.gguf");
        fs::write(&external_snap_model, b"external-snap-secret").unwrap();
        let snap2_link = snaps2.join(rev);
        symlink(&external_snap_dir, &snap2_link).unwrap();

        let mut symlink_models = HashMap::new();
        symlink_models.insert(
            "symlink-snap-hf".to_string(),
            ModelInfo {
                id: "symlink-snap-hf".to_string(),
                name: "Symlink Snap HF Model".to_string(),
                description: "Symlinked snapshot dir test".to_string(),
                filename: "model.gguf".to_string(),
                source: ModelSource::HuggingFace {
                    repo_id: "org/symlink-snap".to_string(),
                    revision: rev.to_string(),
                    sha256: None,
                },
                size_mb: 1,
                is_downloaded: true,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.5,
                speed_score: 0.5,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: false,
            },
        );
        let symlink_manager = ModelManager::for_test_in_dir_with_hf_cache(
            models_dir.path().to_path_buf(),
            cache_dir.path().to_path_buf(),
            symlink_models,
        );
        let err = symlink_manager
            .delete_model("symlink-snap-hf")
            .expect_err("symlinked snapshots/<rev> must refuse delete");
        assert!(
            err.to_string().contains("No model files found to delete"),
            "unexpected error for symlinked snapshot dir: {err:#}"
        );
        assert!(
            fs::symlink_metadata(&snap2_link).is_ok(),
            "symlinked snapshots/<rev> must be left in place"
        );
        assert_eq!(
            fs::read(&external_snap_model).expect("external snapshot directory target must stay"),
            b"external-snap-secret"
        );

        // Case 3: sole file in a clean repo removes file, sole blob, now-empty rev dir,
        // matching ref, and tidies empty repo dirs without remove_dir_all.
        let repo3 = cache_dir.path().join("models--org--solo-model");
        let blobs3 = repo3.join("blobs");
        let refs3 = repo3.join("refs");
        let snap3 = repo3.join("snapshots").join(rev);
        fs::create_dir_all(&blobs3).unwrap();
        fs::create_dir_all(&refs3).unwrap();
        fs::create_dir_all(&snap3).unwrap();
        fs::write(blobs3.join("solo_blob"), b"solo-bytes").unwrap();
        fs::write(refs3.join("main"), rev).unwrap();
        symlink("../../blobs/solo_blob", snap3.join("model.gguf")).unwrap();

        let mut models = HashMap::new();
        models.insert(
            "solo-hf".to_string(),
            ModelInfo {
                id: "solo-hf".to_string(),
                name: "Solo HF Model".to_string(),
                description: "Solo HF delete test".to_string(),
                filename: "model.gguf".to_string(),
                source: ModelSource::HuggingFace {
                    repo_id: "org/solo-model".to_string(),
                    revision: rev.to_string(),
                    sha256: None,
                },
                size_mb: 1,
                is_downloaded: true,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.5,
                speed_score: 0.5,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: false,
            },
        );
        let manager = ModelManager::for_test_in_dir_with_hf_cache(
            models_dir.path().to_path_buf(),
            cache_dir.path().to_path_buf(),
            models,
        );
        manager
            .delete_model("solo-hf")
            .expect("delete_model on solo HF repo must succeed");
        assert!(
            !repo3.exists(),
            "empty repo directory should be tidied once sole file, blob, rev dir, and matching ref are gone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_hf_model_subpath_filename_tidies_empty_parents_up_to_rev_dir_only() {
        use std::os::unix::fs::symlink;

        let cache_dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let rev = "9999999999999999999999999999999999999999";

        // Case A: subpath a/b/model.gguf deleted while sibling keep.txt sits at rev root.
        let repo_a = cache_dir.path().join("models--org--subpath-keep");
        let blobs_a = repo_a.join("blobs");
        let refs_a = repo_a.join("refs");
        let snap_a = repo_a.join("snapshots").join(rev);
        let nested_a = snap_a.join("a").join("b");
        fs::create_dir_all(&blobs_a).unwrap();
        fs::create_dir_all(&refs_a).unwrap();
        fs::create_dir_all(&nested_a).unwrap();

        let blob_a = blobs_a.join("sub_blob");
        fs::write(&blob_a, b"subpath-bytes").unwrap();
        symlink("../../../../blobs/sub_blob", nested_a.join("model.gguf")).unwrap();
        let keep_root = snap_a.join("keep.txt");
        fs::write(&keep_root, b"stay-in-rev").unwrap();
        let ref_main = refs_a.join("main");
        fs::write(&ref_main, rev).unwrap();

        let deleted_a = delete_hf_cached_file(
            &Cache::new(cache_dir.path().to_path_buf()),
            "org/subpath-keep",
            rev,
            "a/b/model.gguf",
        )
        .expect("subpath delete must succeed");
        assert!(deleted_a);
        assert!(!blob_a.exists(), "sole subpath blob must be removed");
        assert!(!nested_a.exists(), "empty leaf parent a/b must be tidied");
        assert!(
            !snap_a.join("a").exists(),
            "empty intermediate parent a must be tidied"
        );
        assert!(
            snap_a.is_dir(),
            "rev dir must stay while sibling file remains"
        );
        assert_eq!(fs::read(&keep_root).unwrap(), b"stay-in-rev");
        assert_eq!(fs::read_to_string(&ref_main).unwrap(), rev);

        // Case B: sibling in intermediate dir a stops tidying at a.
        let repo_b = cache_dir.path().join("models--org--subpath-sibling");
        let snap_b = repo_b.join("snapshots").join(rev);
        let nested_b = snap_b.join("a").join("b");
        fs::create_dir_all(&nested_b).unwrap();
        fs::write(nested_b.join("model.gguf"), b"plain-copy").unwrap();
        let sibling_in_a = snap_b.join("a").join("other.txt");
        fs::write(&sibling_in_a, b"stay-in-a").unwrap();

        let deleted_b = delete_hf_cached_file(
            &Cache::new(cache_dir.path().to_path_buf()),
            "org/subpath-sibling",
            rev,
            "a/b/model.gguf",
        )
        .expect("subpath delete with intermediate sibling must succeed");
        assert!(deleted_b);
        assert!(!nested_b.exists(), "empty leaf parent a/b must be tidied");
        assert!(
            snap_b.join("a").is_dir(),
            "non-empty intermediate parent a must stay"
        );
        assert_eq!(fs::read(&sibling_in_a).unwrap(), b"stay-in-a");

        // Case C: symlinked intermediate dir a -> outside_dir must be refused without following.
        let repo_c = cache_dir.path().join("models--org--subpath-symlink-parent");
        let snap_c = repo_c.join("snapshots").join(rev);
        fs::create_dir_all(&snap_c).unwrap();
        let outside_dir = outside.path().join("outside-sub");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_model = outside_dir.join("model.gguf");
        fs::write(&outside_model, b"outside-do-not-delete").unwrap();
        symlink(&outside_dir, snap_c.join("a")).unwrap();

        let deleted_c = delete_hf_cached_file(
            &Cache::new(cache_dir.path().to_path_buf()),
            "org/subpath-symlink-parent",
            rev,
            "a/model.gguf",
        )
        .expect("symlinked intermediate dir must return Ok(false)");
        assert!(!deleted_c);
        assert_eq!(
            fs::read(&outside_model).expect("external file behind symlinked parent must stay"),
            b"outside-do-not-delete"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_hf_snapshot_preserves_blobs_when_sibling_snapshot_is_symlink() {
        use std::os::unix::fs::symlink;

        let cache_dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let our_rev = "4444444444444444444444444444444444444444";
        let sibling_rev = "5555555555555555555555555555555555555555";

        let repo_dir = cache_dir.path().join("models--org--symlink-sibling");
        let blobs_dir = repo_dir.join("blobs");
        let snapshots_dir = repo_dir.join("snapshots");
        let our_snap = snapshots_dir.join(our_rev);
        fs::create_dir_all(&blobs_dir).unwrap();
        fs::create_dir_all(&our_snap).unwrap();

        let blob = blobs_dir.join("shared_or_unknown_blob");
        fs::write(&blob, b"must-keep-bytes").unwrap();
        symlink(
            "../../blobs/shared_or_unknown_blob",
            our_snap.join("model.gguf"),
        )
        .unwrap();

        let external_sibling = outside.path().join("external-sibling");
        fs::create_dir_all(&external_sibling).unwrap();
        let sibling_link = snapshots_dir.join(sibling_rev);
        symlink(&external_sibling, &sibling_link).unwrap();

        let deleted = delete_hf_cached_file(
            &Cache::new(cache_dir.path().to_path_buf()),
            "org/symlink-sibling",
            our_rev,
            "model.gguf",
        )
        .expect("delete with symlink sibling snapshot must succeed");

        assert!(deleted);
        assert!(fs::symlink_metadata(&our_snap).is_err());
        assert!(
            fs::symlink_metadata(&sibling_link).is_ok(),
            "symlink sibling snapshot must stay untouched"
        );
        assert_eq!(
            fs::read(&blob)
                .expect("blob must be conservatively preserved when sibling snapshot is a symlink"),
            b"must-keep-bytes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_hf_snapshot_blob_remove_error_still_cleans_dangling_refs_and_empty_dirs() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        struct RestoreDirMode(PathBuf);
        impl Drop for RestoreDirMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let cache_dir = TempDir::new().unwrap();
        let rev = "6666666666666666666666666666666666666666";
        let repo_dir = cache_dir.path().join("models--org--readonly-blobs");
        let blobs_dir = repo_dir.join("blobs");
        let refs_dir = repo_dir.join("refs");
        let snapshots_dir = repo_dir.join("snapshots");
        let snap_dir = snapshots_dir.join(rev);
        fs::create_dir_all(&blobs_dir).unwrap();
        fs::create_dir_all(&refs_dir).unwrap();
        fs::create_dir_all(&snap_dir).unwrap();

        let blob_path = blobs_dir.join("locked_blob");
        fs::write(&blob_path, b"locked-bytes").unwrap();
        let ref_main = refs_dir.join("main");
        fs::write(&ref_main, rev).unwrap();
        symlink("../../blobs/locked_blob", snap_dir.join("model.gguf")).unwrap();

        // Make blobs/ read-only so unlinking the blob returns PermissionDenied (non-root),
        // verifying that deletion still cleans up the empty rev dir, dangling refs, and empty dirs.
        fs::set_permissions(&blobs_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let _guard = RestoreDirMode(blobs_dir.clone());

        let deleted = delete_hf_cached_file(
            &Cache::new(cache_dir.path().to_path_buf()),
            "org/readonly-blobs",
            rev,
            "model.gguf",
        )
        .expect("blob unlink error must be logged without aborting cleanup");

        assert!(deleted);
        assert!(
            fs::symlink_metadata(&snap_dir).is_err(),
            "empty snapshot directory must be removed"
        );
        assert!(
            !ref_main.exists(),
            "dangling ref must still be cleaned up even if blob unlink fails"
        );
        assert!(
            !snapshots_dir.exists(),
            "empty snapshots dir must still be tidied"
        );
        assert!(!refs_dir.exists(), "empty refs dir must still be tidied");
    }

    #[cfg(unix)]
    #[test]
    fn delete_hf_snapshot_preserves_blobs_when_sibling_has_symlinked_subdir() {
        use std::os::unix::fs::symlink;

        let cache_dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let our_rev = "7777777777777777777777777777777777777777";
        let sibling_rev = "8888888888888888888888888888888888888888";

        let repo_dir = cache_dir.path().join("models--org--sibling-symlink-subdir");
        let blobs_dir = repo_dir.join("blobs");
        let snapshots_dir = repo_dir.join("snapshots");
        let our_snap = snapshots_dir.join(our_rev);
        let sibling_snap = snapshots_dir.join(sibling_rev);
        fs::create_dir_all(&blobs_dir).unwrap();
        fs::create_dir_all(&our_snap).unwrap();
        fs::create_dir_all(&sibling_snap).unwrap();

        let blob = blobs_dir.join("nested_shared_blob");
        fs::write(&blob, b"keep-via-sibling-subdir").unwrap();
        symlink(
            "../../blobs/nested_shared_blob",
            our_snap.join("model.gguf"),
        )
        .unwrap();

        let external_dir = outside.path().join("external-sub");
        fs::create_dir_all(&external_dir).unwrap();
        symlink(&external_dir, sibling_snap.join("sub")).unwrap();

        let deleted = delete_hf_cached_file(
            &Cache::new(cache_dir.path().to_path_buf()),
            "org/sibling-symlink-subdir",
            our_rev,
            "model.gguf",
        )
        .expect("delete with symlinked subdir inside sibling snapshot must succeed");

        assert!(deleted);
        assert!(fs::symlink_metadata(&our_snap).is_err());
        assert_eq!(
            fs::read(&blob).expect(
                "blob must be conservatively preserved when sibling snapshot has an unresolved symlinked subdir"
            ),
            b"keep-via-sibling-subdir"
        );
    }

    #[test]
    fn delete_non_hf_tarball_directory_model_removes_extracted_dir_and_preserves_siblings() {
        let models_dir = TempDir::new().unwrap();
        let extracted_dir = models_dir.path().join("parakeet-tdt-0.6b-v3-int8");
        fs::create_dir_all(extracted_dir.join("nested")).unwrap();
        fs::write(extracted_dir.join("encoder.onnx"), b"encoder-bytes").unwrap();
        fs::write(extracted_dir.join("nested").join("vocab.txt"), b"vocab").unwrap();

        let sibling_file = models_dir.path().join("other-model.bin");
        fs::write(&sibling_file, b"keep-sibling-model").unwrap();

        let model_id = "test-non-hf-tarball";
        let mut models = HashMap::new();
        models.insert(
            model_id.to_string(),
            ModelInfo {
                id: model_id.to_string(),
                name: "Test Tarball Model".to_string(),
                description: "Non-HF tarball directory delete test".to_string(),
                filename: "parakeet-tdt-0.6b-v3-int8".to_string(),
                source: ModelSource::Url {
                    url: "https://example.invalid/parakeet-v3-int8.tar.gz".to_string(),
                    sha256: None,
                },
                size_mb: 1,
                is_downloaded: true,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Parakeet,
                accuracy_score: 0.8,
                speed_score: 0.8,
                supports_translation: false,
                is_recommended: false,
                measured_best: None,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: false,
            },
        );

        let manager = ModelManager::for_test_in_dir(models_dir.path().to_path_buf(), models);
        manager
            .delete_model(model_id)
            .expect("delete_model on non-HF tarball directory must succeed");

        assert!(
            !manager
                .get_model_info(model_id)
                .expect("model still registered")
                .is_downloaded,
            "non-HF tarball model must be marked not downloaded"
        );
        assert!(
            !extracted_dir.exists(),
            "extracted non-HF tarball directory must be removed"
        );
        assert_eq!(
            fs::read(&sibling_file).expect("sibling model in models_dir must stay"),
            b"keep-sibling-model"
        );
    }
}
