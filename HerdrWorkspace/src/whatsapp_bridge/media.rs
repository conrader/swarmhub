//! Files in WhatsApp messages: what is stored about them, where a downloaded copy lives, and which ones are
//! downloaded without being asked for.
//!
//! The worker reports a file right after its message. The details needed to download it (its address and its
//! key) stay in SQLite and never reach a bot. A copy lands in `<state_dir>/whatsapp/<account>/media/` (`0700`,
//! files `0600`) and is deleted with the account.

use super::{BridgeManager, WorkerCommand, ensure_private_dir, random_hex_id};
use base64::Engine as _;
use ring::digest;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// The largest file that is downloaded at all.
pub(crate) const MAX_MEDIA_BYTES: u64 = 25 * 1024 * 1024;
/// The largest file that is downloaded as soon as it arrives.
const AUTO_DOWNLOAD_BYTES: u64 = 10 * 1024 * 1024;
/// Older files wait until a bot asks, so a history sync does not download everything.
const AUTO_DOWNLOAD_AGE_MS: i64 = 48 * 60 * 60 * 1_000;
/// How long a bot waits for a file. Its tool call ends after 60 seconds; the download goes on without it.
const DOWNLOAD_WAIT: Duration = Duration::from_secs(50);
/// When a download that never answered is forgotten.
const DOWNLOAD_FORGET: Duration = Duration::from_secs(10 * 60);
const MEDIA_HOST_PREFIX: &str = "https://mmg.whatsapp.net/";
const MAX_FILE_STEM_BYTES: usize = 120;

/// What Baileys needs to download and decrypt a file later. Byte fields are Base64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MediaDescriptor {
    pub message_type: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub direct_path: Option<String>,
    pub media_key: String,
    #[serde(default)]
    pub file_sha256: Option<String>,
    #[serde(default)]
    pub file_enc_sha256: Option<String>,
    #[serde(default)]
    pub file_length: Option<u64>,
    #[serde(default)]
    pub mimetype: Option<String>,
}

fn is_base64(text: &String) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && base64::engine::general_purpose::STANDARD.decode(text).is_ok()
}

impl MediaDescriptor {
    /// `None` unless the file can be fetched from WhatsApp's own media host. The sender picks these values.
    pub(crate) fn checked(mut self) -> Option<Self> {
        if !matches!(
            self.message_type.as_str(),
            "imageMessage" | "videoMessage" | "audioMessage" | "documentMessage" | "stickerMessage"
        ) {
            return None;
        }
        self.url = self
            .url
            .take()
            .filter(|url| url.len() <= 2048 && url.starts_with(MEDIA_HOST_PREFIX));
        self.direct_path = self
            .direct_path
            .take()
            .filter(|path| {
                path.len() <= 2048
                    && path.starts_with('/')
                    && !path.starts_with("//")
                    && !path.starts_with("/\\")
            });
        self.file_sha256 = self.file_sha256.take().filter(is_base64);
        self.file_enc_sha256 = self.file_enc_sha256.take().filter(is_base64);
        let usable = is_base64(&self.media_key) && (self.url.is_some() || self.direct_path.is_some());
        usable.then_some(self)
    }
}

/// A file as the worker reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MediaInfo {
    pub kind: String,
    #[serde(default)]
    pub mimetype: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
    #[serde(default)]
    pub is_voice: bool,
    #[serde(default)]
    pub descriptor: Option<MediaDescriptor>,
}

/// The message a file belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MediaMessage {
    pub id: String,
    pub chat_jid: String,
    pub sender_jid: String,
    pub from_me: bool,
    pub timestamp_ms: i64,
}

/// A stored message and what is known about its file.
#[derive(Clone, Debug)]
pub(crate) struct StoredMedia {
    pub message: MediaMessage,
    pub sender_name: String,
    pub kind: Option<String>,
    pub mimetype: Option<String>,
    pub file_name: Option<String>,
    pub file_size: Option<i64>,
    pub is_voice: bool,
    pub error: Option<String>,
    descriptor: Option<String>,
    local_path: Option<String>,
}

