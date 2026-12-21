//! Streaming media delivery for published workspace artifacts and bot-linked files.
//!
//! Supports RFC 9110 byte ranges (`Accept-Ranges: bytes`, `206 Partial Content`, `416 Range Not Satisfiable`),
//! conditional `ETag` / `If-None-Match` (`304 Not Modified`), explicit `Cache-Control`, `HEAD` probes without
//! reading full blobs, chunked streaming without buffering entire multi-megabyte files in RAM, and cached
//! downscaled images and JPEG video posters for fast inline chat previews.

use crate::{
    ApiError, file_preview,
    history::{History, StoreError},
    history_http,
};
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs::{DirBuilder, File, Metadata},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::mpsc;

/// Chunk size for streaming SQLite blobs and disk files without holding multi-MB buffers in RAM.
pub(crate) const STREAM_CHUNK: usize = 512 * 1024;
const DEFAULT_THUMB_MAX_DIM: u32 = 840;
const MIN_THUMB_MAX_DIM: u32 = 64;
const MAX_THUMB_MAX_DIM: u32 = 2048;
const MAX_CACHED_THUMBS: usize = 256;
const MAX_VIDEO_POSTER_SOURCE_BYTES: usize = 256 * 1024 * 1024;

const IMMUTABLE_CACHE: &str = "private, max-age=31536000, immutable";
const REVALIDATE_CACHE: &str = "private, max-age=60, must-revalidate";

/// Minimal `futures_util::Stream` adapter over a Tokio `mpsc::Receiver` so we avoid extra crates.
struct ChannelStream {
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
}

impl futures_util::Stream for ChannelStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Parses a single HTTP byte range (`bytes=START-END`, `bytes=START-`, `bytes=-SUFFIX`) against `total`.
///
/// - `Ok(None)`: no valid single range (e.g. non-bytes unit or multi-range -> fall back to full `200 OK`).
/// - `Ok(Some((start, end)))`: inclusive byte offsets `[start, end]`, guaranteed `start <= end < total`.
/// - `Err(())`: unsatisfiable single byte range -> respond `416 Range Not Satisfiable`.
pub(crate) fn parse_byte_range(header: &str, total: u64) -> Result<Option<(u64, u64)>, ()> {
    let trimmed = header.trim();
    let Some(spec) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return Ok(None);
    };
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(());
    }
    // Multi-range requests fall back to a full 200 OK (RFC 9110 §14.1.2).
    if spec.contains(',') {
        return Ok(None);
    }
    let (start_str, end_str) = spec.split_once('-').ok_or(())?;
    let start_str = start_str.trim();
    let end_str = end_str.trim();
    if total == 0 {
        return Err(());
    }
    if start_str.is_empty() {
        // Suffix byte range: `-N` asks for the last N bytes.
        let suffix: u64 = end_str.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = total.saturating_sub(suffix);
        return Ok(Some((start, total - 1)));
    }
    let start: u64 = start_str.parse().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    let end = if end_str.is_empty() {
        total - 1
    } else {
        let parsed: u64 = end_str.parse().map_err(|_| ())?;
        if parsed < start {
            return Err(());
        }
        parsed.min(total - 1)
    };
    Ok(Some((start, end)))
}

/// Checks whether `If-None-Match` matches `etag` (handles `*`, weak `W/` tags, and comma-separated lists).
pub(crate) fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    let target = strip_weak(etag.trim());
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|value| {
            value.split(',').any(|candidate| {
                let c = candidate.trim();
                c == "*" || strip_weak(c) == target
            })
        })
}

fn strip_weak(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag).trim()
}

/// Infers a safe binary media MIME type from the filename and leading magic bytes.
/// Never returns active document types (`text/html`, `image/svg+xml`, JavaScript).
pub(crate) fn safe_media_content_type(name: &str, head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") && head.get(12..16) == Some(b"IHDR") {
        return Some("image/png");
    }
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if head.get(4..8) == Some(b"ftyp") {
        if ext.eq_ignore_ascii_case("mov") || has_brand(head, |brand| brand == b"qt  ") {
            return Some("video/quicktime");
        }
        if ext.eq_ignore_ascii_case("m4a") {
            return Some("audio/mp4");
        }
        return Some("video/mp4");
    }
    if head.starts_with(b"\x1a\x45\xdf\xa3") {
        return if ext.eq_ignore_ascii_case("weba") {
            Some("audio/webm")
        } else {
            Some("video/webm")
        };
    }
    if head.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WAVE") {
        return Some("audio/wav");
    }
    if head.starts_with(b"ID3")
        || (head.len() >= 2 && head[0] == 0xff && (head[1] & 0xe0) == 0xe0)
    {
        if ext.eq_ignore_ascii_case("mp3") {
            return Some("audio/mpeg");
        }
    }
    if head.starts_with(b"%PDF-") && ext.eq_ignore_ascii_case("pdf") {
        return Some("application/pdf");
    }
    None
}

fn has_brand(head: &[u8], matches: impl Fn(&[u8]) -> bool) -> bool {
    let Some(size) = head
        .get(..4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_be_bytes)
    else {
        return false;
    };
    let end = (size as usize).min(head.len());
    let Some(brands) = head.get(8..end) else {
        return false;
    };
    brands
        .chunks_exact(4)
        .enumerate()
        .any(|(i, brand)| i != 1 && matches(brand))
}

pub(crate) fn content_disposition(name: &str, inline: bool) -> String {
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"._-".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }
    let kind = if inline { "inline" } else { "attachment" };
    format!("{kind}; filename*=UTF-8''{encoded}")
}

fn not_modified(etag: &str, cache_control: &'static str) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    let headers = response.headers_mut();
    if let Ok(val) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, val);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

fn range_not_satisfiable(total: u64, etag: &str, cache_control: &'static str) -> Response {
    let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    let headers = response.headers_mut();
    if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total}")) {
        headers.insert(header::CONTENT_RANGE, val);
    }
    if let Ok(val) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, val);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

