//! Ephemeral local voice-message transcription (`POST /api/voice/transcribe`).
//!
//! Contract:
//! - Authenticated `POST /api/voice/transcribe` (workspace Bearer token).
//! - `multipart/form-data` with one file field `"audio"` (m4a or wav; `"file"` also accepted).
//! - `200 OK` returns `{"text": string, "language": string|null, "duration_ms": number}`.
//! - Errors return the usual API JSON (`{"error": string, "code": string}`), with distinct
//!   code `"voice_not_configured"` (503) when no local engine is set up.
//!
//! Enforces size, duration, concurrency, and wall-clock time limits; runs the configured
//! local engine directly without a shell; deletes all temporary audio via RAII drop guards;
//! never logs audio bytes, filenames, stdout/stderr, or transcript text.

use crate::Workspace;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, State, multipart::MultipartError},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    net::IpAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

/// Maximum audio payload size (10 MiB — ~20 minutes of 64 kbps AAC).
pub(crate) const DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024;
/// Multipart HTTP body ceiling (allows framing overhead above the 10 MiB audio cap).
pub(crate) const VOICE_BODY_LIMIT: usize = 11 * 1024 * 1024;
/// Default maximum audio duration (5 minutes).
pub(crate) const DEFAULT_MAX_DURATION_SECS: f64 = 300.0;
/// Server-side grace tolerance above `max_duration_secs` so a client auto-stopping at 300 s
/// (e.g. sampled in 250 ms timer ticks -> 300.25 s) is never rejected on send or retry.
pub(crate) const DURATION_TOLERANCE_SECS: f64 = 10.0;
/// Default wall-clock deadline for probing + transcoding + transcription.
pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 150;
/// Default maximum concurrent transcriptions on this server.
const DEFAULT_CONCURRENCY: usize = 2;

const ALLOWED_EXTENSIONS: &[&str] = &[
    "m4a", "mp4", "wav", "ogg", "opus", "mp3", "flac", "webm", "caf", "aac",
];

