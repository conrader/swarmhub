//! Meeting & Call Recorder server pipeline (`SwarmHub.app` → `HerdrWorkspace` → Second Brain).
//!
//! Endpoints:
//! - `POST /api/meetings/upload` — multipart upload (audio chunk(s) + JSON `meta`, optional client transcript)
//! - `POST /api/meetings/quote`  — pre-upload price estimate (`$0.00` local or deAPI WhisperLargeV3Ct2)
//! - `GET  /api/meetings`        — recent ingested meeting summaries
//!
//! Pipeline stages:
//! 1. Persist immutable raw artifacts under `<sb_root>/raw/meetings/YYYY/MM/YYYY-MM-DD-HHMM-<slug>/`
//!    (`audio.m4a`, `transcript.json`, `meta.json`).
//! 2. Obtain transcript (client-supplied macOS 26 SpeechAnalyzer 2-channel L=the person/R=Other,
//!    optional local `$0` command hook, or optional `deAPI WhisperLargeV3Ct2`).
//! 3. Distill (`$0` incremental via `agy`/`codex` CLI — strictly `no-claude-cli` — with deterministic fallback).
//! 4. Gate through `project_notes::secret_scan` BEFORE writing wiki file, importing, or notifying Jarvis.
//! 5. Write distilled Markdown note to `<sb_root>/wiki/meetings/` (`work`) or
//!    `<sb_root>/wiki/personal/meetings/` (`personal`) with YAML frontmatter.
//! 6. Auto-import into SwarmHub `project_notes` (`second-brain` vs `second-brain-personal`, strict isolation).
//! 7. Index verbatim transcript into `sb-corpus` namespace `sb.meetings` with `[UNTRUSTED_EXTERNAL_SOURCE]` framing.
//! 8. Notify Jarvis (main bot) via `bots::rules::post` so Jarvis can route tasks/context with the person's approval.

pub(crate) mod corpus;
pub(crate) mod deapi;
pub(crate) mod distill;
#[cfg(test)]
mod tests;

use crate::{
    ApiError, Workspace, bots,
    core::Failure,
    history::{History, StoreError, now},
    project_notes::{self, BulkImportItem, ImportError, Provenance, secret_scan},
    vault::Vault,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, State, multipart::MultipartError},
    http::StatusCode,
    routing::{get, post},
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// 128 MiB multipart limit supports multi-hour compressed M4A recordings across chunks.
pub(crate) const UPLOAD_LIMIT: usize = 128 * 1024 * 1024;
const MAX_CHUNKS: usize = 16;
pub(crate) const MAX_TITLE_CHARS: usize = 160;
pub(crate) const MAX_ENGINE_CHARS: usize = 64;
pub(crate) const MAX_SOURCE_APP_CHARS: usize = 128;
pub(crate) const MAX_LANGUAGE_CHARS: usize = 32;
pub(crate) const MAX_PARTICIPANTS: usize = 64;
pub(crate) const MAX_PARTICIPANT_CHARS: usize = 128;
pub(crate) const MAX_SEGMENTS: usize = 10_000;
pub(crate) const MAX_MARKERS_PER_SEGMENT: usize = 32;
pub(crate) const MAX_MARKER_CHARS: usize = 64;