fn build_media_response(
    status: StatusCode,
    body: Body,
    content_type: &'static str,
    disposition: Option<&str>,
    content_length: u64,
    content_range: Option<(u64, u64, u64)>,
    etag: &str,
    cache_control: &'static str,
) -> Response {
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(disp) = disposition
        && let Ok(val) = HeaderValue::from_str(disp)
    {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    if let Ok(val) = HeaderValue::from_str(&content_length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some((start, end, total)) = content_range
        && let Ok(val) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
    {
        headers.insert(header::CONTENT_RANGE, val);
    }
    if let Ok(val) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, val);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    response
}

/// Serves an immutable workspace journal artifact with Range (206), ETag (304), HEAD, and streaming I/O.
/// Uses read-only WAL snapshot connections off the Tokio worker thread (never holds the global write mutex).
pub(crate) async fn serve_artifact(
    history: History,
    id: i64,
    headers: &HeaderMap,
    method: &Method,
    inline: bool,
) -> Result<Response, ApiError> {
    let (name, total) = history_http::read(&history, move |db| History::artifact_meta_on(db, id))
        .await
        .map_err(ApiError::Journal)?
        .ok_or(ApiError::NotFound)?;

    let etag = format!("\"artifact-{id}-{total}\"");
    if etag_matches(headers, &etag) {
        return Ok(not_modified(&etag, IMMUTABLE_CACHE));
    }

    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let has_range = range_header.is_some();
    let range = match range_header {
        Some(raw) => match parse_byte_range(raw, total) {
            Ok(parsed) => parsed,
            Err(()) => return Ok(range_not_satisfiable(total, &etag, IMMUTABLE_CACHE)),
        },
        None => None,
    };

    let (status, start, length, content_range) = match range {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e - s + 1, Some((s, e, total))),
        None => (StatusCode::OK, 0, total, None),
    };

    // Sniff magic bytes (64 B only) when serving inline or byte-ranged media so AVPlayer/images get exact MIME.
    let sniffed_type = if inline || has_range || *method == Method::HEAD {
        let head = history_http::read(&history, move |db| History::artifact_slice_on(db, id, 0, 64))
            .await
            .map_err(ApiError::Journal)?
            .unwrap_or_default();
        safe_media_content_type(&name, &head).unwrap_or("application/octet-stream")
    } else {
        "application/octet-stream"
    };
    let content_type = if inline || has_range {
        sniffed_type
    } else {
        "application/octet-stream"
    };
    let disposition = content_disposition(&name, inline);

    if *method == Method::HEAD || length == 0 {
        let mut response = build_media_response(
            status,
            Body::empty(),
            content_type,
            Some(&disposition),
            length,
            content_range,
            &etag,
            IMMUTABLE_CACHE,
        );
        if *method == Method::HEAD && video_format(&name, sniffed_type).is_some() {
            let prefix = video_cache_prefix(history.file(), id, total);
            if let Ok(Some(metadata)) =
                tokio::task::spawn_blocking(move || cached_video_metadata(&prefix)).await
            {
                metadata.attach(&mut response);
            }
        }
        return Ok(response);
    }

    // Small slice (typical AVPlayer moov/header probe or small image): single snapshot read.
    if length as usize <= STREAM_CHUNK {
        let slice_len = length as usize;
        let bytes = history_http::read(&history, move |db| {
            History::artifact_slice_on(db, id, start, slice_len)
        })
        .await
        .map_err(ApiError::Journal)?
        .ok_or(ApiError::NotFound)?;
        return Ok(build_media_response(
            status,
            Body::from(bytes),
            content_type,
            Some(&disposition),
            length,
            content_range,
            &etag,
            IMMUTABLE_CACHE,
        ));
    }

    // Incremental SQLite BLOB reads avoid materializing the full video for every chunk.
    let db_path = history.file().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    tokio::task::spawn_blocking(move || {
        let result = (|| {
            let conn = open_media_db(&db_path).map_err(std::io::Error::other)?;
            let mut remaining = length;
            while remaining > 0 {
                let mut chunk = vec![0; remaining.min(STREAM_CHUNK as u64) as usize];
                {
                    // Release the SQLite read transaction before waiting for the client.
                    let mut blob = conn
                        .blob_open("main", "artifacts", "data", id, true)
                        .map_err(std::io::Error::other)?;
                    blob.seek(SeekFrom::Start(start + (length - remaining)))?;
                    blob.read_exact(&mut chunk)?;
                }
                remaining -= chunk.len() as u64;
                if tx.blocking_send(Ok(Bytes::from(chunk))).is_err() {
                    break;
                }
            }
            Ok(())
        })();
        if let Err(err) = result {
            let _ = tx.blocking_send(Err(err));
        }
    });

    Ok(build_media_response(
        status,
        Body::from_stream(ChannelStream { rx }),
        content_type,
        Some(&disposition),
        length,
        content_range,
        &etag,
        IMMUTABLE_CACHE,
    ))
}

/// Serves an immutable in-memory payload (e.g. small group file or cached image bytes) with Range/ETag/Cache-Control.
pub(crate) fn serve_bytes(
    name: &str,
    data: Vec<u8>,
    headers: &HeaderMap,
    method: &Method,
    etag: &str,
    cache_control: &'static str,
    forced_content_type: Option<&'static str>,
    disposition: Option<&str>,
) -> Response {
    if etag_matches(headers, etag) {
        return not_modified(etag, cache_control);
    }
    let total = data.len() as u64;
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let has_range = range_header.is_some();
    let range = match range_header {
        Some(raw) => match parse_byte_range(raw, total) {
            Ok(parsed) => parsed,
            Err(()) => return range_not_satisfiable(total, etag, cache_control),
        },
        None => None,
    };
    let content_type = forced_content_type.unwrap_or_else(|| {
        if has_range {
            safe_media_content_type(name, &data[..data.len().min(64)])
                .unwrap_or("application/octet-stream")
        } else {
            "application/octet-stream"
        }
    });
    let (status, start, length, content_range) = match range {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e - s + 1, Some((s, e, total))),
        None => (StatusCode::OK, 0, total, None),
    };
    if *method == Method::HEAD || length == 0 {
        return build_media_response(
            status,
            Body::empty(),
            content_type,
            disposition,
            length,
            content_range,
            etag,
            cache_control,
        );
    }
    let body = if start == 0 && length == total {
        Body::from(data)
    } else {
        Body::from(data[start as usize..(start + length) as usize].to_vec())
    };
    build_media_response(
        status,
        body,
        content_type,
        disposition,
        length,
        content_range,
        etag,
        cache_control,
    )
}