/// Configured local transcription backend. No cloud / paid APIs are supported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VoiceEngine {
    /// No local engine has been configured yet.
    Unconfigured,
    /// `ffmpeg` -> 16 kHz mono WAV -> `whisper-cli` (`-oj` JSON output).
    Whisper {
        ffmpeg_bin: PathBuf,
        whisper_bin: PathBuf,
        model_path: PathBuf,
    },
    /// Arbitrary local executable + arguments invoked directly (never through a shell).
    /// Receives `<audio_path>` as the final argument and `SWARMHUB_VOICE_LANG` in env.
    Command {
        program: PathBuf,
        args: Vec<String>,
    },
    /// Local / Tailscale-only HTTP transcription worker (e.g. `mini-m1` -> `mini-m4`
    /// over Tailscale). Public internet hosts are refused.
    LocalHttp {
        url: String,
        token: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct VoiceConfig {
    pub(crate) engine: VoiceEngine,
    pub(crate) ffprobe_bin: Option<PathBuf>,
    pub(crate) default_language: String,
    pub(crate) max_bytes: usize,
    pub(crate) max_duration_secs: f64,
    pub(crate) timeout: Duration,
    pub(crate) concurrency: usize,
}

impl VoiceConfig {
    pub(crate) fn from_env() -> Self {
        let engine = parse_engine_from_env();
        let ffprobe_bin = resolve_optional_bin("SWARMHUB_VOICE_FFPROBE_BIN", "ffprobe");
        let default_language = std::env::var("SWARMHUB_VOICE_LANG")
            .ok()
            .and_then(|v| sanitize_language(&v).ok())
            .unwrap_or_else(|| "auto".to_owned());
        let max_bytes = std::env::var("SWARMHUB_VOICE_MAX_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|n| n.clamp(1024, DEFAULT_MAX_BYTES))
            .unwrap_or(DEFAULT_MAX_BYTES);
        let max_duration_secs = std::env::var("SWARMHUB_VOICE_MAX_DURATION_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d >= 1.0)
            .map(|d| d.min(1800.0))
            .unwrap_or(DEFAULT_MAX_DURATION_SECS);
        let timeout_secs = std::env::var("SWARMHUB_VOICE_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|s| s.clamp(1, 300))
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        let concurrency = std::env::var("SWARMHUB_VOICE_CONCURRENCY")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|c| c.clamp(1, 8))
            .unwrap_or(DEFAULT_CONCURRENCY);
        Self {
            engine,
            ffprobe_bin,
            default_language,
            max_bytes,
            max_duration_secs,
            timeout: Duration::from_secs(timeout_secs),
            concurrency,
        }
    }

    pub(crate) fn effective_max_duration_secs(&self) -> f64 {
        self.max_duration_secs + DURATION_TOLERANCE_SECS
    }
}

fn read_local_token_from_env() -> Option<String> {
    if let Some(tok) = non_empty_env("SWARMHUB_VOICE_LOCAL_TOKEN") {
        return Some(tok);
    }
    let path = non_empty_env("SWARMHUB_VOICE_LOCAL_TOKEN_FILE")?;
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn resolve_default_bin(env_name: &str, name: &str) -> PathBuf {
    if let Some(v) = non_empty_env(env_name) {
        return PathBuf::from(v);
    }
    let homebrew = PathBuf::from(format!("/opt/homebrew/bin/{name}"));
    if homebrew.is_file() {
        return homebrew;
    }
    PathBuf::from(name)
}

fn resolve_optional_bin(env_name: &str, name: &str) -> Option<PathBuf> {
    if let Some(v) = non_empty_env(env_name) {
        if v == "none" || v == "off" {
            return None;
        }
        return Some(PathBuf::from(v));
    }
    let homebrew = PathBuf::from(format!("/opt/homebrew/bin/{name}"));
    if homebrew.is_file() {
        return Some(homebrew);
    }
    let usr_bin = PathBuf::from(format!("/usr/bin/{name}"));
    if usr_bin.is_file() {
        return Some(usr_bin);
    }
    None
}

fn parse_engine_from_env() -> VoiceEngine {
    let explicit = non_empty_env("SWARMHUB_VOICE_ENGINE").map(|s| s.to_ascii_lowercase());
    let cmd = non_empty_env("SWARMHUB_VOICE_TRANSCRIBE_CMD");
    let local_url = non_empty_env("SWARMHUB_VOICE_LOCAL_URL");
    let whisper_model = non_empty_env("SWARMHUB_VOICE_WHISPER_MODEL");

    match explicit.as_deref() {
        Some("none" | "off" | "disabled") => VoiceEngine::Unconfigured,
        Some("whisper") => match whisper_model {
            Some(model) => VoiceEngine::Whisper {
                ffmpeg_bin: resolve_default_bin("SWARMHUB_VOICE_FFMPEG_BIN", "ffmpeg"),
                whisper_bin: resolve_default_bin("SWARMHUB_VOICE_WHISPER_BIN", "whisper-cli"),
                model_path: PathBuf::from(model),
            },
            None => VoiceEngine::Unconfigured,
        },
        Some("command" | "parakeet") => cmd
            .as_deref()
            .and_then(split_argv)
            .map(|(program, args)| VoiceEngine::Command { program, args })
            .unwrap_or(VoiceEngine::Unconfigured),
        Some("local-http" | "local_http" | "tailscale") => match local_url {
            Some(url) => VoiceEngine::LocalHttp {
                url,
                token: read_local_token_from_env(),
            },
            None => VoiceEngine::Unconfigured,
        },
        Some(_) => VoiceEngine::Unconfigured,
        None => {
            if let Some((program, args)) = cmd.as_deref().and_then(split_argv) {
                VoiceEngine::Command { program, args }
            } else if let Some(url) = local_url {
                VoiceEngine::LocalHttp {
                    url,
                    token: read_local_token_from_env(),
                }
            } else if let Some(model) = whisper_model {
                VoiceEngine::Whisper {
                    ffmpeg_bin: resolve_default_bin("SWARMHUB_VOICE_FFMPEG_BIN", "ffmpeg"),
                    whisper_bin: resolve_default_bin("SWARMHUB_VOICE_WHISPER_BIN", "whisper-cli"),
                    model_path: PathBuf::from(model),
                }
            } else {
                VoiceEngine::Unconfigured
            }
        }
    }
}

/// Splits a command string into `(program, args)` without invoking any shell.
pub(crate) fn split_argv(input: &str) -> Option<(PathBuf, Vec<String>)> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut token_started = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            token_started = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => current.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                token_started = true;
            }
            '"' => {
                in_double = true;
                token_started = true;
            }
            '\\' => {
                escaped = true;
                token_started = true;
            }
            c if c.is_whitespace() => {
                if token_started {
                    parts.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            c => {
                current.push(c);
                token_started = true;
            }
        }
    }
    if in_single || in_double || escaped {
        return None;
    }
    if token_started {
        parts.push(current);
    }
    let mut iter = parts.into_iter();
    let program = iter.next().filter(|s| !s.is_empty())?;
    Some((PathBuf::from(program), iter.collect()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct VoiceTranscriptResponse {
    pub(crate) text: String,
    pub(crate) language: Option<String>,
    pub(crate) duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VoiceError {
    BadRequest(String),
    PayloadTooLarge(String),
    TooManyRequests(String),
    NotConfigured(String),
    EngineFailed(String),
    TimedOut(String),
}

impl IntoResponse for VoiceError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::BadRequest(msg) => (StatusCode::BAD_REQUEST, "invalid_audio", msg),
            Self::PayloadTooLarge(msg) => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", msg),
            Self::TooManyRequests(msg) => (StatusCode::TOO_MANY_REQUESTS, "voice_busy", msg),
            Self::NotConfigured(msg) => (StatusCode::SERVICE_UNAVAILABLE, "voice_not_configured", msg),
            Self::EngineFailed(msg) => (StatusCode::BAD_GATEWAY, "transcription_failed", msg),
            Self::TimedOut(msg) => (StatusCode::GATEWAY_TIMEOUT, "transcription_timeout", msg),
        };
        (status, Json(json!({ "error": message, "code": code }))).into_response()
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new().route(
        "/api/voice/transcribe",
        post(transcribe_voice_handler).layer(DefaultBodyLimit::max(VOICE_BODY_LIMIT)),
    )
}

fn global_semaphore(concurrency: usize) -> Arc<Semaphore> {
    static SEM: OnceLock<(usize, Arc<Semaphore>)> = OnceLock::new();
    let (initial, sem) = SEM.get_or_init(|| (concurrency, Arc::new(Semaphore::new(concurrency))));
    if *initial == concurrency {
        Arc::clone(sem)
    } else {
        Arc::new(Semaphore::new(concurrency))
    }
}

fn map_multipart_error(err: MultipartError) -> VoiceError {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        VoiceError::PayloadTooLarge(format!(
            "Voice recording exceeds the {} MiB size limit.",
            DEFAULT_MAX_BYTES / (1024 * 1024)
        ))
    } else {
        VoiceError::BadRequest("Could not read multipart voice upload.".into())
    }
}

async fn transcribe_voice_handler(
    State(_w): State<Workspace>,
    multipart: Multipart,
) -> Result<Json<VoiceTranscriptResponse>, VoiceError> {
    let config = VoiceConfig::from_env();
    let sem = global_semaphore(config.concurrency);
    transcribe_multipart(multipart, &config, sem).await.map(Json)
}

pub(crate) async fn transcribe_multipart(
    mut multipart: Multipart,
    config: &VoiceConfig,
    semaphore: Arc<Semaphore>,
) -> Result<VoiceTranscriptResponse, VoiceError> {
    if matches!(config.engine, VoiceEngine::Unconfigured) {
        return Err(VoiceError::NotConfigured(
            "Voice transcription is not configured on this server. Set SWARMHUB_VOICE_ENGINE or SWARMHUB_VOICE_TRANSCRIBE_CMD.".into(),
        ));
    }

    let mut audio_bytes: Option<Vec<u8>> = None;
    let mut audio_ext = "m4a".to_owned();
    let mut language: Option<String> = None;
    let mut client_duration: Option<f64> = None;

    while let Some(field) = multipart.next_field().await.map_err(map_multipart_error)? {
        let field_name = field.name().unwrap_or("").to_owned();
        match field_name.as_str() {
            "audio" | "file" => {
                if audio_bytes.is_some() {
                    return Err(VoiceError::BadRequest(
                        "Only one audio file may be uploaded per request.".into(),
                    ));
                }
                audio_ext = safe_extension(field.file_name(), field.content_type());
                let bytes = field.bytes().await.map_err(map_multipart_error)?;
                if bytes.is_empty() {
                    return Err(VoiceError::BadRequest("Audio file is empty.".into()));
                }
                if bytes.len() > config.max_bytes {
                    return Err(VoiceError::PayloadTooLarge(format!(
                        "Voice recording exceeds the {} byte size limit.",
                        config.max_bytes
                    )));
                }
                audio_bytes = Some(bytes.to_vec());
            }
            "language" => {
                let raw = field.text().await.map_err(map_multipart_error)?;
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    language = Some(sanitize_language(trimmed)?);
                }
            }
            "duration_seconds" => {
                let raw = field.text().await.map_err(map_multipart_error)?;
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let parsed: f64 = trimmed.parse().map_err(|_| {
                        VoiceError::BadRequest("duration_seconds must be a finite number.".into())
                    })?;
                    if !parsed.is_finite() || parsed < 0.0 {
                        return Err(VoiceError::BadRequest(
                            "duration_seconds must be a non-negative finite number.".into(),
                        ));
                    }
                    client_duration = Some(parsed);
                }
            }
            _ => {
                let _ = field.bytes().await.map_err(map_multipart_error)?;
            }
        }
    }

    let bytes = audio_bytes.ok_or_else(|| {
        VoiceError::BadRequest("Missing audio file (expected multipart field 'audio').".into())
    })?;

    if let Some(dur) = client_duration {
        if dur > config.effective_max_duration_secs() {
            return Err(VoiceError::BadRequest(format!(
                "Voice recording exceeds the {} second duration limit.",
                config.max_duration_secs.round() as u64
            )));
        }
    }

    let lang = language.unwrap_or_else(|| config.default_language.clone());
    transcribe_audio_bytes(&bytes, &audio_ext, &lang, client_duration, config, semaphore).await
}

pub(crate) async fn transcribe_audio_bytes(
    bytes: &[u8],
    ext: &str,
    language: &str,
    client_duration_secs: Option<f64>,
    config: &VoiceConfig,
    semaphore: Arc<Semaphore>,
) -> Result<VoiceTranscriptResponse, VoiceError> {
    if matches!(config.engine, VoiceEngine::Unconfigured) {
        return Err(VoiceError::NotConfigured(
            "Voice transcription is not configured on this server. Set SWARMHUB_VOICE_ENGINE or SWARMHUB_VOICE_TRANSCRIBE_CMD.".into(),
        ));
    }
    if bytes.is_empty() {
        return Err(VoiceError::BadRequest("Audio file is empty.".into()));
    }
    if bytes.len() > config.max_bytes {
        return Err(VoiceError::PayloadTooLarge(format!(
            "Voice recording exceeds the {} byte size limit.",
            config.max_bytes
        )));
    }
    let clean_lang = sanitize_language(language)?;

    let wait_budget = config.timeout.min(Duration::from_secs(10));
    let _permit = tokio::time::timeout(wait_budget, semaphore.acquire_owned())
        .await
        .map_err(|_| VoiceError::TooManyRequests("Voice transcription is busy. Please try again.".into()))?
        .map_err(|_| VoiceError::TooManyRequests("Voice transcription queue is closed.".into()))?;

    let deadline = Instant::now() + config.timeout;

    // Ephemeral TempDir: deleted automatically on return, error, timeout, or panic.
    let temp_dir = tempfile::Builder::new()
        .prefix("swarmhub-voice-")
        .tempdir()
        .map_err(|_| VoiceError::EngineFailed("Could not allocate temporary transcription directory.".into()))?;
    let safe_ext = if ALLOWED_EXTENSIONS.contains(&ext) { ext } else { "m4a" };
    let input_path = temp_dir.path().join(format!("input.{safe_ext}"));
    let write_path = input_path.clone();
    let write_bytes = bytes.to_vec();
    tokio::task::spawn_blocking(move || std::fs::write(&write_path, &write_bytes))
        .await
        .map_err(|_| VoiceError::EngineFailed("Could not stage temporary audio file.".into()))?
        .map_err(|_| VoiceError::EngineFailed("Could not stage temporary audio file.".into()))?;

    // Probe audio duration via ffprobe when configured/present.
    let mut probed_secs: Option<f64> = None;
    if let Some(ffprobe_bin) = config.ffprobe_bin.as_deref() {
        if let Some(secs) = probe_duration(ffprobe_bin, &input_path, deadline).await? {
            if secs > config.effective_max_duration_secs() {
                return Err(VoiceError::BadRequest(format!(
                    "Voice recording exceeds the {} second duration limit.",
                    config.max_duration_secs.round() as u64
                )));
            }
            probed_secs = Some(secs);
        }
    }
    let fallback_duration_ms = probed_secs
        .or(client_duration_secs)
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| (d * 1000.0).round() as u64)
        .unwrap_or(0);

    let mut result = match &config.engine {
        VoiceEngine::Unconfigured => Err(VoiceError::NotConfigured(
            "Voice transcription is not configured on this server.".into(),
        )),
        VoiceEngine::Whisper {
            ffmpeg_bin,
            whisper_bin,
            model_path,
        } => {
            run_whisper_engine(
                ffmpeg_bin,
                whisper_bin,
                model_path,
                &input_path,
                temp_dir.path(),
                &clean_lang,
                fallback_duration_ms,
                deadline,
            )
            .await
        }
        VoiceEngine::Command { program, args } => {
            run_command_engine(
                program,
                args,
                &input_path,
                &clean_lang,
                fallback_duration_ms,
                deadline,
            )
            .await
        }
        VoiceEngine::LocalHttp { url, token } => {
            run_local_http_engine(
                url,
                token.as_deref(),
                bytes,
                safe_ext,
                &clean_lang,
                fallback_duration_ms,
                deadline,
            )
            .await
        }
    }?;
    if result.duration_ms == 0 && fallback_duration_ms > 0 {
        result.duration_ms = fallback_duration_ms;
    }
    Ok(result)
}