/// Whether a message's `media_type` stands for a file. A location or a contact does not.
pub(crate) fn is_file_kind(kind: &str) -> bool {
    matches!(kind, "image" | "video" | "audio" | "voice" | "document" | "sticker")
}

impl StoredMedia {
    pub(crate) fn has_file(&self) -> bool {
        self.kind.as_deref().is_some_and(is_file_kind)
    }

    /// The downloaded copy, if it is still there.
    pub(crate) fn path(&self) -> Option<&str> {
        self.local_path
            .as_deref()
            .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()))
    }

    fn too_large(&self) -> bool {
        self.file_size
            .is_some_and(|size| u64::try_from(size).is_ok_and(|size| size > MAX_MEDIA_BYTES))
    }

    fn descriptor(&self) -> Option<MediaDescriptor> {
        serde_json::from_str::<MediaDescriptor>(self.descriptor.as_deref()?)
            .ok()?
            .checked()
    }

    /// `ready`: `media_path` is there. `available`: `whatsapp_media` downloads it.
    pub(crate) fn state(&self) -> &'static str {
        if self.path().is_some() {
            "ready"
        } else if self.too_large() {
            "too_large"
        } else if self.descriptor.is_some() {
            "available"
        } else {
            "unavailable"
        }
    }

    /// What a bot sees of the file: everything but the download details.
    pub(crate) fn fields(&self) -> [(&'static str, Value); 6] {
        [
            ("media_path", json!(self.path())),
            ("media_mimetype", json!(self.mimetype)),
            ("media_filename", json!(self.file_name)),
            ("media_size", json!(self.file_size)),
            ("media_voice_note", json!(self.is_voice)),
            ("media_status", json!(self.state())),
        ]
    }
}

/// Stores what is known about a message's file. The sender chooses a message's ID, so this only touches the
/// message of the same chat and sender, and never replaces download details that are already known.
pub(crate) fn store_media(
    db: &Connection,
    account_id: &str,
    message: &MediaMessage,
    info: &MediaInfo,
    at_ms: i64,
) -> rusqlite::Result<bool> {
    if !is_file_kind(&info.kind) {
        return Ok(false);
    }
    let descriptor = info
        .descriptor
        .clone()
        .and_then(MediaDescriptor::checked)
        .and_then(|descriptor| serde_json::to_string(&descriptor).ok());
    let file_size = info.file_size.and_then(|size| i64::try_from(size).ok());
    let changed = db.execute(
        "INSERT INTO whatsapp_message_media
            (account_id, message_id, chat_jid, kind, mimetype, file_name, file_size, is_voice,
             descriptor, created_ms, updated_ms)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10
         WHERE EXISTS(SELECT 1 FROM whatsapp_messages
                      WHERE account_id = ?1 AND id = ?2 AND chat_jid = ?3 AND from_me = ?11
                        AND (from_me = 1 OR sender_jid = ?12))
         ON CONFLICT(account_id, message_id) DO UPDATE SET
           mimetype = COALESCE(whatsapp_message_media.mimetype, excluded.mimetype),
           file_name = COALESCE(whatsapp_message_media.file_name, excluded.file_name),
           file_size = COALESCE(whatsapp_message_media.file_size, excluded.file_size),
           descriptor = excluded.descriptor,
           updated_ms = excluded.updated_ms
         WHERE whatsapp_message_media.descriptor IS NULL AND excluded.descriptor IS NOT NULL",
        params![
            account_id,
            message.id,
            message.chat_jid,
            info.kind,
            info.mimetype,
            info.file_name,
            file_size,
            if info.is_voice { 1 } else { 0 },
            descriptor,
            at_ms,
            if message.from_me { 1 } else { 0 },
            message.sender_jid,
        ],
    )?;
    Ok(changed > 0)
}