/// Streams an already-verified disk `File` (such as a bot-linked file) with Range/206, ETag/304, and HEAD.
pub(crate) async fn stream_disk_file(
    file: File,
    name: String,
    meta: &Metadata,
    headers: &HeaderMap,
    method: &Method,
    inline: bool,
) -> Response {
    let total = meta.len();
    let etag = format!(
        "\"file-{:x}-{:x}-{}-{}-{}\"",
        meta.dev(),
        meta.ino(),
        total,
        meta.mtime(),
        meta.mtime_nsec()
    );
    if etag_matches(headers, &etag) {
        return not_modified(&etag, REVALIDATE_CACHE);
    }

    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let has_range = range_header.is_some();
    let range = match range_header {
        Some(raw) => match parse_byte_range(raw, total) {
            Ok(parsed) => parsed,
            Err(()) => return range_not_satisfiable(total, &etag, REVALIDATE_CACHE),
        },
        None => None,
    };

    let (status, start, length, content_range) = match range {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e - s + 1, Some((s, e, total))),
        None => (StatusCode::OK, 0, total, None),
    };

    let (mut file, content_type) = if inline || has_range {
        let name_for_sniff = name.clone();
        match tokio::task::spawn_blocking(move || {
            let mut file = file;
            let mut head = [0u8; 64];
            let n = file.read(&mut head).unwrap_or(0);
            let _ = file.seek(SeekFrom::Start(0));
            let ct = safe_media_content_type(&name_for_sniff, &head[..n])
                .unwrap_or("application/octet-stream");
            (file, ct)
        })
        .await
        {
            Ok((f, ct)) => (f, ct),
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to read file header",
                )
                    .into_response();
            }
        }
    } else {
        (file, "application/octet-stream")
    };
    let disposition = content_disposition(&name, inline);

    if *method == Method::HEAD || length == 0 {
        return build_media_response(
            status,
            Body::empty(),
            content_type,
            Some(&disposition),
            length,
            content_range,
            &etag,
            REVALIDATE_CACHE,
        );
    }

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    tokio::task::spawn_blocking(move || {
        if let Err(err) = file.seek(SeekFrom::Start(start)) {
            let _ = tx.blocking_send(Err(err));
            return;
        }
        let mut remaining = length;
        let mut buf = vec![0u8; STREAM_CHUNK.min(remaining as usize)];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            match file.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    remaining -= n as u64;
                    if tx.blocking_send(Ok(Bytes::copy_from_slice(&buf[..n]))).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    let _ = tx.blocking_send(Err(err));
                    break;
                }
            }
        }
    });

    build_media_response(
        status,
        Body::from_stream(ChannelStream { rx }),
        content_type,
        Some(&disposition),
        length,
        content_range,
        &etag,
        REVALIDATE_CACHE,
    )
}

/// Optional query parameters for `/api/library/files/{id}/image`.
#[derive(serde::Deserialize, Default)]
pub(crate) struct ImageQuery {
    pub(crate) w: Option<u32>,
    pub(crate) thumb: Option<u8>,
    pub(crate) max: Option<u32>,
}

impl ImageQuery {
    pub(crate) fn target_max_dim(&self) -> Option<u32> {
        if let Some(w) = self.w.or(self.max) {
            Some(w.clamp(MIN_THUMB_MAX_DIM, MAX_THUMB_MAX_DIM))
        } else if self.thumb.unwrap_or(0) != 0 {
            Some(DEFAULT_THUMB_MAX_DIM)
        } else {
            None
        }
    }
}

/// Optional query parameters for `/api/library/files/{id}/download` and `/api/bots/{id}/linked-file`.
#[derive(serde::Deserialize, Default)]
pub(crate) struct DownloadQuery {
    pub(crate) inline: Option<u8>,
    pub(crate) thumb: Option<u8>,
    pub(crate) max: Option<u32>,
}