fn remaining_budget(deadline: Instant) -> Result<Duration, VoiceError> {
    let now = Instant::now();
    if now >= deadline {
        Err(VoiceError::TimedOut("Voice transcription timed out.".into()))
    } else {
        Ok(deadline - now)
    }
}

async fn probe_duration(
    ffprobe_bin: &Path,
    audio_path: &Path,
    deadline: Instant,
) -> Result<Option<f64>, VoiceError> {
    let budget = remaining_budget(deadline)?.min(Duration::from_secs(10));
    let mut cmd = tokio::process::Command::new(ffprobe_bin);
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ])
    .arg(audio_path)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    let output = match tokio::time::timeout(budget, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Ok(None),
        Err(_) => return Err(VoiceError::TimedOut("Audio duration check timed out.".into())),
    };
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let parsed = text.trim().parse::<f64>().ok().filter(|d| d.is_finite() && *d >= 0.0);
    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
async fn run_whisper_engine(
    ffmpeg_bin: &Path,
    whisper_bin: &Path,
    model_path: &Path,
    input_path: &Path,
    work_dir: &Path,
    language: &str,
    duration_ms: u64,
    deadline: Instant,
) -> Result<VoiceTranscriptResponse, VoiceError> {
    if !model_path.is_file() {
        return Err(VoiceError::NotConfigured(
            "Configured Whisper model file was not found on the server.".into(),
        ));
    }

    let wav_path = work_dir.join("converted.wav");
    let budget = remaining_budget(deadline)?;
    let mut ff = tokio::process::Command::new(ffmpeg_bin);
    ff.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(input_path)
        .args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
        .arg(&wav_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let ff_status = tokio::time::timeout(budget, ff.status())
        .await
        .map_err(|_| VoiceError::TimedOut("Audio conversion timed out.".into()))?
        .map_err(|_| VoiceError::NotConfigured("ffmpeg binary could not be executed.".into()))?;
    if !ff_status.success() {
        return Err(VoiceError::BadRequest(
            "Uploaded file could not be decoded as valid audio.".into(),
        ));
    }

    let out_prefix = work_dir.join("whisper-out");
    let budget = remaining_budget(deadline)?;
    let mut wh = tokio::process::Command::new(whisper_bin);
    wh.arg("-m")
        .arg(model_path)
        .arg("-l")
        .arg(language)
        .args(["-nt", "-oj", "-of"])
        .arg(&out_prefix)
        .arg(&wav_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let output = tokio::time::timeout(budget, wh.output())
        .await
        .map_err(|_| VoiceError::TimedOut("Voice transcription timed out.".into()))?
        .map_err(|_| VoiceError::NotConfigured("whisper-cli binary could not be executed.".into()))?;
    if !output.status.success() {
        return Err(VoiceError::EngineFailed(format!(
            "Local Whisper engine failed with exit status {}.",
            output.status.code().unwrap_or(-1)
        )));
    }

    let json_path = work_dir.join("whisper-out.json");
    if let Ok(Ok(raw_json)) = tokio::task::spawn_blocking(move || std::fs::read_to_string(&json_path)).await {
        if let Some(parsed) = parse_whisper_json(&raw_json, language, duration_ms) {
            return Ok(parsed);
        }
    }

    let fallback_text = parse_whisper_stdout(&String::from_utf8_lossy(&output.stdout));
    let detected = if language == "auto" {
        None
    } else {
        Some(language.to_owned())
    };
    Ok(VoiceTranscriptResponse {
        text: fallback_text,
        language: detected,
        duration_ms,
    })
}

async fn run_command_engine(
    program: &Path,
    args: &[String],
    audio_path: &Path,
    language: &str,
    duration_ms: u64,
    deadline: Instant,
) -> Result<VoiceTranscriptResponse, VoiceError> {
    let budget = remaining_budget(deadline)?;
    let mut proc = tokio::process::Command::new(program);
    proc.args(args)
        .arg(audio_path)
        .env("SWARMHUB_VOICE_LANG", language)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let output = tokio::time::timeout(budget, proc.output())
        .await
        .map_err(|_| VoiceError::TimedOut("Voice transcription timed out.".into()))?
        .map_err(|_| {
            VoiceError::NotConfigured("Configured local transcription command could not be started.".into())
        })?;

    if !output.status.success() {
        return Err(VoiceError::EngineFailed(format!(
            "Local transcription engine failed with exit status {}.",
            output.status.code().unwrap_or(-1)
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_command_output(&stdout, language, duration_ms))
}

async fn run_local_http_engine(
    url_str: &str,
    token: Option<&str>,
    bytes: &[u8],
    ext: &str,
    language: &str,
    duration_ms: u64,
    deadline: Instant,
) -> Result<VoiceTranscriptResponse, VoiceError> {
    let parsed = reqwest::Url::parse(url_str)
        .map_err(|_| VoiceError::NotConfigured("SWARMHUB_VOICE_LOCAL_URL is not a valid URL.".into()))?;
    if !is_allowed_local_url(&parsed) {
        return Err(VoiceError::NotConfigured(
            "SWARMHUB_VOICE_LOCAL_URL must target localhost, a Tailscale host (*.ts.net / 100.64.0.0/10), or a private LAN IP.".into(),
        ));
    }

    let budget = remaining_budget(deadline)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(budget)
        .build()
        .map_err(|_| VoiceError::EngineFailed("Could not initialize local HTTP client.".into()))?;

    let mut req = client
        .post(parsed)
        .header("Content-Type", content_type_for_ext(ext))
        .header("X-Voice-Language", language)
        .header("X-Voice-Ext", ext)
        .body(bytes.to_vec());
    if let Some(tok) = token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }

    let resp = tokio::time::timeout(budget, req.send())
        .await
        .map_err(|_| VoiceError::TimedOut("Local transcription worker timed out.".into()))?
        .map_err(|err| {
            if err.is_timeout() {
                VoiceError::TimedOut("Local transcription worker timed out.".into())
            } else {
                VoiceError::EngineFailed("Could not reach local transcription worker.".into())
            }
        })?;

    let status = resp.status();
    if !status.is_success() {
        return Err(if status == StatusCode::GATEWAY_TIMEOUT {
            VoiceError::TimedOut("Local transcription worker timed out.".into())
        } else if status == StatusCode::PAYLOAD_TOO_LARGE {
            VoiceError::PayloadTooLarge("Voice recording rejected as too large by transcription worker.".into())
        } else if status == StatusCode::TOO_MANY_REQUESTS {
            VoiceError::TooManyRequests("Local transcription worker is busy. Please try again.".into())
        } else if status == StatusCode::BAD_REQUEST {
            VoiceError::BadRequest("Local transcription worker could not read the audio.".into())
        } else {
            VoiceError::EngineFailed(format!(
                "Local transcription worker returned HTTP {}.",
                status.as_u16()
            ))
        });
    }

    let body = tokio::time::timeout(remaining_budget(deadline)?, resp.text())
        .await
        .map_err(|_| VoiceError::TimedOut("Reading transcription response timed out.".into()))?
        .map_err(|_| VoiceError::EngineFailed("Could not read transcription worker response.".into()))?;

    #[derive(Deserialize)]
    struct RemoteResp {
        text: String,
        #[serde(default)]
        language: Option<String>,
        #[serde(default)]
        duration_ms: Option<u64>,
    }
    let parsed_resp: RemoteResp = serde_json::from_str(body.trim())
        .map_err(|_| VoiceError::EngineFailed("Local transcription worker returned invalid JSON.".into()))?;
    Ok(VoiceTranscriptResponse {
        text: clean_transcript_text(&parsed_resp.text),
        language: parsed_resp
            .language
            .as_deref()
            .and_then(|l| sanitize_language(l).ok())
            .filter(|l| l != "auto"),
        duration_ms: parsed_resp.duration_ms.unwrap_or(duration_ms),
    })
}

/// Ensures local-http mode can ONLY talk to loopback, Tailscale, or private LAN hosts — never paid cloud APIs.
pub(crate) fn is_allowed_local_url(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".ts.net") || lower.ends_with(".local") {
        return true;
    }
    let ip_str = lower.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = ip_str.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                let [a, b, _, _] = v4.octets();
                v4.is_loopback()
                    || v4.is_private()
                    || (a == 100 && (64..=127).contains(&b))
            }
            IpAddr::V6(v6) => {
                v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
            }
        };
    }
    false
}