/// One stored message of a chat with its file, if it has one.
pub(crate) fn load_media(
    db: &Connection,
    account_id: &str,
    chat_jid: &str,
    message_id: &str,
) -> rusqlite::Result<Option<StoredMedia>> {
    db.prepare_cached(
        "SELECT w.id, w.chat_jid, w.sender_jid, w.from_me, w.timestamp_ms, w.sender_name,
                COALESCE(m.kind, w.media_type), m.mimetype, m.file_name, m.file_size,
                COALESCE(m.is_voice, w.media_type = 'voice', 0), m.error, m.descriptor, m.local_path
         FROM whatsapp_messages w
         LEFT JOIN whatsapp_message_media m
           ON m.account_id = w.account_id AND m.message_id = w.id AND m.chat_jid = w.chat_jid
         WHERE w.account_id = ?1 AND w.chat_jid = ?2 AND w.id = ?3",
    )?
    .query_row(params![account_id, chat_jid, message_id], |row| {
        Ok(StoredMedia {
            message: MediaMessage {
                id: row.get(0)?,
                chat_jid: row.get(1)?,
                sender_jid: row.get(2)?,
                from_me: row.get::<_, i64>(3)? != 0,
                timestamp_ms: row.get(4)?,
            },
            sender_name: row.get(5)?,
            kind: row.get(6)?,
            mimetype: row.get(7)?,
            file_name: row.get(8)?,
            file_size: row.get(9)?,
            is_voice: row.get::<_, i64>(10)? != 0,
            error: row.get(11)?,
            descriptor: row.get(12)?,
            local_path: row.get(13)?,
        })
    })
    .optional()
}

/// Whether any bot may read this chat. Without one, nothing is downloaded unasked.
fn some_bot_may_read(db: &Connection, account_id: &str, chat_jid: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_bot_grants
                       WHERE account_id = ?1 AND access IN ('read', 'read_draft', 'read_send')
                         AND (?2 = 0 OR allow_groups = 1))",
        params![account_id, if chat_jid.ends_with("@g.us") { 1 } else { 0 }],
        |row| row.get(0),
    )
}

fn extension_for(kind: &str, mimetype: Option<&str>) -> &'static str {
    let base = mimetype
        .and_then(|mime| mime.split(';').next())
        .map(|mime| mime.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match base.as_str() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/3gpp" => "3gp",
        "video/quicktime" => "mov",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/aac" => "aac",
        "audio/amr" => "amr",
        "audio/wav" | "audio/x-wav" => "wav",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/csv" => "csv",
        _ => match kind {
            "image" => "jpg",
            "video" => "mp4",
            "audio" | "voice" => "ogg",
            "sticker" => "webp",
            _ => "bin",
        },
    }
}

/// A file name without folders, spaces or control characters, with an extension, short enough for any disk.
fn safe_file_name(raw: Option<&str>, kind: &str, mimetype: Option<&str>) -> String {
    let base = raw
        .unwrap_or_default()
        .rsplit(|c: char| matches!(c, '/' | '\\'))
        .next()
        .unwrap_or_default();
    let plain: String = base
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let plain = plain.trim_matches(|c: char| matches!(c, '.' | '-' | '_'));
    let (stem, extension) = match plain.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && extension.len() <= 12 => (stem, extension),
        _ => (plain, extension_for(kind, mimetype)),
    };
    let mut stem = if stem.is_empty() { kind.to_owned() } else { stem.to_owned() };
    while stem.len() > MAX_FILE_STEM_BYTES {
        stem.pop();
    }
    format!("{stem}.{extension}")
}

