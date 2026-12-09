//! deAPI WhisperLargeV3Ct2 transcription & pricing client.
//!
//! Matches the contract from `fw920-mac/Sources/BrainacCore/DeAPI.swift`:
//! - Price quote: `POST https://api.deapi.ai/api/v2/audio/transcriptions/price`
//! - Transcribe:  `POST https://oai.deapi.ai/v1/audio/transcriptions` (multipart, <= 20 MB)
//!
//! Security & billing invariants:
//! - API key is loaded ONLY from SwarmHub Vault or `DEAPI_API_KEY` env var; never hardcoded or logged.
//! - HTTP client disables redirects so the bearer token is never forwarded across origins.
//! - Billable transcription POSTs are NEVER retried automatically.
//! - Error messages never echo API keys, signed URLs, or private transcripts.

use crate::{history::History, vault::Vault};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub(crate) const UPLOAD_LIMIT: usize = 20_000_000;
pub(crate) const DEFAULT_MODEL: &str = "WhisperLargeV3Ct2";
pub(crate) const DEFAULT_API_BASE: &str = "https://api.deapi.ai";
pub(crate) const DEFAULT_OAI_BASE: &str = "https://oai.deapi.ai";

pub(crate) const HOURLY_RATE_DIARIZED_USD: f64 = 0.078;
pub(crate) const HOURLY_RATE_PLAIN_USD: f64 = 0.052;
pub(crate) const JOB_OVERHEAD_USD: f64 = 0.005;

const VAULT_KEY_CANDIDATES: &[&str] = &["DEAPI_API_KEY", "deapi_api_key", "deapi"];

/// Local deterministic price estimate matching the spec:
/// ~$0.078/h + $0.005/job with diarization, ~$0.052/h + $0.005/job without.
pub(crate) fn estimate_usd(duration_seconds: f64, diarize: bool) -> f64 {
    let clamped = if duration_seconds.is_finite() && duration_seconds > 0.0 {
        duration_seconds
    } else {
        0.0
    };
    let rate = if diarize {
        HOURLY_RATE_DIARIZED_USD
    } else {
        HOURLY_RATE_PLAIN_USD
    };
    let raw = (clamped / 3600.0) * rate + if clamped > 0.0 { JOB_OVERHEAD_USD } else { 0.0 };
    (raw * 10_000.0).round() / 10_000.0
}

/// Loads the deAPI bearer key from SwarmHub Vault first, then `DEAPI_API_KEY` env var.
pub(crate) fn resolve_api_key(vault: Option<&Vault>, history: &History) -> Option<String> {
    if let Some(vault) = vault {
        for candidate in VAULT_KEY_CANDIDATES {
            if let Ok(Some(secret)) = vault.lookup(history, candidate) {
                if let Some(clean) = sanitize_key(&secret) {
                    return Some(clean);
                }
            }
        }
    }
    if let Ok(env_val) = std::env::var("DEAPI_API_KEY") {
        if let Some(clean) = sanitize_key(&env_val) {
            return Some(clean);
        }
    }
    None
}

fn sanitize_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    Some(trimmed.to_owned())
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct DeApiSegment {
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) speaker: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeApiChunkResult {
    pub(crate) text: String,
    pub(crate) segments: Vec<DeApiSegment>,
    pub(crate) request_id: Option<String>,
    pub(crate) model: String,
}

#[derive(Debug, Clone)]
pub(crate) struct DeApiClient {
    key: String,
    api_base: String,
    oai_base: String,
    http: reqwest::Client,
}

impl DeApiClient {
    pub(crate) fn new(
        key: String,
        api_base: Option<String>,
        oai_base: Option<String>,
    ) -> Result<Self, String> {
        let clean = sanitize_key(&key)
            .ok_or_else(|| "deAPI key is missing or contains invalid characters.".to_owned())?;
        // Never follow redirects so the Authorization bearer header cannot leak.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(1200))
            .build()
            .map_err(|_| "Failed to initialize HTTP client for deAPI.".to_owned())?;
        Ok(Self {
            key: clean,
            api_base: api_base
                .unwrap_or_else(|| DEFAULT_API_BASE.to_owned())
                .trim_end_matches('/')
                .to_owned(),
            oai_base: oai_base
                .unwrap_or_else(|| DEFAULT_OAI_BASE.to_owned())
                .trim_end_matches('/')
                .to_owned(),
            http,
        })
    }