/// Serves `/api/library/files/{id}/image` with optional cached PNG and JPEG downsampling (`?w=` / `?thumb=1`),
/// ETag/304, Cache-Control immutable, Range/206, and read-only SQLite snapshots.
pub(crate) async fn serve_artifact_image(
    history: History,
    id: i64,
    headers: &HeaderMap,
    method: &Method,
    max_dim: Option<u32>,
) -> Result<Response, ApiError> {
    let (name, total) = history_http::read(&history, move |db| History::artifact_meta_on(db, id))
        .await
        .map_err(ApiError::Journal)?
        .ok_or(ApiError::NotFound)?;

    if let Some(dim) = max_dim {
        let head = history_http::read(&history, move |db| History::artifact_slice_on(db, id, 0, 64))
            .await
            .map_err(ApiError::Journal)?
            .unwrap_or_default();
        let mime = safe_media_content_type(&name, &head).unwrap_or_default();
        if let Some(format) = video_format(&name, mime) {
            let path = video_cache_prefix(history.file(), id, total)
                .with_file_name(format!("video-v1-{id}-{total}-{dim}.jpg"));
            let cached_path = path.clone();
            let cached = tokio::task::spawn_blocking(move || read_video_poster(&cached_path))
                .await
                .map_err(|_| StoreError)?;
            let (jpeg, metadata) = if let Some(cached) = cached {
                cached
            } else {
                let db = history.file().to_owned();
                let permit = VIDEO_POSTER_WORKERS.acquire().await.map_err(|_| StoreError)?;
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    read_video_poster(&path).or_else(|| extract_video_poster(&path, &db, id, dim, format))
                })
                .await
                .map_err(|_| StoreError)?
                .ok_or(ApiError::NotFound)?
            };
            let etag = format!("\"video-v1-{id}-{total}-{dim}\"");
            let mut response = serve_bytes(
                &name,
                jpeg,
                headers,
                method,
                &etag,
                IMMUTABLE_CACHE,
                Some("image/jpeg"),
                None,
            );
            metadata.attach(&mut response);
            return Ok(response);
        }
    }

    let variant = max_dim.unwrap_or(0);
    let etag = if max_dim.is_some() {
        format!("\"img-thumb-v2-{id}-{total}-{variant}\"")
    } else {
        format!("\"img-{id}-{total}-{variant}\"")
    };
    let thumb_path = max_dim.map(|dim| thumb_cache_path(history.file(), id, total, dim, &name));
    if etag_matches(headers, &etag) {
        return Ok(not_modified(&etag, IMMUTABLE_CACHE));
    }

    if let Some(thumb_path) = &thumb_path {
        if let Ok(cached) = tokio::task::spawn_blocking({
            let p = thumb_path.clone();
            move || std::fs::read(&p)
        })
        .await
        .unwrap_or_else(|_| Err(std::io::Error::other("join")))
        {
            if let Some(raster) = file_preview::raster(&cached) {
                return Ok(serve_bytes(
                    &name,
                    cached,
                    headers,
                    method,
                    &etag,
                    IMMUTABLE_CACHE,
                    Some(raster.mime),
                    None,
                ));
            }
        }
    }

    let (_, data) = history_http::read(&history, move |db| History::artifact_on(db, id))
        .await
        .map_err(ApiError::Journal)?
        .ok_or(ApiError::NotFound)?;
    let raster = file_preview::raster(&data).ok_or(ApiError::NotFound)?;

    let data = if let (Some(dim), Some(thumb_path)) = (max_dim, thumb_path)
        && matches!(raster.mime, "image/png" | "image/jpeg")
        && (raster.width > dim as usize || raster.height > dim as usize)
    {
        let mime = raster.mime;
        match tokio::task::spawn_blocking(move || {
            let thumbnail = if mime == "image/jpeg" {
                downsample_jpeg(&data, dim)
            } else {
                downsample_png(&data, dim)
            };
            match thumbnail {
                Some(out) => {
                    let _ = write_thumb_cache(&thumb_path, &out);
                    Ok(out)
                }
                None => Err(data),
            }
        })
        .await
        .map_err(|_| StoreError)?
        {
            Ok(thumbnail) => {
                return Ok(serve_bytes(
                    &name,
                    thumbnail,
                    headers,
                    method,
                    &etag,
                    IMMUTABLE_CACHE,
                    Some(mime),
                    None,
                ));
            }
            Err(original) => original,
        }
    } else {
        data
    };

    Ok(serve_bytes(
        &name,
        data,
        headers,
        method,
        &etag,
        IMMUTABLE_CACHE,
        Some(raster.mime),
        None,
    ))
}

fn open_media_db(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_millis(500))?;
    Ok(conn)
}

/// Require both a recognized video extension and its container signature before allowing
/// an oversized linked file. Unlike poster generation, an extension alone is insufficient.
pub(crate) fn is_linked_video(name: &str, head: &[u8]) -> bool {
    match video_format(name, "") {
        Some("mov") => {
            // HEIF, AVIF and M4A also start with ftyp. Look for a movie brand inside the box.
            head.get(4..8) == Some(b"ftyp") && has_brand(head, |brand| {
                matches!(brand, b"isom" | b"iso2" | b"iso3" | b"iso4" | b"iso5" | b"iso6"
                    | b"mp41" | b"mp42" | b"avc1" | b"qt  " | b"M4V " | b"M4VH" | b"M4VP" | b"dash")
            })
        },
        Some("matroska") => safe_media_content_type(name, head) == Some("video/webm"),
        Some("avi") => head.starts_with(b"RIFF") && head.get(8..12) == Some(b"AVI "),
        Some("ogg") => head.starts_with(b"OggS"),
        _ => false,
    }
}

fn video_format(name: &str, mime: &str) -> Option<&'static str> {
    match mime {
        "video/mp4" | "video/quicktime" => Some("mov"),
        "video/webm" => Some("matroska"),
        "audio/ogg" if name.to_ascii_lowercase().ends_with(".ogv") => Some("ogg"),
        "" | "application/octet-stream" => match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "mp4" | "mov" | "m4v" => Some("mov"),
            "webm" | "mkv" => Some("matroska"),
            "avi" => Some("avi"),
            "ogv" => Some("ogg"),
            _ => None,
        },
        _ => None,
    }
}

const POSTER_LIMIT: u64 = 8 * 1024 * 1024;
const PROBE_LIMIT: u64 = 4096;
static VIDEO_POSTER_WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct VideoMetadata {
    duration_ms: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
}

impl VideoMetadata {
    fn attach(&self, response: &mut Response) {
        for (name, value) in [
            ("x-media-duration-ms", self.duration_ms),
            ("x-media-width", self.width.map(u64::from)),
            ("x-media-height", self.height.map(u64::from)),
        ] {
            if let Some(value) = value {
                response.headers_mut().insert(name, value.into());
            }
        }
    }

    fn from_probe(bytes: &[u8]) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Stream {
            width: Option<u32>,
            height: Option<u32>,
        }
        #[derive(serde::Deserialize)]
        struct Format {
            duration: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Probe {
            #[serde(default)]
            streams: Vec<Stream>,
            format: Option<Format>,
        }

        let probe: Probe = serde_json::from_slice(bytes).ok()?;
        let duration_ms = probe.format.and_then(|f| f.duration)
            .and_then(|seconds| seconds.parse::<f64>().ok())
            .map(|seconds| (seconds * 1000.0).round())
            .filter(|ms| *ms >= 0.0 && *ms < u64::MAX as f64)
            .map(|ms| ms as u64);
        let stream = probe.streams.first();
        Some(Self {
            duration_ms,
            width: stream.and_then(|s| s.width).filter(|n| *n > 0),
            height: stream.and_then(|s| s.height).filter(|n| *n > 0),
        })
    }
}

fn video_cache_prefix(db: &Path, id: i64, total: u64) -> PathBuf {
    db.with_file_name("media-thumbs").join(format!("video-v1-{id}-{total}-"))
}

fn read_limited(file: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(file)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

fn read_video_metadata(poster: &Path) -> Option<VideoMetadata> {
    serde_json::from_slice(&read_limited(&poster.with_extension("json"), PROBE_LIMIT)?).ok()
}

fn cached_video_metadata(prefix: &Path) -> Option<VideoMetadata> {
    let stem = prefix.file_name()?.to_str()?;
    std::fs::read_dir(prefix.parent()?).ok()?.filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jpg")
            && path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(stem)))
        .find_map(|path| read_video_metadata(&path))
}