/// `<message id>-<digest>_<name>`. The digest keeps two messages apart whose IDs look alike once cleaned.
fn media_file_name(media: &StoredMedia) -> String {
    let id: String = media
        .message
        .id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(40)
        .collect();
    let id = if id.is_empty() { "message".to_owned() } else { id };
    let hash = digest::digest(
        &digest::SHA256,
        format!("{}\n{}", media.message.chat_jid, media.message.id).as_bytes(),
    );
    let bytes: &[u8] = hash.as_ref();
    let tag: String = bytes[..4].iter().map(|b| format!("{b:02x}")).collect();
    let name = safe_file_name(
        media.file_name.as_deref(),
        media.kind.as_deref().unwrap_or("document"),
        media.mimetype.as_deref(),
    );
    format!("{id}-{tag}_{name}")
}

/// Checks what the worker wrote and returns its size.
fn check_downloaded(path: &Path) -> Result<u64, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| "The downloaded WhatsApp file is missing.".to_owned())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_MEDIA_BYTES {
        return Err("The downloaded WhatsApp file is not usable.".into());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|_| "Could not make the downloaded WhatsApp file private.".to_owned())?;
    Ok(meta.len())
}

pub(super) struct PendingDownload {
    account_id: String,
    message_id: String,
    dest: PathBuf,
    since: Instant,
    waiter: Option<oneshot::Sender<Result<PathBuf, String>>>,
}

impl BridgeManager {
    pub(crate) fn media_dir(&self, account_id: &str) -> PathBuf {
        self.account_dir(account_id).join("media")
    }

    /// A message brought a file: store what is known about it, and download a small recent one right away.
    pub(super) fn ingest_media(
        &self,
        account_id: &str,
        message: &MediaMessage,
        info: &MediaInfo,
        at_ms: i64,
    ) {
        let wanted = {
            let Ok(db) = self.history.db() else { return };
            if !matches!(store_media(&db, account_id, message, info, at_ms), Ok(true)) {
                return;
            }
            let auto = !message.from_me
                && info.file_size.is_some_and(|size| size <= AUTO_DOWNLOAD_BYTES)
                && at_ms.saturating_sub(message.timestamp_ms) <= AUTO_DOWNLOAD_AGE_MS
                && some_bot_may_read(&db, account_id, &message.chat_jid).unwrap_or(false);
            if auto {
                load_media(&db, account_id, &message.chat_jid, &message.id).ok().flatten()
            } else {
                None
            }
        };
        if let Some(media) = wanted
            && media.path().is_none()
        {
            // A failure here costs nothing: the bot can still ask for the file.
            let _ = self.start_download(account_id, &media, false, None);
        }
    }

    /// The local copy of a message's file, downloaded now if there is none. The caller has checked the grant.
    pub(crate) async fn fetch_media(
        &self,
        account_id: &str,
        media: &StoredMedia,
    ) -> Result<PathBuf, String> {
        if let Some(path) = media.path() {
            return Ok(PathBuf::from(path));
        }
        let (tx, rx) = oneshot::channel();
        {
            let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            self.start_download(account_id, media, true, Some(tx))?;
        }
        match tokio::time::timeout(DOWNLOAD_WAIT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("The WhatsApp bridge stopped before the file was downloaded. Try again.".into()),
            Err(_) => Err("The file is still being downloaded. Ask for it again in a minute.".into()),
        }
    }