    pub(crate) async fn quote(
        &self,
        duration_seconds: f64,
        diarize: bool,
    ) -> Result<f64, String> {
        let clamped = if duration_seconds.is_finite() && duration_seconds > 0.0 {
            duration_seconds.ceil()
        } else {
            1.0
        };
        let payload = serde_json::json!({
            "model": DEFAULT_MODEL,
            "duration_seconds": clamped,
            "diarize": diarize,
            "include_ts": true,
            "ts_level": "segment",
            "include_metadata": false,
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|_| "Failed to encode deAPI quote request.".to_owned())?;
        let url = format!("{}/api/v2/audio/transcriptions/price", self.api_base);
        let resp = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.key))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| "Could not reach deAPI pricing endpoint.".to_owned())?;
        let (bytes, _) = checked_response(resp).await?;
        let root: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| "deAPI returned invalid pricing JSON.".to_owned())?;
        let price = root
            .get("data")
            .and_then(|d| d.get("price"))
            .and_then(|p| p.as_f64())
            .filter(|p| p.is_finite() && *p >= 0.0)
            .ok_or_else(|| "deAPI did not return a valid price quote.".to_owned())?;
        Ok(price)
    }

    /// Uploads one audio chunk (1..=20 MB) to deAPI. Never retries automatically (billable).
    pub(crate) async fn transcribe_chunk(
        &self,
        audio: &[u8],
        filename: &str,
        content_type: &str,
        language: Option<&str>,
        diarize: bool,
    ) -> Result<DeApiChunkResult, String> {
        if audio.is_empty() || audio.len() > UPLOAD_LIMIT {
            return Err("Uploaded audio chunk must be between 1 byte and 20 MB for deAPI.".into());
        }
        let boundary = format!("SwarmHubDeAPI-{}", crate::history::now());
        let body = build_multipart(
            &boundary,
            DEFAULT_MODEL,
            diarize,
            language,
            filename,
            content_type,
            audio,
        );
        let url = format!("{}/v1/audio/transcriptions", self.oai_base);
        let resp = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.key))
            .header("Accept", "application/json")
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .map_err(|_| {
                "Could not reach deAPI transcription endpoint; request was not retried.".to_owned()
            })?;
        let (bytes, request_id) = checked_response(resp).await?;
        parse_transcription_response(&bytes, request_id)
    }
}

pub(crate) fn build_multipart(
    boundary: &str,
    model: &str,
    diarize: bool,
    language: Option<&str>,
    filename: &str,
    content_type: &str,
    audio: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(audio.len() + 512);
    let response_format = if diarize {
        "diarized_json"
    } else {
        "verbose_json"
    };
    let mut fields: Vec<(&str, &str)> = vec![
        ("model", model),
        ("response_format", response_format),
    ];
    if diarize {
        fields.push(("timestamp_granularities[]", "segment"));
    }
    if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
        fields.push(("language", lang));
    }
    for (name, value) in fields {
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    let safe_name: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    let safe_name = if safe_name.is_empty() {
        "recording.m4a".to_owned()
    } else {
        safe_name
    };
    let safe_ct: String = content_type
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n'))
        .collect();
    let safe_ct = if safe_ct.is_empty() {
        "audio/mp4".to_owned()
    } else {
        safe_ct
    };
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: {safe_ct}\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(audio);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

async fn checked_response(
    resp: reqwest::Response,
) -> Result<(Vec<u8>, Option<String>), String> {
    let status = resp.status().as_u16();
    let request_id = resp
        .headers()
        .get("X-DeAPI-Request-Id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_owned());
    let bytes = resp
        .bytes()
        .await
        .map_err(|_| "Failed to read deAPI HTTP response body.".to_owned())?
        .to_vec();
    if !(200..300).contains(&status) {
        // Never echo upstream body (could contain echoed keys or private transcript data).
        let msg = match status {
            401 => "Invalid or expired deAPI key.",
            402 => "Insufficient deAPI account balance.",
            403 => "deAPI account lacks permission for this operation.",
            413 => "Audio chunk exceeds the 20 MB deAPI upload limit.",
            429 => "deAPI rate limit reached; recording was not automatically retried.",
            400 | 422 => "deAPI rejected the audio file or transcription parameters.",
            _ => "deAPI request failed; recording was not automatically retried.",
        };
        let suffix = request_id
            .as_deref()
            .map(|id| format!(" Request ID: {id}."))
            .unwrap_or_default();
        return Err(format!("{msg} (HTTP {status}){suffix}"));
    }
    Ok((bytes, request_id))
}

#[derive(Deserialize)]
struct RawDeApiResponse {
    text: String,
    #[serde(default)]
    segments: Vec<DeApiSegment>,
}

pub(crate) fn parse_transcription_response(
    bytes: &[u8],
    request_id: Option<String>,
) -> Result<DeApiChunkResult, String> {
    let parsed: RawDeApiResponse = serde_json::from_slice(bytes)
        .map_err(|_| "deAPI returned an unrecognized transcription response format.".to_owned())?;
    for seg in &parsed.segments {
        if !seg.start.is_finite() || !seg.end.is_finite() || seg.start < 0.0 || seg.end < seg.start {
            return Err("deAPI response contained invalid segment timestamps.".into());
        }
    }
    Ok(DeApiChunkResult {
        text: parsed.text,
        segments: parsed.segments,
        request_id,
        model: DEFAULT_MODEL.to_owned(),
    })
}