fn content_type_for_ext(ext: &str) -> &'static str {
    match ext {
        "m4a" | "mp4" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "webm" => "audio/webm",
        "aac" => "audio/aac",
        _ => "application/octet-stream",
    }
}

pub(crate) fn sanitize_language(input: &str) -> Result<String, VoiceError> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.len() > 16 || trimmed.starts_with('-') {
        return Err(VoiceError::BadRequest("Invalid language code.".into()));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(VoiceError::BadRequest("Invalid language code.".into()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn safe_extension(file_name: Option<&str>, content_type: Option<&str>) -> String {
    if let Some(name) = file_name {
        if let Some(ext) = Path::new(name).extension().and_then(|s| s.to_str()) {
            let lower = ext.to_ascii_lowercase();
            if ALLOWED_EXTENSIONS.contains(&lower.as_str()) {
                return lower;
            }
        }
    }
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("wav") {
            return "wav".into();
        }
        if lower.contains("ogg") || lower.contains("opus") {
            return "ogg".into();
        }
        if lower.contains("mpeg") || lower.contains("mp3") {
            return "mp3".into();
        }
        if lower.contains("flac") {
            return "flac".into();
        }
        if lower.contains("webm") {
            return "webm".into();
        }
    }
    "m4a".into()
}

pub(crate) fn parse_whisper_json(
    raw: &str,
    requested_lang: &str,
    duration_ms: u64,
) -> Option<VoiceTranscriptResponse> {
    #[derive(Deserialize)]
    struct WhisperJson {
        result: Option<WhisperResult>,
        #[serde(default)]
        transcription: Vec<WhisperSeg>,
    }
    #[derive(Deserialize)]
    struct WhisperResult {
        language: Option<String>,
    }
    #[derive(Deserialize)]
    struct WhisperSeg {
        #[serde(default)]
        text: String,
    }

    let parsed: WhisperJson = serde_json::from_str(raw).ok()?;
    let joined = parsed
        .transcription
        .into_iter()
        .map(|s| s.text)
        .collect::<Vec<_>>()
        .join("\n");
    let text = parse_whisper_stdout(&joined);
    let language = parsed
        .result
        .and_then(|r| r.language)
        .and_then(|l| sanitize_language(&l).ok())
        .filter(|l| l != "auto")
        .or_else(|| {
            if requested_lang == "auto" {
                None
            } else {
                Some(requested_lang.to_owned())
            }
        });
    Some(VoiceTranscriptResponse {
        text,
        language,
        duration_ms,
    })
}

pub(crate) fn parse_command_output(
    stdout: &str,
    requested_lang: &str,
    fallback_duration_ms: u64,
) -> VoiceTranscriptResponse {
    let trimmed = stdout.trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(obj) = val.as_object() {
            if let Some(raw_text) = obj.get("text").and_then(|v| v.as_str()) {
                let lang = obj
                    .get("language")
                    .and_then(|v| v.as_str())
                    .and_then(|l| sanitize_language(l).ok())
                    .filter(|l| l != "auto")
                    .or_else(|| {
                        if requested_lang == "auto" {
                            None
                        } else {
                            Some(requested_lang.to_owned())
                        }
                    });
                let duration_ms = obj
                    .get("duration_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(fallback_duration_ms);
                return VoiceTranscriptResponse {
                    text: clean_transcript_text(raw_text),
                    language: lang,
                    duration_ms,
                };
            }
        }
    }
    let text = parse_whisper_stdout(trimmed);
    let language = if requested_lang == "auto" {
        None
    } else {
        Some(requested_lang.to_owned())
    };
    VoiceTranscriptResponse {
        text,
        language,
        duration_ms: fallback_duration_ms,
    }
}

/// Strips whisper.cpp chatter, leading timestamps, and whole-line non-speech markers
/// (`[BLANK_AUDIO]`, `(music)`, `[Silence]`, etc.), matching `wa-transcribe.js`.
pub(crate) fn parse_whisper_stdout(stdout: &str) -> String {
    let mut parts = Vec::new();
    for raw in stdout.lines() {
        let mut line = raw.trim();
        if line.is_empty() || is_whisper_chatter(line) {
            continue;
        }
        line = strip_timestamp_prefix(line).trim();
        if line.is_empty() || is_non_speech_marker(line) {
            continue;
        }
        parts.push(line);
    }
    clean_transcript_text(&parts.join(" "))
}

fn clean_transcript_text(input: &str) -> String {
    let mut parts = Vec::new();
    for raw in input.lines() {
        let line = raw.trim();
        if line.is_empty() || is_non_speech_marker(line) {
            continue;
        }
        parts.push(line);
    }
    parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_whisper_chatter(line: &str) -> bool {
    line.starts_with("whisper_")
        || line.starts_with("ggml_")
        || line.starts_with("main: ")
        || line.starts_with("system_info: ")
        || line.starts_with("output_")
}

fn strip_timestamp_prefix(line: &str) -> &str {
    if !line.starts_with('[') {
        return line;
    }
    if let Some(close) = line.find(']') {
        let inside = &line[1..close];
        if inside.contains("-->") {
            return &line[close + 1..];
        }
    }
    line
}

fn is_non_speech_marker(line: &str) -> bool {
    (line.starts_with('[') && line.ends_with(']') && !line[1..line.len() - 1].contains(']'))
        || (line.starts_with('(') && line.ends_with(')') && !line[1..line.len() - 1].contains(')'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use std::os::unix::fs::PermissionsExt;

    fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write script");
        let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    fn make_silence_wav(duration_secs: f64) -> Vec<u8> {
        let sample_rate: u32 = 16_000;
        let num_samples = (sample_rate as f64 * duration_secs).round() as u32;
        let data_bytes = num_samples * 2;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        out.resize(44 + data_bytes as usize, 0);
        out
    }

    fn build_multipart_body(boundary: &str, parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, filename, data) in parts {
            out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            if let Some(fname) = filename {
                out.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{name}\"; filename=\"{fname}\"\r\n\
                         Content-Type: audio/mp4\r\n\r\n"
                    )
                    .as_bytes(),
                );
            } else {
                out.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                );
            }
            out.extend_from_slice(data);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        out
    }

    async fn spawn_voice_server(config: VoiceConfig) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let cfg = Arc::new(config);
        let sem = Arc::new(Semaphore::new(cfg.concurrency));
        let app = Router::new().route(
            "/api/voice/transcribe",
            post(move |multipart: Multipart| {
                let cfg = Arc::clone(&cfg);
                let sem = Arc::clone(&sem);
                async move { transcribe_multipart(multipart, &cfg, sem).await.map(Json) }
            })
            .layer(DefaultBodyLimit::max(VOICE_BODY_LIMIT)),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn unconfigured_engine_returns_clear_503_with_voice_not_configured_code() {
        let (addr, server) = spawn_voice_server(VoiceConfig {
            engine: VoiceEngine::Unconfigured,
            ffprobe_bin: None,
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            timeout: Duration::from_secs(10),
            concurrency: 2,
        })
        .await;
        let boundary = "TESTBOUNDARY";
        let body = build_multipart_body(boundary, &[("audio", Some("clip.m4a"), b"abc")]);
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/voice/transcribe"))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body_text = resp.text().await.unwrap();
        let json: serde_json::Value = serde_json::from_str(&body_text).unwrap();
        assert_eq!(json["code"], "voice_not_configured");
        assert!(json["error"].as_str().unwrap().contains("not configured"));
        server.abort();
    }

    #[tokio::test]
    async fn command_engine_transcribes_returns_contract_json_and_deletes_temp_audio() {
        let dir = tempfile::tempdir().unwrap();
        let record_path = dir.path().join("seen_audio_path.txt");
        let script = write_executable_script(
            dir.path(),
            "fake_asr.sh",
            &format!(
                "#!/bin/sh\nprintf '%s' \"$1\" > \"{}\"\nprintf '{{\"text\":\"Cześć, sprawdź raport.\",\"language\":\"pl\"}}'\n",
                record_path.display()
            ),
        );
        let fake_ffprobe = write_executable_script(
            dir.path(),
            "fake_ffprobe.sh",
            "#!/bin/sh\nprintf '3.250\\n'\n",
        );
        let (addr, server) = spawn_voice_server(VoiceConfig {
            engine: VoiceEngine::Command {
                program: script,
                args: vec![],
            },
            ffprobe_bin: Some(fake_ffprobe),
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            timeout: Duration::from_secs(10),
            concurrency: 2,
        })
        .await;
        let boundary = "TESTBOUNDARY";
        let body = build_multipart_body(boundary, &[("audio", Some("voice.m4a"), b"fake-audio-data")]);
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/voice/transcribe"))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body_text = resp.text().await.unwrap();
        let parsed: VoiceTranscriptResponse = serde_json::from_str(&body_text).unwrap();
        assert_eq!(parsed.text, "Cześć, sprawdź raport.");
        assert_eq!(parsed.language.as_deref(), Some("pl"));
        assert_eq!(parsed.duration_ms, 3250);

        let staged_path = PathBuf::from(std::fs::read_to_string(&record_path).unwrap());
        assert!(!staged_path.exists(), "staged audio must be deleted after transcription");
        assert!(
            !staged_path.parent().unwrap().exists(),
            "ephemeral temp dir must be deleted after transcription"
        );
        server.abort();
    }

    #[tokio::test]
    async fn deletes_temp_audio_even_when_engine_fails() {
        let dir = tempfile::tempdir().unwrap();
        let record_path = dir.path().join("seen_fail_path.txt");
        let script = write_executable_script(
            dir.path(),
            "fail_asr.sh",
            &format!(
                "#!/bin/sh\nprintf '%s' \"$1\" > \"{}\"\nexit 2\n",
                record_path.display()
            ),
        );
        let config = VoiceConfig {
            engine: VoiceEngine::Command {
                program: script,
                args: vec![],
            },
            ffprobe_bin: None,
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            timeout: Duration::from_secs(10),
            concurrency: 2,
        };
        let err = transcribe_audio_bytes(
            b"audio-bytes",
            "m4a",
            "auto",
            None,
            &config,
            Arc::new(Semaphore::new(2)),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, VoiceError::EngineFailed(_)));
        let staged_path = PathBuf::from(std::fs::read_to_string(&record_path).unwrap());
        assert!(!staged_path.exists());
    }

    #[tokio::test]
    async fn enforces_size_limit_duration_limit_single_file_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let fast_script = write_executable_script(
            dir.path(),
            "ok_asr.sh",
            "#!/bin/sh\nprintf '{\"text\":\"ok\",\"language\":\"en\"}'\n",
        );
        let slow_script = write_executable_script(
            dir.path(),
            "slow_asr.sh",
            "#!/bin/sh\nsleep 5\nprintf '{\"text\":\"late\",\"language\":\"en\"}'\n",
        );
        let fake_ffprobe = write_executable_script(
            dir.path(),
            "fake_ffprobe.sh",
            "#!/bin/sh\nprintf '420.5\\n'\n",
        );

        // 1. Size limit
        let small_cap = VoiceConfig {
            engine: VoiceEngine::Command {
                program: fast_script.clone(),
                args: vec![],
            },
            ffprobe_bin: None,
            default_language: "auto".into(),
            max_bytes: 16,
            max_duration_secs: 60.0,
            timeout: Duration::from_secs(5),
            concurrency: 2,
        };
        let err = transcribe_audio_bytes(
            &[0u8; 32],
            "m4a",
            "auto",
            None,
            &small_cap,
            Arc::new(Semaphore::new(2)),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, VoiceError::PayloadTooLarge(_)));

        // 2. Duration limit via ffprobe
        let probe_cap = VoiceConfig {
            engine: VoiceEngine::Command {
                program: fast_script.clone(),
                args: vec![],
            },
            ffprobe_bin: Some(fake_ffprobe),
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: 300.0,
            timeout: Duration::from_secs(5),
            concurrency: 2,
        };
        let wav = make_silence_wav(0.1);
        let err = transcribe_audio_bytes(
            &wav,
            "wav",
            "auto",
            None,
            &probe_cap,
            Arc::new(Semaphore::new(2)),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, VoiceError::BadRequest(msg) if msg.contains("duration limit")));

        // 3. Multiple audio files rejected
        let (addr, server) = spawn_voice_server(VoiceConfig {
            engine: VoiceEngine::Command {
                program: fast_script,
                args: vec![],
            },
            ffprobe_bin: None,
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: 60.0,
            timeout: Duration::from_secs(5),
            concurrency: 2,
        })
        .await;
        let boundary = "MULTI";
        let body = build_multipart_body(
            boundary,
            &[
                ("audio", Some("one.m4a"), b"111"),
                ("audio", Some("two.m4a"), b"222"),
            ],
        );
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/voice/transcribe"))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        server.abort();

        // 4. Timeout limit enforced promptly
        let timeout_cfg = VoiceConfig {
            engine: VoiceEngine::Command {
                program: slow_script,
                args: vec![],
            },
            ffprobe_bin: None,
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: 60.0,
            timeout: Duration::from_millis(200),
            concurrency: 2,
        };
        let err = transcribe_audio_bytes(
            b"audio",
            "m4a",
            "auto",
            None,
            &timeout_cfg,
            Arc::new(Semaphore::new(2)),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, VoiceError::TimedOut(_)));
    }

    #[tokio::test]
    async fn runs_command_without_shell_so_metacharacters_are_literal() {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("pwned");
        let script = write_executable_script(
            dir.path(),
            "echo_args.sh",
            "#!/bin/sh\nprintf '{\"text\":\"%s\",\"language\":\"en\"}' \"$1\"\n",
        );
        let injection_arg = format!("; touch {}", sentinel.display());
        let config = VoiceConfig {
            engine: VoiceEngine::Command {
                program: script,
                args: vec![injection_arg.clone()],
            },
            ffprobe_bin: None,
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: 60.0,
            timeout: Duration::from_secs(5),
            concurrency: 2,
        };
        let res = transcribe_audio_bytes(
            b"audio",
            "m4a",
            "auto",
            Some(1.5),
            &config,
            Arc::new(Semaphore::new(2)),
        )
        .await
        .unwrap();
        assert_eq!(res.text, injection_arg);
        assert_eq!(res.duration_ms, 1500);
        assert!(!sentinel.exists(), "shell metacharacter must never be executed");
    }

    #[test]
    fn parses_whisper_json_and_strips_non_speech_markers() {
        let json = r#"{
            "result": {"language": "pl"},
            "transcription": [
                {"text": " [BLANK_AUDIO] "},
                {"text": " Cześć, sprawdź proszę raport. "},
                {"text": "(muzyka)"},
                {"text": " Dzięki! "}
            ]
        }"#;
        let parsed = parse_whisper_json(json, "auto", 2400).unwrap();
        assert_eq!(parsed.language.as_deref(), Some("pl"));
        assert_eq!(parsed.text, "Cześć, sprawdź proszę raport. Dzięki!");
        assert_eq!(parsed.duration_ms, 2400);

        let stdout = "whisper_init: loaded\n[00:00:00.000 --> 00:00:02.000] [BLANK_AUDIO]\n[00:00:02.000 --> 00:00:05.000] Hello world\n";
        assert_eq!(parse_whisper_stdout(stdout), "Hello world");
    }

    #[test]
    fn local_http_url_allows_only_loopback_lan_and_tailscale() {
        for ok in [
            "http://127.0.0.1:8791/transcribe",
            "http://localhost:8791/transcribe",
            "http://worker.example-tailnet.ts.net:8791/transcribe",
            "http://100.64.0.10:8791/transcribe",
            "http://192.168.1.50:8791/transcribe",
            "http://10.0.0.5:8791/transcribe",
            "http://mini-m4.local:8791/transcribe",
        ] {
            let u = reqwest::Url::parse(ok).unwrap();
            assert!(is_allowed_local_url(&u), "expected allowed: {ok}");
        }
        for bad in [
            "https://api.openai.com/v1/audio/transcriptions",
            "https://api.deepgram.com/v1/listen",
            "http://8.8.8.8:8791/transcribe",
            "file:///etc/passwd",
        ] {
            let u = reqwest::Url::parse(bad).unwrap();
            assert!(!is_allowed_local_url(&u), "expected rejected: {bad}");
        }
    }

    #[test]
    fn split_argv_handles_quotes_and_rejects_unterminated() {
        let (prog, args) = split_argv("/usr/local/bin/asr --model \"my model.bin\" --lang 'pl'").unwrap();
        assert_eq!(prog, PathBuf::from("/usr/local/bin/asr"));
        assert_eq!(args, vec!["--model", "my model.bin", "--lang", "pl"]);
        assert!(split_argv("   ").is_none());
        assert!(split_argv("asr --model \"unterminated").is_none());
    }

    #[tokio::test]
    async fn duration_tolerance_allows_small_overrun_past_300s_and_rejects_beyond_tolerance() {
        let dir = tempfile::tempdir().unwrap();
        let fast_script = write_executable_script(
            dir.path(),
            "ok_asr.sh",
            "#!/bin/sh\nprintf '{\"text\":\"within tolerance\",\"language\":\"en\"}'\n",
        );
        let probe_300_3 = write_executable_script(
            dir.path(),
            "probe_300_3.sh",
            "#!/bin/sh\nprintf '300.30\\n'\n",
        );
        let probe_309_5 = write_executable_script(
            dir.path(),
            "probe_309_5.sh",
            "#!/bin/sh\nprintf '309.50\\n'\n",
        );
        let probe_310_5 = write_executable_script(
            dir.path(),
            "probe_310_5.sh",
            "#!/bin/sh\nprintf '310.50\\n'\n",
        );

        // 1. Multipart client_duration_seconds slightly above 300 s (e.g. 250 ms tick overshoot) is accepted.
        let (addr, server) = spawn_voice_server(VoiceConfig {
            engine: VoiceEngine::Command {
                program: fast_script.clone(),
                args: vec![],
            },
            ffprobe_bin: Some(probe_300_3),
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            timeout: Duration::from_secs(5),
            concurrency: 2,
        })
        .await;
        let boundary = "TOLBOUND";
        let ok_body = build_multipart_body(
            boundary,
            &[
                ("duration_seconds", None, b"300.25"),
                ("audio", Some("voice.m4a"), b"fake-audio"),
            ],
        );
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/voice/transcribe"))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(ok_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let parsed: VoiceTranscriptResponse = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        assert_eq!(parsed.text, "within tolerance");

        // Client duration above 300 + 10 s tolerance is rejected with invalid_audio.
        let bad_body = build_multipart_body(
            boundary,
            &[
                ("duration_seconds", None, b"310.50"),
                ("audio", Some("voice.m4a"), b"fake-audio"),
            ],
        );
        let bad_resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/voice/transcribe"))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(bad_body)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
        let bad_json: serde_json::Value = serde_json::from_slice(&bad_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(bad_json["code"], "invalid_audio");
        server.abort();

        // 2. ffprobe at 309.5 s is accepted; ffprobe at 310.5 s is rejected.
        let ok_probe_cfg = VoiceConfig {
            engine: VoiceEngine::Command {
                program: fast_script.clone(),
                args: vec![],
            },
            ffprobe_bin: Some(probe_309_5),
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            timeout: Duration::from_secs(5),
            concurrency: 2,
        };
        let res = transcribe_audio_bytes(
            b"audio",
            "m4a",
            "auto",
            Some(300.25),
            &ok_probe_cfg,
            Arc::new(Semaphore::new(2)),
        )
        .await
        .unwrap();
        assert_eq!(res.text, "within tolerance");

        let over_probe_cfg = VoiceConfig {
            engine: VoiceEngine::Command {
                program: fast_script,
                args: vec![],
            },
            ffprobe_bin: Some(probe_310_5),
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            timeout: Duration::from_secs(5),
            concurrency: 2,
        };
        let err = transcribe_audio_bytes(
            b"audio",
            "m4a",
            "auto",
            Some(300.0),
            &over_probe_cfg,
            Arc::new(Semaphore::new(2)),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, VoiceError::BadRequest(msg) if msg.contains("duration limit")));
    }

    #[tokio::test]
    async fn local_http_engine_sends_token_and_maps_worker_error_statuses() {
        use axum::http::HeaderMap;

        let worker_app = Router::new().route(
            "/transcribe",
            post(|headers: HeaderMap, body: axum::body::Bytes| async move {
                let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
                if auth != "Bearer test-worker-secret" {
                    return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
                }
                match body.as_ref() {
                    b"busy" => (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "busy"}))).into_response(),
                    b"bad" => (StatusCode::BAD_REQUEST, Json(json!({"error": "bad audio"}))).into_response(),
                    b"big" => (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": "too large"}))).into_response(),
                    b"slow" => (StatusCode::GATEWAY_TIMEOUT, Json(json!({"error": "timed out"}))).into_response(),
                    _ => (StatusCode::OK, Json(json!({"text": "Hej z workera", "language": "pl", "duration_ms": 1400}))).into_response(),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let worker_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, worker_app).await;
        });

        let cfg = VoiceConfig {
            engine: VoiceEngine::LocalHttp {
                url: format!("http://{addr}/transcribe"),
                token: Some("test-worker-secret".into()),
            },
            ffprobe_bin: None,
            default_language: "auto".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            timeout: Duration::from_secs(5),
            concurrency: 2,
        };

        let ok = transcribe_audio_bytes(b"good", "m4a", "auto", Some(1.4), &cfg, Arc::new(Semaphore::new(2)))
            .await
            .unwrap();
        assert_eq!(ok.text, "Hej z workera");
        assert_eq!(ok.language.as_deref(), Some("pl"));
        assert_eq!(ok.duration_ms, 1400);

        let err_busy = transcribe_audio_bytes(b"busy", "m4a", "auto", None, &cfg, Arc::new(Semaphore::new(2))).await.unwrap_err();
        assert!(matches!(err_busy, VoiceError::TooManyRequests(_)));

        let err_bad = transcribe_audio_bytes(b"bad", "m4a", "auto", None, &cfg, Arc::new(Semaphore::new(2))).await.unwrap_err();
        assert!(matches!(err_bad, VoiceError::BadRequest(_)));

        let err_big = transcribe_audio_bytes(b"big", "m4a", "auto", None, &cfg, Arc::new(Semaphore::new(2))).await.unwrap_err();
        assert!(matches!(err_big, VoiceError::PayloadTooLarge(_)));

        let err_slow = transcribe_audio_bytes(b"slow", "m4a", "auto", None, &cfg, Arc::new(Semaphore::new(2))).await.unwrap_err();
        assert!(matches!(err_slow, VoiceError::TimedOut(_)));

        worker_handle.abort();
    }
}