    /// Hands a download to the worker. The caller holds `lifecycle`: events are handled under it as well.
    fn start_download(
        &self,
        account_id: &str,
        media: &StoredMedia,
        urgent: bool,
        waiter: Option<oneshot::Sender<Result<PathBuf, String>>>,
    ) -> Result<(), String> {
        if media.too_large() {
            return Err(format!(
                "The file is larger than {} MiB and is not downloaded. Open it on the phone.",
                MAX_MEDIA_BYTES / 1024 / 1024
            ));
        }
        let descriptor = media.descriptor().ok_or(
            "SwarmHub has no download details for this file (it arrived before files were supported, or it can be viewed only once). Ask the sender to send it again.",
        )?;
        let commands = {
            let accounts = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = accounts
                .get(account_id)
                .ok_or("WhatsApp account is not connected.")?;
            if rt.state.status != "connected" {
                return Err(format!(
                    "WhatsApp account is {} (must be connected to download files).",
                    rt.state.status
                ));
            }
            rt.commands
                .clone()
                .ok_or("WhatsApp bridge worker is not running.")?
        };
        let dir = self.media_dir(account_id);
        ensure_private_dir(&dir)
            .map_err(|_| "Could not prepare the private WhatsApp media directory.".to_owned())?;
        let dest = dir.join(media_file_name(media));
        let dest_path = dest
            .to_str()
            .ok_or("The WhatsApp media path must be valid UTF-8.")?
            .to_owned();
        let req_id = random_hex_id();
        {
            let mut pending = self.pending_downloads.lock().unwrap_or_else(|e| e.into_inner());
            pending.retain(|_, download| download.since.elapsed() < DOWNLOAD_FORGET);
            pending.insert(
                req_id.clone(),
                PendingDownload {
                    account_id: account_id.to_owned(),
                    message_id: media.message.id.clone(),
                    dest,
                    since: Instant::now(),
                    waiter,
                },
            );
        }
        let message = &media.message;
        let participant = (message.chat_jid.ends_with("@g.us")
            && !message.from_me
            && !message.sender_jid.is_empty())
        .then(|| message.sender_jid.clone());
        let sent = commands.send(WorkerCommand::DownloadMedia {
            req_id: req_id.clone(),
            chat_jid: message.chat_jid.clone(),
            message_id: message.id.clone(),
            from_me: message.from_me,
            participant,
            descriptor,
            dest_path,
            max_bytes: MAX_MEDIA_BYTES,
            urgent,
        });
        if sent.is_err() {
            let mut pending = self.pending_downloads.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(&req_id);
            return Err("WhatsApp bridge worker closed before the download started.".into());
        }
        Ok(())
    }