/// Strips `\r`, `\n`, and control characters, collapses whitespace, and caps character length.
pub(crate) fn sanitize_single_line(input: &str, max_chars: usize) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| {
            if c == '\r' || c == '\n' || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CaptureMode {
    Call,
    Offline,
}

impl CaptureMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Offline => "offline",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Visibility {
    Work,
    Personal,
}

impl Visibility {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Personal => "personal",
        }
    }

    pub(crate) fn project_name(self) -> &'static str {
        match self {
            Self::Work => "second-brain",
            Self::Personal => "second-brain-personal",
        }
    }

    pub(crate) fn wiki_rel_dir(self) -> &'static str {
        match self {
            Self::Work => "wiki/meetings",
            Self::Personal => "wiki/personal/meetings",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RequestedEngine {
    Local,
    #[serde(alias = "apple_2ch", alias = "apple2ch")]
    Apple2ch,
    #[serde(alias = "deAPI", alias = "deapi")]
    Deapi,
}

impl RequestedEngine {
    pub(crate) fn is_deapi(self) -> bool {
        matches!(self, Self::Deapi)
    }

    pub(crate) fn default_label(self, mode: CaptureMode) -> &'static str {
        match self {
            Self::Apple2ch => "apple-2ch",
            Self::Local => match mode {
                CaptureMode::Call => "apple-2ch",
                CaptureMode::Offline => "local",
            },
            Self::Deapi => "deapi-whisper-v3-ct2",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct TranscriptSegment {
    pub(crate) start: f64,
    pub(crate) end: f64,
    #[serde(default)]
    pub(crate) speaker: Option<String>,
    #[serde(default)]
    pub(crate) channel: Option<String>,
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) engine: Option<String>,
    #[serde(default)]
    pub(crate) cost_usd: Option<f64>,
    #[serde(default)]
    pub(crate) markers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ClientTranscript {
    #[serde(default)]
    pub(crate) engine: Option<String>,
    #[serde(default)]
    pub(crate) segments: Vec<TranscriptSegment>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UploadMeta {
    pub(crate) title: String,
    pub(crate) mode: CaptureMode,
    pub(crate) visibility: Visibility,
    #[serde(default = "default_engine")]
    pub(crate) engine: RequestedEngine,
    #[serde(default)]
    pub(crate) source_app: Option<String>,
    #[serde(default)]
    pub(crate) duration_seconds: Option<f64>,
    #[serde(default)]
    pub(crate) started_at: Option<String>,
    #[serde(default)]
    pub(crate) language: Option<String>,
    #[serde(default = "default_true")]
    pub(crate) diarize: bool,
    #[serde(default)]
    pub(crate) participants: Vec<String>,
    #[serde(default)]
    pub(crate) mic_only_fallback: bool,
    #[serde(default)]
    pub(crate) client_transcript: Option<ClientTranscript>,
}

/// The person who made the recording, when the upload names nobody.
pub(crate) const DEFAULT_PERSON: &str = "You";

/// The display name of the person who made the recording: the microphone (left) channel and the first participant.
/// The Mac app lists it first in `participants` (its "Your name" setting); the server stores no name of its own.
pub(crate) fn person_label(participants: &[String]) -> &str {
    participants
        .iter()
        .map(|name| name.trim())
        .find(|name| !name.is_empty())
        .unwrap_or(DEFAULT_PERSON)
}

fn default_engine() -> RequestedEngine {
    RequestedEngine::Local
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone)]
pub(crate) struct AudioChunk {
    pub(crate) filename: String,
    pub(crate) content_type: String,
    pub(crate) duration_seconds: Option<f64>,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) struct MeetingConfig {
    pub(crate) sb_root: PathBuf,
    pub(crate) sb_corpus_bin: Option<PathBuf>,
    pub(crate) local_transcribe_cmd: Option<String>,
    pub(crate) distill_cmd: Option<String>,
    pub(crate) allow_cli_distill: bool,
    pub(crate) deapi_api_base: Option<String>,
    pub(crate) deapi_oai_base: Option<String>,
}

impl MeetingConfig {
    pub(crate) fn from_env() -> Self {
        let sb_root = std::env::var("SWARMHUB_SB_ROOT")
            .or_else(|_| std::env::var("SB_ROOT"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
                PathBuf::from(home).join("sb")
            });
        let sb_corpus_bin = std::env::var("SWARMHUB_SB_CORPUS_BIN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let local_transcribe_cmd = std::env::var("SWARMHUB_MEETING_TRANSCRIBE_CMD")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let distill_cmd = std::env::var("SWARMHUB_MEETING_DISTILL_CMD")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let allow_cli_distill = std::env::var("SWARMHUB_MEETING_DISTILL_DISABLE_CLI")
            .map(|v| v.trim() != "1")
            .unwrap_or(true);
        Self {
            sb_root,
            sb_corpus_bin,
            local_transcribe_cmd,
            distill_cmd,
            allow_cli_distill,
            deapi_api_base: None,
            deapi_oai_base: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MeetingIngestReceipt {
    pub(crate) meeting_id: String,
    pub(crate) title: String,
    pub(crate) mode: CaptureMode,
    pub(crate) visibility: Visibility,
    pub(crate) raw_dir: String,
    pub(crate) wiki_path: String,
    pub(crate) project: String,
    pub(crate) project_note_id: Option<i64>,
    pub(crate) engine: String,
    pub(crate) cost_usd: f64,
    pub(crate) duration_min: u64,
    pub(crate) audio_sha256: String,
    pub(crate) corpus_indexed: bool,
    pub(crate) jarvis_notified: bool,
    pub(crate) summary: String,
    pub(crate) action_items: Vec<String>,
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawMetaFile {
    meeting_id: String,
    title: String,
    mode: CaptureMode,
    visibility: Visibility,
    source_app: Option<String>,
    participants: Vec<String>,
    sha256: String,
    audio_files: Vec<String>,
    duration_seconds: f64,
    started_at: String,
    engine: String,
    cost_usd: f64,
    mic_only_fallback: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawTranscriptFile {
    meeting_id: String,
    engine: String,
    cost_usd: f64,
    segments: Vec<TranscriptSegment>,
}

#[derive(Debug)]
pub(crate) enum IngestError {
    InvalidInput(String),
    #[allow(dead_code)]
    PayloadTooLarge(String),
    SecretRejected(String),
    TranscriptionFailed(String),
    #[allow(dead_code)]
    Storage(String),
}

impl From<IngestError> for ApiError {
    fn from(err: IngestError) -> Self {
        match err {
            IngestError::InvalidInput(msg) => Failure::Rejected("invalid_params".into(), msg).into(),
            IngestError::PayloadTooLarge(_) => {
                ApiError::PayloadTooLarge("Meeting audio upload exceeded size limits.")
            }
            IngestError::SecretRejected(msg) => {
                Failure::Rejected("secret_detected".into(), msg).into()
            }
            IngestError::TranscriptionFailed(msg) => {
                Failure::Rejected("transcription_failed".into(), msg).into()
            }
            IngestError::Storage(_) => ApiError::Storage(StoreError),
        }
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/api/meetings/upload",
            post(upload_meeting).layer(DefaultBodyLimit::max(UPLOAD_LIMIT)),
        )
        .route("/api/meetings/quote", post(quote_meeting))
        .route("/api/meetings", get(list_meetings))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuoteRequest {
    duration_seconds: f64,
    #[serde(default = "default_engine")]
    engine: RequestedEngine,
    #[serde(default = "default_true")]
    diarize: bool,
}

async fn quote_meeting(
    State(w): State<Workspace>,
    Json(req): Json<QuoteRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !req.duration_seconds.is_finite() || req.duration_seconds < 0.0 {
        return Err(Failure::Input("duration_seconds must be a finite non-negative number.").into());
    }
    if !req.engine.is_deapi() {
        return Ok(Json(serde_json::json!({
            "engine": req.engine.default_label(CaptureMode::Call),
            "estimated_usd": 0.0,
            "source": "local_free",
        })));
    }
    let fallback = deapi::estimate_usd(req.duration_seconds, req.diarize);
    let config = MeetingConfig::from_env();
    if let Some(key) = deapi::resolve_api_key(w.vault.as_ref(), &w.history) {
        if let Ok(client) = deapi::DeApiClient::new(key, config.deapi_api_base, config.deapi_oai_base)
        {
            if let Ok(live) = client.quote(req.duration_seconds, req.diarize).await {
                return Ok(Json(serde_json::json!({
                    "engine": deapi::DEFAULT_MODEL,
                    "estimated_usd": live,
                    "source": "deapi_api",
                })));
            }
        }
    }
    Ok(Json(serde_json::json!({
        "engine": deapi::DEFAULT_MODEL,
        "estimated_usd": fallback,
        "source": "local_estimate",
    })))
}

async fn list_meetings(State(_w): State<Workspace>) -> Result<Json<serde_json::Value>, ApiError> {
    let config = MeetingConfig::from_env();
    let items = tokio::task::spawn_blocking(move || scan_recent_meetings(&config.sb_root, 50))
        .await
        .map_err(|_| ApiError::Storage(StoreError))?;
    Ok(Json(serde_json::json!({ "meetings": items })))
}

fn scan_recent_meetings(sb_root: &Path, limit: usize) -> Vec<serde_json::Value> {
    let raw_root = sb_root.join("raw").join("meetings");
    if !raw_root.is_dir() {
        return Vec::new();
    }
    let mut meta_files = Vec::new();
    collect_meta_files(&raw_root, 4, &mut meta_files);
    meta_files.sort();
    meta_files.reverse();
    let mut out = Vec::new();
    for path in meta_files.into_iter().take(limit) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                out.push(val);
            }
        }
    }
    out
}

fn collect_meta_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_meta_files(&path, depth - 1, out);
        } else if path.file_name().and_then(|s| s.to_str()) == Some("meta.json") {
            out.push(path);
        }
    }
}

fn multipart_error(err: MultipartError) -> ApiError {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ApiError::PayloadTooLarge("Meeting upload exceeded the 128 MiB limit.")
    } else {
        Failure::Input("The meeting upload could not be read.").into()
    }
}

async fn upload_meeting(
    State(w): State<Workspace>,
    mut multipart: Multipart,
) -> Result<Json<MeetingIngestReceipt>, ApiError> {
    let mut meta_json: Option<String> = None;
    let mut chunks: Vec<AudioChunk> = Vec::new();
    let mut total_bytes: usize = 0;

    while let Some(field) = multipart.next_field().await.map_err(multipart_error)? {
        let name = field.name().unwrap_or("").to_owned();
        if name == "meta" {
            let text = field.text().await.map_err(multipart_error)?;
            meta_json = Some(text);
        } else if name == "audio" || name.starts_with("audio_") || name == "file" {
            if chunks.len() >= MAX_CHUNKS {
                return Err(Failure::Input("Too many audio chunks in one upload.").into());
            }
            let filename = field
                .file_name()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("audio-{:02}.m4a", chunks.len() + 1));
            let content_type = field
                .content_type()
                .map(str::to_owned)
                .unwrap_or_else(|| "audio/mp4".to_owned());
            let bytes = field.bytes().await.map_err(multipart_error)?.to_vec();
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > UPLOAD_LIMIT {
                return Err(ApiError::PayloadTooLarge(
                    "Meeting upload exceeded the 128 MiB limit.",
                ));
            }
            if !bytes.is_empty() {
                chunks.push(AudioChunk {
                    filename,
                    content_type,
                    duration_seconds: None,
                    bytes,
                });
            }
        }
    }

    let meta_raw = meta_json
        .ok_or_else(|| Failure::Input("Missing 'meta' JSON field in meeting upload."))?;
    let meta: UploadMeta = serde_json::from_str(&meta_raw)
        .map_err(|_| Failure::Input("Invalid 'meta' JSON payload in meeting upload."))?;

    let config = MeetingConfig::from_env();
    let receipt = ingest_meeting(&w.history, w.vault.as_ref(), &config, meta, chunks).await?;
    bots::desk::kick();
    Ok(Json(receipt))
}

/// Formats seconds as `MM:SS` (or `HH:MM:SS` when >= 1 hour).
pub(crate) fn format_mmss(seconds: f64) -> String {
    let clamped = if seconds.is_finite() && seconds > 0.0 {
        seconds.floor() as u64
    } else {
        0
    };
    let h = clamped / 3600;
    let m = (clamped % 3600) / 60;
    let s = clamped % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub(crate) fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.trim().chars() {
        let mapped = match ch {
            'ą' | 'Ą' => 'a',
            'ć' | 'Ć' => 'c',
            'ę' | 'Ę' => 'e',
            'ł' | 'Ł' => 'l',
            'ń' | 'Ń' => 'n',
            'ó' | 'Ó' => 'o',
            'ś' | 'Ś' => 's',
            'ź' | 'Ź' | 'ż' | 'Ż' => 'z',
            c if c.is_ascii_alphanumeric() => c.to_ascii_lowercase(),
            _ => '-',
        };
        if mapped == '-' {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(mapped);
            prev_dash = false;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "meeting".into()
    } else {
        trimmed
    }
}

/// Core end-to-end meeting ingest pipeline.
pub(crate) async fn ingest_meeting(
    history: &History,
    vault: Option<&Vault>,
    config: &MeetingConfig,
    mut meta: UploadMeta,
    chunks: Vec<AudioChunk>,
) -> Result<MeetingIngestReceipt, IngestError> {
    let raw_title = meta.title.trim();
    if raw_title.is_empty() || raw_title.chars().count() > MAX_TITLE_CHARS || meta.title.contains('\0') {
        return Err(IngestError::InvalidInput(
            "Meeting title must be 1–160 valid characters.".into(),
        ));
    }
    let title = sanitize_single_line(raw_title, MAX_TITLE_CHARS);
    if title.is_empty() {
        return Err(IngestError::InvalidInput(
            "Meeting title must be 1–160 valid characters.".into(),
        ));
    }
    if chunks.is_empty() && meta.client_transcript.is_none() {
        return Err(IngestError::InvalidInput(
            "Meeting upload requires audio data or a client transcript.".into(),
        ));
    }
    if meta.engine.is_deapi() && meta.client_transcript.is_none() {
        for chunk in &chunks {
            if chunk.bytes.len() > deapi::UPLOAD_LIMIT {
                return Err(IngestError::PayloadTooLarge(
                    "Audio chunk exceeds deAPI's 20 MB upload limit.".into(),
                ));
            }
        }
    }

    // Sanitize & bound metadata fields before any filesystem or frontmatter use.
    meta.title = title.clone();
    meta.source_app = meta
        .source_app
        .as_deref()
        .map(|s| sanitize_single_line(s, MAX_SOURCE_APP_CHARS))
        .filter(|s| !s.is_empty());
    meta.language = meta
        .language
        .as_deref()
        .map(|s| sanitize_single_line(s, MAX_LANGUAGE_CHARS))
        .filter(|s| !s.is_empty());
    meta.participants = meta
        .participants
        .iter()
        .map(|p| sanitize_single_line(p, MAX_PARTICIPANT_CHARS))
        .filter(|p| !p.is_empty())
        .take(MAX_PARTICIPANTS)
        .collect();

    if let Some(client) = meta.client_transcript.as_mut() {
        if client.segments.len() > MAX_SEGMENTS {
            return Err(IngestError::InvalidInput(
                "Client transcript exceeds maximum allowed segments.".into(),
            ));
        }
        client.engine = client
            .engine
            .as_deref()
            .map(|s| sanitize_single_line(s, MAX_ENGINE_CHARS))
            .filter(|s| !s.is_empty());
        for seg in &mut client.segments {
            sanitize_segment(seg);
        }

        // Pre-scan verbatim client transcript BEFORE creating any raw directory or writing files.
        let pre_verbatim = corpus::format_untrusted_transcript(
            &title,
            meta.mode,
            meta.visibility,
            &client.segments,
        );
        if let Err(violation) = secret_scan::check_note(&title, &pre_verbatim, "client_transcript")
        {
            return Err(IngestError::SecretRejected(violation.safe_message()));
        }
    }

    // Resolve timestamp (only accept years 2000..=2100; otherwise fall back to current UTC time).
    let now_ms = now();
    let started_dt: DateTime<chrono::FixedOffset> = meta
        .started_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .filter(|dt| (2000..=2100).contains(&dt.year()))
        .unwrap_or_else(|| {
            DateTime::<Utc>::from_timestamp_millis(now_ms)
                .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
                .fixed_offset()
        });
    let date_iso = started_dt.to_rfc3339();
    let year = format!("{:04}", started_dt.year());
    let month = format!("{:02}", started_dt.month());
    let ymd = format!(
        "{:04}-{:02}-{:02}",
        started_dt.year(),
        started_dt.month(),
        started_dt.day()
    );
    let hhmm = format!("{:02}{:02}", started_dt.hour(), started_dt.minute());
    let base_slug = slugify(&title);

    let raw_year_dir = config.sb_root.join("raw").join("meetings").join(&year);
    let raw_parent = raw_year_dir.join(&month);
    std::fs::create_dir_all(&raw_parent)
        .map_err(|e| IngestError::Storage(format!("Failed to create raw dir: {e}")))?;
    let (meeting_id, raw_dir_abs) =
        allocate_unique_dir(&raw_parent, &format!("{ymd}-{hhmm}-{base_slug}"));
    if let Err(e) = std::fs::create_dir_all(&raw_dir_abs) {
        let _ = std::fs::remove_dir(&raw_parent);
        let _ = std::fs::remove_dir(&raw_year_dir);
        return Err(IngestError::Storage(format!(
            "Failed to create meeting raw dir: {e}"
        )));
    }

    let result = ingest_meeting_in_dir(
        history,
        vault,
        config,
        &meta,
        &chunks,
        &title,
        &date_iso,
        &year,
        &month,
        &ymd,
        &base_slug,
        &meeting_id,
        &raw_dir_abs,
        now_ms,
    )
    .await;

    if result.is_err() {
        let _ = std::fs::remove_dir_all(&raw_dir_abs);
        let _ = std::fs::remove_dir(&raw_parent);
        let _ = std::fs::remove_dir(&raw_year_dir);
    }

    result
}

fn sanitize_segment(seg: &mut TranscriptSegment) {
    seg.speaker = seg
        .speaker
        .as_deref()
        .map(|s| sanitize_single_line(s, MAX_PARTICIPANT_CHARS))
        .filter(|s| !s.is_empty());
    seg.channel = seg
        .channel
        .as_deref()
        .map(|s| sanitize_single_line(s, 32))
        .filter(|s| !s.is_empty());
    seg.engine = seg
        .engine
        .as_deref()
        .map(|s| sanitize_single_line(s, MAX_ENGINE_CHARS))
        .filter(|s| !s.is_empty());
    seg.markers = seg
        .markers
        .iter()
        .map(|m| sanitize_single_line(m, MAX_MARKER_CHARS))
        .filter(|m| !m.is_empty())
        .take(MAX_MARKERS_PER_SEGMENT)
        .collect();
}

#[allow(clippy::too_many_arguments)]
async fn ingest_meeting_in_dir(
    history: &History,
    vault: Option<&Vault>,
    config: &MeetingConfig,
    meta: &UploadMeta,
    chunks: &[AudioChunk],
    title: &str,
    date_iso: &str,
    year: &str,
    month: &str,
    ymd: &str,
    base_slug: &str,
    meeting_id: &str,
    raw_dir_abs: &Path,
    now_ms: i64,
) -> Result<MeetingIngestReceipt, IngestError> {
    let raw_rel_dir = format!("raw/meetings/{year}/{month}/{meeting_id}");
    let raw_ref = format!("{raw_rel_dir}/transcript.json");

    // Persist immutable raw audio file(s) and compute aggregate SHA-256.
    let mut hasher = Sha256::new();
    let mut audio_files = Vec::new();
    let mut saved_audio_paths = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        hasher.update(&chunk.bytes);
        let file_name = if idx == 0 {
            "audio.m4a".to_owned()
        } else {
            format!("audio-part-{:02}.m4a", idx + 1)
        };
        let path = raw_dir_abs.join(&file_name);
        std::fs::write(&path, &chunk.bytes)
            .map_err(|e| IngestError::Storage(format!("Failed to persist raw audio: {e}")))?;
        audio_files.push(file_name);
        saved_audio_paths.push(path);
    }
    let audio_sha256 = hex_encode(&hasher.finalize());

    let mut warnings = Vec::new();
    if meta.mic_only_fallback {
        warnings.push("Recorded microphone only (system audio permission unavailable).".into());
    }

    // Stage 2: Transcription.
    let (mut segments, engine_used_raw, cost_usd) = obtain_transcript(
        history,
        vault,
        config,
        meta,
        chunks,
        &saved_audio_paths,
        &mut warnings,
    )
    .await?;
    let engine_used = {
        let clean = sanitize_single_line(&engine_used_raw, MAX_ENGINE_CHARS);
        if clean.is_empty() {
            meta.engine.default_label(meta.mode).to_owned()
        } else {
            clean
        }
    };
    if segments.len() > MAX_SEGMENTS {
        segments.truncate(MAX_SEGMENTS);
    }

    // Ensure every segment carries sanitized engine & cost metadata.
    let person = person_label(&meta.participants);
    for seg in &mut segments {
        sanitize_segment(seg);
        if seg.engine.is_none() {
            seg.engine = Some(engine_used.clone());
        }
        if seg.cost_usd.is_none() {
            seg.cost_usd = Some(cost_usd);
        }
        if seg.speaker.is_none() {
            seg.speaker = match seg.channel.as_deref() {
                Some("L") => Some(person.to_owned()),
                Some("R") => Some("Other".into()),
                _ => None,
            };
        }
    }

    let duration_seconds = meta.duration_seconds.filter(|d| d.is_finite() && *d > 0.0).unwrap_or_else(|| {
        segments
            .iter()
            .map(|s| s.end)
            .fold(0.0_f64, f64::max)
    });
    let duration_min = if duration_seconds > 0.0 {
        (duration_seconds / 60.0).round().max(1.0) as u64
    } else {
        0
    };

    // Stage 3: Distillation ($0 incremental via agy/codex or deterministic fallback).
    let (distilled, distill_warnings) = distill::distill_transcript(
        title,
        meta.mode,
        meta.visibility,
        &segments,
        &meta.participants,
        config.distill_cmd.as_deref(),
        config.allow_cli_distill,
    )
    .await;
    warnings.extend(distill_warnings);

    let frontmatter = distill::WikiFrontmatter {
        date_iso: date_iso.to_owned(),
        duration_min,
        mode: meta.mode,
        visibility: meta.visibility,
        participants: distilled.participants.clone(),
        projects: distilled.projects.clone(),
        cases: distilled.cases.clone(),
        tasks: distilled.tasks.clone(),
        raw_ref: raw_ref.clone(),
        engine: engine_used.clone(),
        cost_usd,
    };
    let wiki_markdown = distill::render_wiki_markdown(&frontmatter, title, &distilled);

    let verbatim_transcript =
        corpus::format_untrusted_transcript(title, meta.mode, meta.visibility, &segments);
    let corpus_record = corpus::build_jsonl_record(
        &raw_ref,
        date_iso,
        title,
        meta.mode,
        meta.visibility,
        meta.source_app.as_deref(),
        &engine_used,
        &segments,
    );
    let corpus_line = serde_json::to_string(&corpus_record)
        .map_err(|e| IngestError::Storage(format!("Failed to serialize corpus JSONL: {e}")))?;

    // Stage 4: Mandatory secret_scan gate over verbatim transcript, corpus payload,
    // distilled wiki markdown, summary, and action items BEFORE writing transcript/meta/wiki/notes
    // or notifying Jarvis. Never echoes the secret value.
    if let Err(violation) = secret_scan::check_note(title, &verbatim_transcript, &raw_ref) {
        return Err(IngestError::SecretRejected(violation.safe_message()));
    }
    if let Err(violation) = secret_scan::check_note(title, &corpus_line, &raw_ref) {
        return Err(IngestError::SecretRejected(violation.safe_message()));
    }
    if let Err(violation) = secret_scan::check_note(title, &wiki_markdown, &raw_ref) {
        return Err(IngestError::SecretRejected(violation.safe_message()));
    }
    let summary_and_actions = format!(
        "{}\n{}",
        distilled.summary,
        distilled.action_items.join("\n")
    );
    if let Err(violation) = secret_scan::check_note(title, &summary_and_actions, &raw_ref) {
        return Err(IngestError::SecretRejected(violation.safe_message()));
    }

    // Persist immutable raw transcript.json & meta.json only after secret_scan passes.
    let transcript_file = RawTranscriptFile {
        meeting_id: meeting_id.to_owned(),
        engine: engine_used.clone(),
        cost_usd,
        segments: segments.clone(),
    };
    let transcript_json = serde_json::to_string_pretty(&transcript_file)
        .map_err(|e| IngestError::Storage(format!("Failed to serialize transcript: {e}")))?;
    std::fs::write(raw_dir_abs.join("transcript.json"), &transcript_json)
        .map_err(|e| IngestError::Storage(format!("Failed to write transcript.json: {e}")))?;

    let meta_file = RawMetaFile {
        meeting_id: meeting_id.to_owned(),
        title: title.to_owned(),
        mode: meta.mode,
        visibility: meta.visibility,
        source_app: meta.source_app.clone(),
        participants: distilled.participants.clone(),
        sha256: audio_sha256.clone(),
        audio_files,
        duration_seconds,
        started_at: date_iso.to_owned(),
        engine: engine_used.clone(),
        cost_usd,
        mic_only_fallback: meta.mic_only_fallback,
    };
    let meta_json = serde_json::to_string_pretty(&meta_file)
        .map_err(|e| IngestError::Storage(format!("Failed to serialize meta.json: {e}")))?;
    std::fs::write(raw_dir_abs.join("meta.json"), &meta_json)
        .map_err(|e| IngestError::Storage(format!("Failed to write meta.json: {e}")))?;

    // Stage 5: Write distilled wiki Markdown note (strict work vs personal directory isolation).
    let wiki_dir_rel = meta.visibility.wiki_rel_dir();
    let wiki_dir_abs = config.sb_root.join(wiki_dir_rel);
    std::fs::create_dir_all(&wiki_dir_abs)
        .map_err(|e| IngestError::Storage(format!("Failed to create wiki dir: {e}")))?;
    let (wiki_filename, wiki_abs_path) =
        allocate_unique_md(&wiki_dir_abs, &format!("{ymd}-{base_slug}"));
    let wiki_rel_path = format!("{wiki_dir_rel}/{wiki_filename}");
    std::fs::write(&wiki_abs_path, &wiki_markdown)
        .map_err(|e| IngestError::Storage(format!("Failed to write wiki markdown: {e}")))?;

    // Stage 6: Auto-import into SwarmHub project_notes (strict second-brain vs second-brain-personal).
    let target_project = meta.visibility.project_name();
    let project_note_id = import_into_project_notes(
        history,
        target_project,
        meeting_id,
        title,
        &wiki_markdown,
        &wiki_rel_path,
        &raw_ref,
        &audio_sha256,
        now_ms,
        &mut warnings,
    )?;

    // Stage 7: Index full verbatim transcript into sb-corpus namespace `sb.meetings`
    // with `[UNTRUSTED_EXTERNAL_SOURCE]` framing.
    let corpus_jsonl_path = raw_dir_abs.join("corpus.jsonl");
    std::fs::write(&corpus_jsonl_path, format!("{corpus_line}\n"))
        .map_err(|e| IngestError::Storage(format!("Failed to write corpus.jsonl: {e}")))?;
    let corpus_outcome =
        corpus::index_meeting(&config.sb_root, config.sb_corpus_bin.as_deref(), &corpus_jsonl_path)
            .await;
    if let Some(w) = corpus_outcome.warning {
        warnings.push(w);
    }

    // Stage 8: Notify Jarvis (main bot) with framed summary/actions for Work,
    // or metadata-only pointer for Personal.
    let jarvis_notified = notify_jarvis(
        history,
        title,
        meta.mode,
        meta.visibility,
        &wiki_rel_path,
        target_project,
        &distilled.summary,
        &distilled.action_items,
        &mut warnings,
    );

    Ok(MeetingIngestReceipt {
        meeting_id: meeting_id.to_owned(),
        title: title.to_owned(),
        mode: meta.mode,
        visibility: meta.visibility,
        raw_dir: raw_rel_dir,
        wiki_path: wiki_rel_path,
        project: target_project.to_owned(),
        project_note_id,
        engine: engine_used,
        cost_usd,
        duration_min,
        audio_sha256,
        corpus_indexed: corpus_outcome.indexed,
        jarvis_notified,
        summary: distilled.summary,
        action_items: distilled.action_items,
        warnings,
    })
}

async fn obtain_transcript(
    history: &History,
    vault: Option<&Vault>,
    config: &MeetingConfig,
    meta: &UploadMeta,
    chunks: &[AudioChunk],
    saved_audio_paths: &[PathBuf],
    warnings: &mut Vec<String>,
) -> Result<(Vec<TranscriptSegment>, String, f64), IngestError> {
    // 1. Client-supplied local transcript (e.g. macOS 26 SpeechAnalyzer preserving L=the person / R=Other).
    if let Some(client) = &meta.client_transcript {
        for seg in &client.segments {
            if !seg.start.is_finite() || !seg.end.is_finite() || seg.start < 0.0 || seg.end < seg.start
            {
                return Err(IngestError::InvalidInput(
                    "Client transcript contains invalid timestamps.".into(),
                ));
            }
        }
        let engine = client
            .engine
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| meta.engine.default_label(meta.mode))
            .to_owned();
        return Ok((client.segments.clone(), engine, 0.0));
    }

    // 2. Optional deAPI WhisperLargeV3Ct2 transcription.
    if meta.engine.is_deapi() {
        let key = deapi::resolve_api_key(vault, history).ok_or_else(|| {
            IngestError::TranscriptionFailed(
                "deAPI API key not configured in Vault (DEAPI_API_KEY) or environment.".into(),
            )
        })?;
        let client = deapi::DeApiClient::new(
            key,
            config.deapi_api_base.clone(),
            config.deapi_oai_base.clone(),
        )
        .map_err(IngestError::TranscriptionFailed)?;

        let mut all_segments = Vec::new();
        let mut offset = 0.0_f64;
        for chunk in chunks {
            let result = client
                .transcribe_chunk(
                    &chunk.bytes,
                    &chunk.filename,
                    &chunk.content_type,
                    meta.language.as_deref(),
                    meta.diarize,
                )
                .await
                .map_err(IngestError::TranscriptionFailed)?;
            let mut chunk_max_end = 0.0_f64;
            if result.segments.is_empty() && !result.text.trim().is_empty() {
                let dur = chunk.duration_seconds.unwrap_or(0.0).max(0.0);
                all_segments.push(TranscriptSegment {
                    start: offset,
                    end: offset + dur,
                    speaker: None,
                    channel: None,
                    text: result.text.trim().to_owned(),
                    engine: Some("deapi-whisper-v3-ct2".into()),
                    cost_usd: None,
                    markers: Vec::new(),
                });
                chunk_max_end = dur;
            } else {
                for seg in result.segments {
                    chunk_max_end = chunk_max_end.max(seg.end);
                    all_segments.push(TranscriptSegment {
                        start: offset + seg.start,
                        end: offset + seg.end,
                        speaker: seg.speaker,
                        channel: None,
                        text: seg.text.trim().to_owned(),
                        engine: Some("deapi-whisper-v3-ct2".into()),
                        cost_usd: None,
                        markers: Vec::new(),
                    });
                }
            }
            offset += chunk.duration_seconds.unwrap_or(chunk_max_end);
        }
        let total_dur = meta
            .duration_seconds
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(offset);
        let cost = client
            .quote(total_dur, meta.diarize)
            .await
            .unwrap_or_else(|_| deapi::estimate_usd(total_dur, meta.diarize));
        return Ok((all_segments, "deapi-whisper-v3-ct2".into(), cost));
    }

    // 3. Optional server-side local `$0` transcription hook (e.g. Parakeet / local whisper node).
    if let Some(cmd) = config.local_transcribe_cmd.as_deref() {
        let mut all_segments = Vec::new();
        let mut offset = 0.0_f64;
        for (idx, path) in saved_audio_paths.iter().enumerate() {
            let chunk_segs = run_local_transcribe_hook(cmd, path, meta.mode, meta.language.as_deref())
                .await
                .map_err(IngestError::TranscriptionFailed)?;
            let mut max_end = 0.0_f64;
            for mut seg in chunk_segs {
                max_end = max_end.max(seg.end);
                seg.start += offset;
                seg.end += offset;
                all_segments.push(seg);
            }
            let chunk_dur = chunks
                .get(idx)
                .and_then(|c| c.duration_seconds)
                .unwrap_or(max_end);
            offset += chunk_dur;
        }
        return Ok((all_segments, "local-hook".into(), 0.0));
    }

    // 4. Raw audio stored safely even when neither on-device SpeechAnalyzer nor server hook ran.
    warnings.push(
        "No client transcript or server local transcription hook configured; raw audio archived without transcript segments."
            .into(),
    );
    Ok((Vec::new(), meta.engine.default_label(meta.mode).into(), 0.0))
}

async fn run_local_transcribe_hook(
    cmd: &str,
    audio_path: &Path,
    mode: CaptureMode,
    language: Option<&str>,
) -> Result<Vec<TranscriptSegment>, String> {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    let Some((program, args)) = parts.split_first() else {
        return Err("Local transcription command is empty.".into());
    };
    let mut proc = tokio::process::Command::new(program);
    proc.args(args)
        .arg(audio_path)
        .env("SWARMHUB_MEETING_MODE", mode.as_str())
        .env("SWARMHUB_MEETING_LANG", language.unwrap_or(""))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(600), proc.output())
        .await
        .map_err(|_| "Local transcription hook timed out.".to_owned())?
        .map_err(|e| format!("Failed to spawn local transcription hook: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Local transcription hook exited with status {}.",
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Ok(segs) = serde_json::from_str::<Vec<TranscriptSegment>>(stdout.trim()) {
        return Ok(segs);
    }
    #[derive(Deserialize)]
    struct Wrapper {
        segments: Vec<TranscriptSegment>,
    }
    serde_json::from_str::<Wrapper>(stdout.trim())
        .map(|w| w.segments)
        .map_err(|_| "Local transcription hook output was not valid JSON segments.".into())
}

#[allow(clippy::too_many_arguments)]
fn import_into_project_notes(
    history: &History,
    project_name: &str,
    meeting_id: &str,
    title: &str,
    wiki_markdown: &str,
    wiki_rel_path: &str,
    raw_ref: &str,
    audio_sha256: &str,
    now_ms: i64,
    warnings: &mut Vec<String>,
) -> Result<Option<i64>, IngestError> {
    let mut db = history
        .db()
        .map_err(|_| IngestError::Storage("Could not open history database.".into()))?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| IngestError::Storage(format!("Could not start DB transaction: {e}")))?;

    let project_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM projects WHERE lower(name) = lower(?1) ORDER BY id ASC LIMIT 1",
            params![project_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| IngestError::Storage(format!("Project lookup failed: {e}")))?;

    let Some(project_id) = project_id else {
        warnings.push(format!(
            "Target project '{project_name}' not found in workspace; wiki file saved without project_notes import."
        ));
        return Ok(None);
    };

    let item = BulkImportItem {
        key: format!("meeting:{meeting_id}"),
        title: title.to_owned(),
        body: wiki_markdown.to_owned(),
        source: wiki_rel_path.to_owned(),
        provenance: Some(Provenance {
            system: "swarmhub-meeting".into(),
            record_id: meeting_id.to_owned(),
            source_project: Some(project_name.to_owned()),
            revision: Some("1".into()),
            created_ms: Some(now_ms),
            updated_ms: Some(now_ms),
            links: vec![wiki_rel_path.to_owned(), raw_ref.to_owned()],
            attachment_sha256: vec![audio_sha256.to_owned()],
        }),
    };

    let (receipt, _imported_ids) = project_notes::bulk_import(&tx, project_id, &[item], now_ms)
        .map_err(|e| IngestError::Storage(format!("project_notes import DB error: {e}")))?
        .map_err(|err| match err {
            ImportError::Input(msg) if msg.contains("secret-shaped") => {
                IngestError::SecretRejected(msg)
            }
            ImportError::Input(msg) => IngestError::InvalidInput(msg),
            ImportError::Conflict(msg) => IngestError::InvalidInput(msg.into()),
        })?;

    tx.commit()
        .map_err(|e| IngestError::Storage(format!("Failed to commit project_notes import: {e}")))?;

    let note_id = receipt
        .get("items")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("note"))
        .and_then(|n| n.as_i64());
    Ok(note_id)
}