fn read_video_poster(poster: &Path) -> Option<(Vec<u8>, VideoMetadata)> {
    let jpeg = read_limited(poster, POSTER_LIMIT)?;
    is_jpeg(&jpeg).then(|| (jpeg, read_video_metadata(poster).unwrap_or_default()))
}

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0xd8, 0xff]) && bytes.ends_with(&[0xff, 0xd9])
}

fn extract_video_poster(
    poster: &Path,
    db: &Path,
    id: i64,
    dim: u32,
    format: &str,
) -> Option<(Vec<u8>, VideoMetadata)> {
    // FFmpeg needs a seekable input for movies with a trailing index. Use a private file and
    // stream the SQLite BLOB into it. Only explicit container demuxers and local I/O are allowed.
    let input = {
        let conn = open_media_db(db).ok()?;
        let mut blob = conn.blob_open("main", "artifacts", "data", id, true).ok()?;
        if blob.len() > MAX_VIDEO_POSTER_SOURCE_BYTES {
            return None;
        }
        let mut input = tempfile::NamedTempFile::new().ok()?;
        std::io::copy(&mut blob, input.as_file_mut()).ok()?;
        input
    };

    let mut command = media_tool("ffmpeg", format);
    command.args(["-threads", "1", "-max_pixels", "33554432"])
        .arg("-i").arg(input.path())
        .args(["-map", "0:V:0", "-frames:v", "1", "-filter_threads", "1", "-vf"])
        .arg(format!("scale=w='min(iw,{dim})':h='min(ih,{dim})':force_original_aspect_ratio=decrease"))
        .args(["-an", "-sn", "-dn", "-c:v", "mjpeg", "-threads", "1", "-f", "image2pipe", "pipe:1"]);
    let runtime = tokio::runtime::Handle::current();
    let jpeg = runtime.block_on(run_media_tool(command, POSTER_LIMIT, Duration::from_secs(5)))?;
    if !is_jpeg(&jpeg) {
        return None;
    }

    let mut probe = media_tool("ffprobe", format);
    probe.args(["-select_streams", "V:0", "-show_entries", "stream=width,height:format=duration",
        "-of", "json", "-i"]).arg(input.path());
    let metadata = runtime.block_on(run_media_tool(probe, PROBE_LIMIT, Duration::from_secs(2)))
        .and_then(|bytes| VideoMetadata::from_probe(&bytes));
    if let Some(metadata) = &metadata
        && let Ok(json) = serde_json::to_vec(metadata)
    {
        let _ = write_thumb_cache(&poster.with_extension("json"), &json);
    }
    let _ = write_thumb_cache(poster, &jpeg);
    Some((jpeg, metadata.unwrap_or_default()))
}

fn media_tool(binary: &str, format: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(binary);
    command.args(["-v", "error", "-max_alloc", "134217728", "-protocol_whitelist", "file",
        "-format_whitelist", "mov,matroska,webm,avi,ogg", "-f", format]);
    if format == "mov" {
        command.args(["-enable_drefs", "0", "-use_absolute_path", "0"]);
    }
    command
}

async fn run_media_tool(
    mut command: tokio::process::Command, limit: u64, timeout: Duration,
) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let mut child = command.stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped())
        .kill_on_drop(true).spawn().ok()?;
    let mut stdout = child.stdout.take()?.take(limit + 1);
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(timeout, async {
        stdout.read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > limit {
            return Ok(false);
        }
        Ok::<_, std::io::Error>(child.wait().await?.success())
    }).await;
    if matches!(result, Ok(Ok(true))) {
        Some(bytes)
    } else {
        let _ = child.kill().await;
        None
    }
}

fn thumb_cache_path(db_file: &Path, id: i64, total: u64, dim: u32, name: &str) -> PathBuf {
    let ext = match Path::new(name).extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") => "jpg",
        _ => "png",
    };
    db_file
        .with_file_name("media-thumbs")
        .join(format!("{id}-{total}-{dim}.{ext}"))
}

static THUMB_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn thumb_temp_path(path: &Path) -> PathBuf {
    let seq = THUMB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("tmp-{}-{seq}", std::process::id()))
}

fn write_thumb_cache(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let tmp = thumb_temp_path(path);
    if let Err(error) = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
        return Ok(());
    }
    // Count each thumbnail once, excluding metadata sidecars and temporary files.
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut files: Vec<(PathBuf, std::time::SystemTime)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let p = e.path();
                if !matches!(p.extension().and_then(|s| s.to_str()), Some("png" | "jpg")) {
                    return None;
                }
                let mtime = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                Some((p, mtime))
            })
            .collect();
        if files.len() > MAX_CACHED_THUMBS {
            files.sort_by_key(|(_, t)| *t);
            let remove = files.len() - MAX_CACHED_THUMBS;
            for (old, _) in files.into_iter().take(remove) {
                if std::fs::remove_file(&old).is_ok()
                    && old.extension().is_some_and(|ext| ext == "jpg")
                    && old.file_name().and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("video-v1-"))
                {
                    let _ = std::fs::remove_file(old.with_extension("json"));
                }
            }
        }
    }
    Ok(())
}

fn downsample_jpeg(data: &[u8], max_dim: u32) -> Option<Vec<u8>> {
    use image::{
        DynamicImage, ImageDecoder, Limits,
        codecs::jpeg::{JpegDecoder, JpegEncoder},
    };

    let mut decoder = JpegDecoder::new(std::io::Cursor::new(data)).ok()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(64 * 1024 * 1024);
    decoder.set_limits(limits).ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut thumbnail = DynamicImage::from_decoder(decoder)
        .ok()?
        .thumbnail(max_dim, max_dim);
    thumbnail.apply_orientation(orientation);
    let mut encoded = Vec::new();
    JpegEncoder::new_with_quality(&mut encoded, 82)
        .encode_image(&thumbnail)
        .ok()?;
    (encoded.len() < data.len()).then_some(encoded)
}