    /// Drops in-flight downloads for an account whose worker stopped or disconnected so waiters
    /// fail fast instead of waiting out `DOWNLOAD_WAIT`.
    pub(super) fn fail_pending_downloads(&self, account_id: &str) {
        let mut pending = self.pending_downloads.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|_, download| download.account_id != account_id);
    }

    /// The worker finished a download. Only a request of this account counts, at the path chosen here.
    pub(super) fn finish_download(
        &self,
        account_id: &str,
        req_id: &str,
        ok: bool,
        descriptor: Option<MediaDescriptor>,
        error: Option<String>,
        at_ms: i64,
    ) {
        let download = {
            let mut pending = self.pending_downloads.lock().unwrap_or_else(|e| e.into_inner());
            if !pending.get(req_id).is_some_and(|download| download.account_id == account_id) {
                return;
            }
            pending.remove(req_id)
        };
        let Some(PendingDownload { message_id, dest, waiter, .. }) = download else {
            return;
        };
        let outcome = if ok {
            check_downloaded(&dest)
        } else {
            Err(error
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or_else(|| "WhatsApp file download failed.".to_owned()))
        };
        if let Ok(db) = self.history.db() {
            let saved = match &outcome {
                Ok(size) => db.execute(
                    "UPDATE whatsapp_message_media
                     SET local_path = ?3, file_size = ?4, downloaded_ms = ?5, updated_ms = ?5, error = NULL,
                         descriptor = COALESCE(?6, descriptor)
                     WHERE account_id = ?1 AND message_id = ?2",
                    params![
                        account_id,
                        message_id,
                        dest.to_str(),
                        i64::try_from(*size).unwrap_or(i64::MAX),
                        at_ms,
                        descriptor
                            .and_then(MediaDescriptor::checked)
                            .and_then(|fresh| serde_json::to_string(&fresh).ok()),
                    ],
                ),
                Err(reason) => db.execute(
                    "UPDATE whatsapp_message_media SET error = ?3, updated_ms = ?4
                     WHERE account_id = ?1 AND message_id = ?2",
                    params![account_id, message_id, reason, at_ms],
                ),
            };
            if saved.is_err() {
                eprintln!("[whatsapp] warning: could not save the download result of a message file");
            }
        }
        if let Some(waiter) = waiter {
            let _ = waiter.send(outcome.map(|_| dest));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        history::History,
        whatsapp_bridge::{
            IngestMessage, WorkerEvent, delete_account_rows_in_tx, mock::MockTransportFactory,
            upsert_message_row,
        },
    };

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const CHAT: &str = "15550300002@s.whatsapp.net";

    fn descriptor(direct_path: &str) -> MediaDescriptor {
        MediaDescriptor {
            message_type: "imageMessage".into(),
            url: None,
            direct_path: Some(direct_path.into()),
            media_key: KEY.into(),
            file_sha256: None,
            file_enc_sha256: None,
            file_length: Some(9),
            mimetype: Some("image/jpeg".into()),
        }
    }

    fn info(direct_path: &str) -> MediaInfo {
        MediaInfo {
            kind: "image".into(),
            mimetype: Some("image/jpeg".into()),
            file_name: None,
            file_size: Some(9),
            is_voice: false,
            descriptor: Some(descriptor(direct_path)),
        }
    }

    fn message(id: &str, chat: &str, sender: &str) -> MediaMessage {
        MediaMessage {
            id: id.into(),
            chat_jid: chat.into(),
            sender_jid: sender.into(),
            from_me: false,
            timestamp_ms: 2_000,
        }
    }

    fn history_with_message(id: &str) -> (tempfile::TempDir, History) {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO whatsapp_accounts
                    (id, label, status, enabled, ingest_groups, self_chat_drafts, created_ms, updated_ms)
                 VALUES ('acct', 'Personal', 'connected', 1, 1, 1, 1000, 1000)",
                [],
            )
            .unwrap();
            let stored = IngestMessage {
                id: id.into(),
                chat_jid: CHAT.into(),
                chat_name: None,
                is_group: false,
                sender_jid: CHAT.into(),
                sender_name: "Alex".into(),
                from_me: false,
                body: String::new(),
                media_type: Some("image".into()),
                timestamp_ms: 2_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            };
            assert!(upsert_message_row(&db, "acct", &stored, false).unwrap());
        }
        (dir, history)
    }

    #[test]
    fn worker_media_lines_are_parsed() {
        let line = format!(
            r#"{{"type":"media","message_id":"M1","chat_jid":"{CHAT}","sender_jid":"{CHAT}","from_me":false,"timestamp_ms":5,
                "media":{{"kind":"voice","mimetype":"audio/ogg; codecs=opus","file_name":null,"file_size":2048,"is_voice":true,
                "descriptor":{{"message_type":"audioMessage","url":"https://mmg.whatsapp.net/v/x","direct_path":"/v/x",
                "media_key":"{KEY}","file_sha256":"{KEY}","file_enc_sha256":"{KEY}","file_length":2048,"mimetype":"audio/ogg"}}}}}}"#
        );
        let WorkerEvent::Media { message_id, media, .. } = serde_json::from_str(&line).unwrap() else {
            panic!("expected a media event");
        };
        assert_eq!(message_id, "M1");
        assert_eq!((media.kind.as_str(), media.is_voice, media.file_size), ("voice", true, Some(2048)));
        let checked = media.descriptor.unwrap().checked().unwrap();
        assert_eq!(checked.media_key, KEY);
        assert_eq!(checked.file_sha256.as_deref(), Some(KEY));

        // A view-once file comes without download details. A result may carry more fields than are used.
        let once: WorkerEvent = serde_json::from_str(
            r#"{"type":"media","message_id":"M2","chat_jid":"c","media":{"kind":"image","descriptor":null}}"#,
        )
        .unwrap();
        assert!(matches!(once, WorkerEvent::Media { media: MediaInfo { descriptor: None, .. }, .. }));
        let done: WorkerEvent = serde_json::from_str(
            r#"{"type":"media_result","req_id":"r","message_id":"M1","ok":false,"file_size":null,"descriptor":null,"error":"gone"}"#,
        )
        .unwrap();
        assert!(matches!(done, WorkerEvent::MediaResult { ok: false, error: Some(ref e), .. } if e == "gone"));
    }

    #[test]
    fn download_details_only_point_at_whatsapp() {
        assert!(descriptor("/v/t62/x").checked().is_some());
        // "https://mmg.whatsapp.net" + "@evil.example/x" would name another host.
        assert!(descriptor("@evil.example/x").checked().is_none());
        let mut foreign = descriptor("/v/x");
        foreign.url = Some("https://mmg.whatsapp.net.evil.example/x".into());
        assert_eq!(foreign.checked().unwrap().url, None);
        for (field, bad) in [("type", "locationMessage"), ("key", "not base64!"), ("key", "")] {
            let mut wrong = descriptor("/v/x");
            if field == "type" {
                wrong.message_type = bad.into();
            } else {
                wrong.media_key = bad.into();
            }
            assert!(wrong.checked().is_none(), "{field}={bad}");
        }
    }

    #[test]
    fn file_names_are_safe_and_distinct() {
        let name = |raw: Option<&str>, kind: &str, mime: Option<&str>| safe_file_name(raw, kind, mime);
        assert_eq!(name(Some("Umowa żółta.pdf"), "document", None), "Umowa_żółta.pdf");
        assert_eq!(name(Some("../../.ssh/id_rsa"), "document", Some("text/plain")), "id_rsa.txt");
        assert_eq!(name(Some("..\\..\\evil name.exe"), "document", None), "evil_name.exe");
        assert_eq!(name(Some("..."), "document", Some("application/pdf")), "document.pdf");
        assert_eq!(name(None, "voice", Some("audio/ogg; codecs=opus")), "voice.ogg");
        assert_eq!(name(None, "image", None), "image.jpg");
        let long = name(Some(&format!("{}.pdf", "ż".repeat(400))), "document", None);
        assert!(long.len() <= MAX_FILE_STEM_BYTES + 4 && long.ends_with(".pdf"), "{long}");

        let stored = |id: &str| StoredMedia {
            message: message(id, CHAT, CHAT),
            sender_name: String::new(),
            kind: Some("image".into()),
            mimetype: Some("image/png".into()),
            file_name: None,
            file_size: None,
            is_voice: false,
            error: None,
            descriptor: None,
            local_path: None,
        };
        let (plain, dotted) = (media_file_name(&stored("3EB0AB")), media_file_name(&stored("3EB0/../AB")));
        assert!(plain.starts_with("3EB0AB-") && plain.ends_with("_image.png"), "{plain}");
        assert!(!dotted.contains('/') && !dotted.contains(".."), "{dotted}");
        assert_ne!(plain, dotted);
    }

    #[test]
    fn another_message_with_the_same_id_cannot_replace_a_file() {
        let (_dir, history) = history_with_message("DUP");
        let db = history.db().unwrap();
        let other = "15550300009@s.whatsapp.net";
        // Same ID in another chat, by another sender, and for a message that was never stored.
        assert!(!store_media(&db, "acct", &message("DUP", other, other), &info("/evil"), 1).unwrap());
        assert!(!store_media(&db, "acct", &message("DUP", CHAT, other), &info("/evil"), 1).unwrap());
        assert!(!store_media(&db, "acct", &message("NEW", CHAT, CHAT), &info("/evil"), 1).unwrap());

        // Known without download details first (as after a send), then completed once, then fixed.
        let mut bare = info("/v/1");
        bare.descriptor = None;
        assert!(store_media(&db, "acct", &message("DUP", CHAT, CHAT), &bare, 2).unwrap());
        assert_eq!(load_media(&db, "acct", CHAT, "DUP").unwrap().unwrap().state(), "unavailable");
        assert!(store_media(&db, "acct", &message("DUP", CHAT, CHAT), &info("/v/1"), 3).unwrap());
        assert!(!store_media(&db, "acct", &message("DUP", CHAT, CHAT), &info("/v/2"), 4).unwrap());
        let stored = load_media(&db, "acct", CHAT, "DUP").unwrap().unwrap();
        assert_eq!(stored.state(), "available");
        assert_eq!(stored.descriptor().unwrap().direct_path.as_deref(), Some("/v/1"));
        assert!(!format!("{:?}", stored.fields()).contains(KEY));

        let mut huge = info("/v/1");
        huge.file_size = Some(MAX_MEDIA_BYTES + 1);
        db.execute("DELETE FROM whatsapp_message_media", []).unwrap();
        store_media(&db, "acct", &message("DUP", CHAT, CHAT), &huge, 5).unwrap();
        assert_eq!(load_media(&db, "acct", CHAT, "DUP").unwrap().unwrap().state(), "too_large");
    }

    #[test]
    fn files_are_deleted_with_their_account() {
        let (_dir, history) = history_with_message("M1");
        let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        let file = bridge.media_dir("acct").join("M1.jpg");
        ensure_private_dir(&bridge.media_dir("acct")).unwrap();
        fs::write(&file, b"jpeg").unwrap();
        {
            let mut db = history.db().unwrap();
            store_media(&db, "acct", &message("M1", CHAT, CHAT), &info("/v/1"), 1).unwrap();
            let tx = db.transaction().unwrap();
            assert!(delete_account_rows_in_tx(&tx, "acct", 2, "gone").unwrap());
            tx.commit().unwrap();
            let left: i64 = db
                .query_row("SELECT COUNT(*) FROM whatsapp_message_media", [], |r| r.get(0))
                .unwrap();
            assert_eq!(left, 0);
        }
        bridge.remove_auth_dir_and_empty_parent("acct").unwrap();
        assert!(!file.exists() && !bridge.account_dir("acct").exists());
    }

    #[test]
    fn protocol_relative_direct_paths_are_rejected() {
        for bad in ["//evil.example/x", "/\\evil.example/x", "evil.example/x", ""] {
            assert!(descriptor(bad).checked().is_none(), "expected rejection for {bad:?}");
        }
        assert!(descriptor("/v/t62/ok").checked().is_some());
    }

    #[test]
    fn fail_pending_downloads_drains_account_and_wakes_waiter() {
        let (_dir, history) = history_with_message("M1");
        let bridge = BridgeManager::with_factory(history, MockTransportFactory::new());
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        {
            let mut pending = bridge.pending_downloads.lock().unwrap();
            pending.insert(
                "r1".into(),
                PendingDownload {
                    account_id: "acct-a".into(),
                    message_id: "M1".into(),
                    dest: PathBuf::from("/tmp/m1"),
                    since: Instant::now(),
                    waiter: Some(tx1),
                },
            );
            pending.insert(
                "r2".into(),
                PendingDownload {
                    account_id: "acct-b".into(),
                    message_id: "M2".into(),
                    dest: PathBuf::from("/tmp/m2"),
                    since: Instant::now(),
                    waiter: Some(tx2),
                },
            );
        }
        bridge.fail_pending_downloads("acct-a");
        assert!(rx1.try_recv().is_err(), "acct-a waiter should be dropped immediately");
        assert!(matches!(rx2.try_recv(), Err(oneshot::error::TryRecvError::Empty)), "acct-b waiter must stay open");
        let pending = bridge.pending_downloads.lock().unwrap();
        assert!(!pending.contains_key("r1"));
        assert!(pending.contains_key("r2"));
    }
}