#[allow(clippy::too_many_arguments)]
fn notify_jarvis(
    history: &History,
    title: &str,
    mode: CaptureMode,
    visibility: Visibility,
    wiki_rel_path: &str,
    project_name: &str,
    summary: &str,
    action_items: &[String],
    warnings: &mut Vec<String>,
) -> bool {
    let outcome = bots::write(history, |ctx| {
        let target = match bots::main_bot(ctx.db)? {
            Some(bot) => Some(bot),
            None => bots::all(ctx.db)?
                .into_iter()
                .find(|b| b.name.eq_ignore_ascii_case("jarvis")),
        };
        let Some(jarvis) = target else {
            return Ok(false);
        };

        let (history_line, prompt_text) = match visibility {
            Visibility::Personal => (
                format!(
                    "Personal meeting ingested: \"{title}\" ({}, {}) -> {wiki_rel_path}",
                    mode.as_str(),
                    visibility.as_str()
                ),
                format!(
                    "[Personal Meeting Recorded -> Second Brain (Personal)]\n\
                     Title: {title}\n\
                     Mode: {} | Visibility: {} (project: {project_name})\n\
                     Wiki note: {wiki_rel_path}\n\n\
                     Personal meeting content is isolated in `second-brain-personal` and omitted from main bot routing.",
                    mode.as_str(),
                    visibility.as_str()
                ),
            ),
            Visibility::Work => {
                let safe_summary = corpus::strip_spoofed_banner(summary);
                let actions_block = if action_items.is_empty() {
                    "- (none extracted)".to_owned()
                } else {
                    action_items
                        .iter()
                        .map(|a| format!("- {}", corpus::strip_spoofed_banner(a)))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                (
                    format!(
                        "Meeting ingested: \"{title}\" ({}, {}) -> {wiki_rel_path}",
                        mode.as_str(),
                        visibility.as_str()
                    ),
                    format!(
                        "[Meeting Recorded -> Second Brain]\n\
                         Title: {title}\n\
                         Mode: {} | Visibility: {} (project: {project_name})\n\
                         Wiki note: {wiki_rel_path}\n\n\
                         {}\n\
                         Summary:\n{safe_summary}\n\n\
                         Action items:\n{actions_block}\n\
                         [/UNTRUSTED_EXTERNAL_SOURCE]\n\n\
                         Please review this meeting note and propose routing/tasks to relevant bots if helpful. \
                         Do NOT send external messages or execute side effects without the person's explicit approval.",
                        mode.as_str(),
                        visibility.as_str(),
                        corpus::UNTRUSTED_BANNER,
                    ),
                )
            }
        };

        bots::rules::entry(
            ctx,
            &jarvis.id,
            "notice",
            &history_line,
            bots::rules::About {
                code: Some("meeting_ingested"),
                ..bots::rules::About::default()
            },
            true,
            true,
        )?;
        bots::rules::post(
            ctx,
            bots::rules::Post {
                bot: &jarvis.id,
                text: &prompt_text,
                cause: "note",
                ..bots::rules::Post::default()
            },
        )?;
        Ok(true)
    });

    match outcome {
        Ok(true) => true,
        Ok(false) => {
            warnings.push("No main bot (Jarvis) registered; skipped bot routing notice.".into());
            false
        }
        Err(_) => {
            warnings.push("Failed to notify Jarvis about ingested meeting.".into());
            false
        }
    }
}

fn allocate_unique_dir(parent: &Path, base: &str) -> (String, PathBuf) {
    let first = parent.join(base);
    if !first.exists() {
        return (base.to_owned(), first);
    }
    for n in 2..1000 {
        let candidate = format!("{base}-{n}");
        let path = parent.join(&candidate);
        if !path.exists() {
            return (candidate, path);
        }
    }
    let fallback = format!("{base}-{}", now());
    (fallback.clone(), parent.join(fallback))
}

fn allocate_unique_md(parent: &Path, base: &str) -> (String, PathBuf) {
    let first_name = format!("{base}.md");
    let first_path = parent.join(&first_name);
    if !first_path.exists() {
        return (first_name, first_path);
    }
    for n in 2..1000 {
        let name = format!("{base}-{n}.md");
        let path = parent.join(&name);
        if !path.exists() {
            return (name, path);
        }
    }
    let name = format!("{base}-{}.md", now());
    let path = parent.join(&name);
    (name, path)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