/// Fast pure-Rust PNG downscaler (box filter, using the already-bundled `png` crate).
pub(crate) fn downsample_png(data: &[u8], max_dim: u32) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let output_len = reader.output_buffer_size()?;
    if output_len > 64 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; output_len];
    let info = reader.next_frame(&mut buf).ok()?;
    let src = &buf[..info.buffer_size()];
    let (src_w, src_h) = (info.width as usize, info.height as usize);
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let channels: usize = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => return None,
    };
    if src.len() < src_w * src_h * channels {
        return None;
    }
    let max_side = src_w.max(src_h);
    let limit = max_dim as usize;
    if max_side <= limit {
        return None;
    }
    let dst_w = ((src_w as u64 * limit as u64) / max_side as u64).max(1) as usize;
    let dst_h = ((src_h as u64 * limit as u64) / max_side as u64).max(1) as usize;
    let mut dst = vec![0u8; dst_w * dst_h * channels];

    for dy in 0..dst_h {
        let y0 = (dy * src_h) / dst_h;
        let y1 = (((dy + 1) * src_h) / dst_h).max(y0 + 1).min(src_h);
        for dx in 0..dst_w {
            let x0 = (dx * src_w) / dst_w;
            let x1 = (((dx + 1) * src_w) / dst_w).max(x0 + 1).min(src_w);
            let count = ((y1 - y0) * (x1 - x0)) as u32;
            let mut sums = [0u32; 4];
            for sy in y0..y1 {
                let row = sy * src_w * channels;
                for sx in x0..x1 {
                    let px = row + sx * channels;
                    for c in 0..channels {
                        sums[c] += src[px + c] as u32;
                    }
                }
            }
            let out = (dy * dst_w + dx) * channels;
            for c in 0..channels {
                dst[out + c] = ((sums[c] + count / 2) / count) as u8;
            }
        }
    }

    let mut encoded = Vec::with_capacity(dst.len() / 2);
    {
        let mut encoder = png::Encoder::new(&mut encoded, dst_w as u32, dst_h as u32);
        encoder.set_color(info.color_type);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&dst).ok()?;
    }
    Some(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[test]
    fn parses_standard_and_edge_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-9", 100), Ok(Some((0, 9))));
        assert_eq!(parse_byte_range("bytes=50-", 100), Ok(Some((50, 99))));
        assert_eq!(parse_byte_range("bytes=-20", 100), Ok(Some((80, 99))));
        assert_eq!(parse_byte_range("bytes=-500", 100), Ok(Some((0, 99))));
        assert_eq!(parse_byte_range("bytes=0-9999", 100), Ok(Some((0, 99))));
        assert_eq!(parse_byte_range("bytes=0-1, 4-5", 100), Ok(None));
        assert_eq!(parse_byte_range("items=0-5", 100), Ok(None));
        assert_eq!(parse_byte_range("bytes=100-110", 100), Err(()));
        assert_eq!(parse_byte_range("bytes=50-40", 100), Err(()));
        assert_eq!(parse_byte_range("bytes=-0", 100), Err(()));
        assert_eq!(parse_byte_range("bytes=0-0", 0), Err(()));
    }

    #[test]
    fn etag_matching_handles_strong_weak_lists_and_wildcard() {
        let mut h = HeaderMap::new();
        h.insert(header::IF_NONE_MATCH, "\"artifact-7-1024\"".parse().unwrap());
        assert!(etag_matches(&h, "\"artifact-7-1024\""));
        assert!(!etag_matches(&h, "\"artifact-7-2048\""));

        h.insert(
            header::IF_NONE_MATCH,
            "\"other\", W/\"artifact-7-1024\"".parse().unwrap(),
        );
        assert!(etag_matches(&h, "\"artifact-7-1024\""));

        h.insert(header::IF_NONE_MATCH, "*".parse().unwrap());
        assert!(etag_matches(&h, "\"anything\""));
    }

    #[test]
    fn large_linked_videos_need_matching_names_and_containers() {
        let mp4 = b"\0\0\0\x18ftypisom\0\0\0\0isommp42";
        for name in ["clip.MP4", "clip.m4v", "clip.mov"] {
            assert!(is_linked_video(name, mp4));
            assert!(!is_linked_video(name, b"not a video"));
            assert!(!is_linked_video(name, b"\0\0\0\x14ftypavif\0\0\0\0avif"));
        }
        assert!(!is_linked_video("plain.bin", mp4));
        assert!(is_linked_video("clip.mov", b"\0\0\0\x14ftypqt  \0\0\0\0qt  "));
        assert!(is_linked_video("clip.webm", b"\x1a\x45\xdf\xa3"));
        assert!(is_linked_video("clip.mkv", b"\x1a\x45\xdf\xa3"));
        assert!(is_linked_video("clip.avi", b"RIFF\0\0\0\0AVI "));
        assert!(is_linked_video("clip.ogv", b"OggS"));
    }

    #[test]
    fn safe_media_content_type_sniffs_video_and_images_and_rejects_html() {
        let mp4 = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp41";
        assert_eq!(safe_media_content_type("clip.mp4", mp4), Some("video/mp4"));
        let mov = b"\x00\x00\x00\x14ftypqt  \x00\x00\x00\x00qt  ";
        assert_eq!(
            safe_media_content_type("clip.mov", mov),
            Some("video/quicktime")
        );
        assert_eq!(
            safe_media_content_type("evil.html", b"<html><script>alert(1)</script></html>"),
            None
        );
        assert_eq!(
            safe_media_content_type("evil.svg", b"<svg onload=alert(1)>"),
            None
        );
    }

    #[tokio::test]
    async fn artifact_streaming_supports_range_206_416_head_etag_304_and_large_streaming() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();

        // Build a synthetic MP4 larger than STREAM_CHUNK to exercise chunked streaming.
        let mut payload = Vec::with_capacity(STREAM_CHUNK + 40_000);
        payload.extend_from_slice(b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp41");
        while payload.len() < STREAM_CHUNK + 40_000 {
            payload.push((payload.len() % 251) as u8);
        }
        let total = payload.len() as u64;

        let id: i64 = {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                 VALUES ('core', 'a', 1, 'RunStage', 'artifact', 'saved', '', 'demo.mp4', 1000)",
                [],
            )
            .unwrap();
            let id = db.last_insert_rowid();
            db.execute(
                "INSERT INTO artifacts (id, data) VALUES (?1, ?2)",
                rusqlite::params![id, &payload],
            )
            .unwrap();
            id
        };

        // 1. Range 206 Partial Content (AVPlayer header probe)
        let mut range_headers = HeaderMap::new();
        range_headers.insert(header::RANGE, "bytes=0-1023".parse().unwrap());
        let resp = serve_artifact(history.clone(), id, &range_headers, &Method::GET, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "video/mp4");
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "1024");
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            &format!("bytes 0-1023/{total}")
        );
        let etag = resp.headers().get(header::ETAG).unwrap().to_str().unwrap().to_owned();
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            IMMUTABLE_CACHE
        );
        let slice = to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&slice[..], &payload[..1024]);

        // 2. Suffix range (AVPlayer reading trailing moov atom)
        let mut suffix_headers = HeaderMap::new();
        suffix_headers.insert(header::RANGE, "bytes=-512".parse().unwrap());
        let resp = serve_artifact(history.clone(), id, &suffix_headers, &Method::GET, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "512");
        let tail = to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&tail[..], &payload[payload.len() - 512..]);

        // 3. Unsatisfiable range -> 416
        let mut bad_range = HeaderMap::new();
        bad_range.insert(header::RANGE, "bytes=99999999-".parse().unwrap());
        let resp = serve_artifact(history.clone(), id, &bad_range, &Method::GET, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            &format!("bytes */{total}")
        );

        // 4. Conditional If-None-Match -> 304 Not Modified
        let mut cond_headers = HeaderMap::new();
        cond_headers.insert(header::IF_NONE_MATCH, etag.parse().unwrap());
        let resp = serve_artifact(history.clone(), id, &cond_headers, &Method::GET, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);

        // 5. HEAD -> headers only, empty body
        let resp = serve_artifact(history.clone(), id, &HeaderMap::new(), &Method::HEAD, true)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_LENGTH).unwrap(),
            &total.to_string()
        );
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "video/mp4");
        let head_body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(head_body.is_empty());

        // 6. Full streamed GET (> STREAM_CHUNK) matches payload byte-for-byte
        let resp = serve_artifact(history.clone(), id, &HeaderMap::new(), &Method::GET, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_LENGTH).unwrap(),
            &total.to_string()
        );
        let full = to_bytes(resp.into_body(), payload.len() + 1024).await.unwrap();
        assert_eq!(&full[..], &payload[..]);
    }

    const TEST_CLIP: &[u8] = include_bytes!("../../Tests/Fixtures/chat-media/clip.mp4");

    #[test]
    fn video_probe_preserves_duration_without_dimensions() {
        let metadata =
            VideoMetadata::from_probe(br#"{"streams":[{}],"format":{"duration":"1.250"}}"#)
                .unwrap();
        assert_eq!(metadata.duration_ms, Some(1250));
        assert_eq!(metadata.width, None);
        assert_eq!(metadata.height, None);
    }

    fn video_artifact(history: &History, bytes: &[u8]) -> i64 {
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
             VALUES ('core', 'a', 1, 'RunStage', 'artifact', 'saved', '', 'clip.m4v', 1000)",
            [],
        ).unwrap();
        let id = db.last_insert_rowid();
        db.execute("INSERT INTO artifacts (id, data) VALUES (?1, ?2)", rusqlite::params![id, bytes]).unwrap();
        id
    }

    #[tokio::test]
    async fn cached_video_poster_has_immutable_etag_and_metadata_on_thumbnail_and_head() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let id = video_artifact(&history, TEST_CLIP);
        let path = video_cache_prefix(history.file(), id, TEST_CLIP.len() as u64)
            .with_file_name(format!("video-v1-{id}-{}-64.jpg", TEST_CLIP.len()));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(&[120; 3], 1, 1, image::ExtendedColorType::Rgb8).unwrap();
        let metadata = VideoMetadata::from_probe(br#"{"streams":[{"width":96,"height":64}],
            "format":{"duration":"1.000"}}"#).unwrap();
        write_thumb_cache(&path.with_extension("json"), &serde_json::to_vec(&metadata).unwrap()).unwrap();
        write_thumb_cache(&path, &jpeg).unwrap();

        let response = serve_artifact_image(history.clone(), id, &HeaderMap::new(), &Method::GET, Some(64))
            .await.unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(response.headers()[header::CACHE_CONTROL], IMMUTABLE_CACHE);
        assert_eq!(response.headers()["x-media-duration-ms"], "1000");
        assert_eq!(response.headers()["x-media-width"], "96");
        assert_eq!(response.headers()["x-media-height"], "64");
        let mut conditional = HeaderMap::new();
        conditional.insert(header::IF_NONE_MATCH, response.headers()[header::ETAG].clone());
        assert_eq!(to_bytes(response.into_body(), POSTER_LIMIT as usize).await.unwrap().as_ref(), jpeg.as_slice());
        let response = serve_artifact_image(history.clone(), id, &conditional, &Method::GET, Some(64)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()["x-media-width"], "96");
        let response = serve_artifact(history, id, &HeaderMap::new(), &Method::HEAD, true).await.unwrap();
        assert_eq!(response.headers()["x-media-duration-ms"], "1000");
        assert_eq!(response.headers()["x-media-height"], "64");
        assert!(to_bytes(response.into_body(), 1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn corrupt_video_returns_not_found_without_caching_a_poster() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let id = video_artifact(&history, b"not a movie");
        let response = serve_artifact_image(history.clone(), id, &HeaderMap::new(), &Method::GET, Some(64)).await;
        assert!(matches!(response, Err(ApiError::NotFound)));
        assert!(!video_cache_prefix(history.file(), id, 11).parent().unwrap().exists());
    }

    #[tokio::test]
    async fn ffmpeg_extracts_a_bounded_video_poster_when_installed() {
        let mut version = tokio::process::Command::new("ffmpeg");
        version.arg("-version");
        if run_media_tool(version, 65536, Duration::from_secs(5)).await.is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let id = video_artifact(&history, TEST_CLIP);
        let response = serve_artifact_image(history.clone(), id, &HeaderMap::new(), &Method::GET, Some(64))
            .await.unwrap();
        let jpeg = to_bytes(response.into_body(), POSTER_LIMIT as usize).await.unwrap();
        let dimensions = imagesize::blob_size(&jpeg).unwrap();
        assert_eq!(dimensions.width, 64);
        assert!(dimensions.height < 64);
        assert!(history.file().with_file_name("media-thumbs")
            .join(format!("video-v1-{id}-{}-64.jpg", TEST_CLIP.len())).is_file());
    }

    #[tokio::test]
    async fn video_tools_reject_missing_binaries_excess_output_and_timeouts() {
        let missing = tokio::process::Command::new("/nonexistent/swarmhub-media-tool");
        assert!(run_media_tool(missing, 1024, Duration::from_secs(1)).await.is_none());
        let yes = tokio::process::Command::new("yes");
        assert!(run_media_tool(yes, 1024, Duration::from_secs(1)).await.is_none());
        let mut sleep = tokio::process::Command::new("sleep");
        sleep.arg("5");
        assert!(run_media_tool(sleep, 1024, Duration::from_millis(20)).await.is_none());
    }

    #[tokio::test]
    async fn image_thumbnail_endpoint_downscales_caches_and_supports_304() {
        let pixels = vec![120u8; 1600 * 800 * 3];
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 1600, 800);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&pixels).unwrap();
        }
        let mut jpeg_bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg_bytes)
            .encode(&pixels, 1600, 800, image::ExtendedColorType::Rgb8)
            .unwrap();
        check_thumbnail("hero.png", "image/png", &png_bytes).await;
        check_thumbnail("hero.jpg", "image/jpeg", &jpeg_bytes).await;
    }

    async fn check_thumbnail(name: &str, mime: &str, original: &[u8]) {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let id: i64 = {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                 VALUES ('core', 'a', 1, 'RunStage', 'artifact', 'saved', '', ?1, 1000)",
                [name],
            )
            .unwrap();
            let id = db.last_insert_rowid();
            db.execute(
                "INSERT INTO artifacts (id, data) VALUES (?1, ?2)",
                rusqlite::params![id, original],
            )
            .unwrap();
            id
        };

        let resp = serve_artifact_image(history.clone(), id, &HeaderMap::new(), &Method::GET, Some(400))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), mime);
        assert_eq!(resp.headers().get(header::CACHE_CONTROL).unwrap(), IMMUTABLE_CACHE);
        let etag = resp.headers().get(header::ETAG).unwrap().to_str().unwrap().to_owned();
        let thumb_bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let size = imagesize::blob_size(&thumb_bytes).unwrap();
        assert_eq!((size.width, size.height), (400, 200));

        // Cached file exists on disk.
        let cached_path = thumb_cache_path(history.file(), id, original.len() as u64, 400, name);
        assert!(cached_path.is_file());

        let original_response = serve_artifact_image(history.clone(), id, &HeaderMap::new(), &Method::GET, None)
            .await
            .unwrap();
        let original_response = to_bytes(original_response.into_body(), original.len()).await.unwrap();
        assert_eq!(original_response.as_ref(), original);

        // Conditional request returns 304.
        let mut cond = HeaderMap::new();
        cond.insert(header::IF_NONE_MATCH, etag.parse().unwrap());
        let resp304 = serve_artifact_image(history.clone(), id, &cond, &Method::GET, Some(400))
            .await
            .unwrap();
        assert_eq!(resp304.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn disk_file_streaming_supports_range_and_etag() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("clip.mp4");
        let mut content = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp41".to_vec();
        content.extend(std::iter::repeat_n(b'Z', 5000));
        std::fs::write(&path, &content).unwrap();

        let file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let mut h = HeaderMap::new();
        h.insert(header::RANGE, "bytes=100-199".parse().unwrap());
        let resp = stream_disk_file(file, "clip.mp4".into(), &meta, &h, &Method::GET, true).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "video/mp4");
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "100");
        assert_eq!(resp.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        let etag = resp.headers().get(header::ETAG).unwrap().to_str().unwrap().to_owned();
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], &content[100..200]);

        let file2 = File::open(&path).unwrap();
        let meta2 = file2.metadata().unwrap();
        let mut cond = HeaderMap::new();
        cond.insert(header::IF_NONE_MATCH, etag.parse().unwrap());
        let resp304 = stream_disk_file(file2, "clip.mp4".into(), &meta2, &cond, &Method::GET, true).await;
        assert_eq!(resp304.status(), StatusCode::NOT_MODIFIED);
    }

    #[test]
    fn video_poster_sidecar_only_pruned_with_its_poster() {
        let temp = tempfile::tempdir().unwrap();
        let poster = temp.path().join("video-v1-1-2048-64.jpg");
        let sidecar = poster.with_extension("json");
        write_thumb_cache(&sidecar, b"{}").unwrap();
        write_thumb_cache(&poster, b"poster").unwrap();

        for (path, seconds) in [(&sidecar, 1), (&poster, 2)] {
            let times = std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds));
            File::open(path).unwrap().set_times(times).unwrap();
        }

        for index in 0..MAX_CACHED_THUMBS - 2 {
            std::fs::write(temp.path().join(format!("{index}-2048-64.png")), b"thumb").unwrap();
        }
        write_thumb_cache(&temp.path().join("last-2048-64.png"), b"thumb").unwrap();
        assert!(poster.is_file());
        assert!(sidecar.is_file());

        let newest = temp.path().join("newest-2048-64.png");
        write_thumb_cache(&newest, b"thumb").unwrap();
        assert!(newest.is_file());
        assert!(!poster.exists());
        assert!(!sidecar.exists());
    }

    #[test]
    fn thumb_temp_paths_are_unique_across_concurrent_writes() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("media-thumbs").join("1-2048-840.png");

        let p1 = thumb_temp_path(&target);
        let p2 = thumb_temp_path(&target);
        assert_ne!(p1, p2);
        assert!(
            p1.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(&format!("1-2048-840.tmp-{}-", std::process::id()))
        );

        std::thread::scope(|scope| {
            for i in 0..8u8 {
                let target = target.clone();
                scope.spawn(move || {
                    write_thumb_cache(&target, &[i; 64]).unwrap();
                });
            }
        });
        assert!(target.exists());
    }
}
