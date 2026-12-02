//! Zero-token email triggers over IMAP.
//!
//! On each check the engine signs in to the mailbox over TLS, opens it read-only (`EXAMINE`),
//! and asks for messages with a UID above the last one it saw. Nothing is marked read, moved or
//! deleted. The first successful check only records where the mailbox is, so mail that is
//! already there counts as seen. Each new message that passes the sender, subject and
//! authentication filters wakes the owning bot once, with its sender, subject, date and a short
//! plain-text excerpt.
//!
//! The password (for Gmail, iCloud, Outlook and Fastmail an app password) is read from the
//! Vault entry named in the config at check time; the config itself holds no secret. The entry
//! must be named `imap <host>` or `imap <host> <label>`: the person names the server when they
//! save the password, so a trigger (which a bot can create) can never send a Vault secret to
//! another host, and no other kind of secret can be used. The
//! last-seen position (`{"v": UIDVALIDITY, "u": last UID}`) is kept in the trigger's `etag`.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

/// New messages handled per check; the rest wait for the next check, oldest first.
const MAX_PER_CHECK: usize = 20;
/// Bytes of each message body fetched for the excerpt.
const BODY_PEEK: usize = 6_000;
const EXCERPT_CHARS: usize = 1_500;
/// One IMAP response line or literal larger than this ends the check.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

fn default_port() -> u16 {
    993
}
fn default_mailbox() -> String {
    "INBOX".into()
}
fn yes() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmailConfig {
    /// IMAP server, e.g. `imap.gmail.com`. TLS from the first byte (IMAPS).
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub username: String,
    /// Vault entry holding the password or app password, named `imap <host>` or
    /// `imap <host> <label>` (e.g. `imap imap.gmail.com work`).
    pub password_entry: String,
    #[serde(default = "default_mailbox")]
    pub mailbox: String,
    /// Allowed senders: `ana@example.com`, `*@example.com`, or `*` for anyone. Empty means anyone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<String>,
    /// Only messages whose subject contains this text (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_contains: Option<String>,
    /// Skip mail unless the receiving server's `Authentication-Results` show DMARC, DKIM or SPF
    /// passing (and DMARC not failing). Turn off only for servers that do not add that header.
    #[serde(default = "yes")]
    pub require_authenticated: bool,
}

fn plain_line(text: &str) -> bool {
    !text.chars().any(|c| c.is_control())
}

pub(crate) fn validate_config(cfg: &EmailConfig) -> Result<(), String> {
    let host_ok = !cfg.host.is_empty()
        && cfg.host.len() <= 253
        && cfg
            .host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b));
    if !host_ok {
        return Err("host must be an IMAP server name such as imap.gmail.com.".into());
    }
    if cfg.port == 0 {
        return Err("port must be 1 to 65535 (IMAPS is 993).".into());
    }
    if cfg.username.trim().is_empty() || cfg.username.len() > 254 || !plain_line(&cfg.username) {
        return Err("username must be 1 to 254 plain characters.".into());
    }
    if !crate::vault::valid_name(&cfg.password_entry) || !entry_matches_host(&cfg.password_entry, &cfg.host) {
        return Err(format!(
            "password_entry must name a Vault entry called `imap {host}` or `imap {host} <label>`, so the password can only be sent to {host}.",
            host = cfg.host
        ));
    }
    if cfg.mailbox.trim().is_empty()
        || cfg.mailbox.len() > 100
        || !plain_line(&cfg.mailbox)
        || cfg.mailbox.contains('"')
        || cfg.mailbox.contains('\\')
    {
        return Err("mailbox must be a folder name such as INBOX.".into());
    }
    if cfg.from.len() > 50 {
        return Err("List at most 50 senders.".into());
    }
    for sender in &cfg.from {
        let sender = sender.trim();
        let ok = sender == "*"
            || sender
                .strip_prefix("*@")
                .is_some_and(|domain| !domain.is_empty() && !domain.contains('@'))
            || sender.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty() && !domain.is_empty() && !domain.contains('@')
            });
        if !ok || sender.len() > 254 || !plain_line(sender) || sender.contains(' ') {
            return Err(format!(
                "Sender `{sender}` must be an address, `*@domain`, or `*`."
            ));
        }
    }
    if let Some(subject) = &cfg.subject_contains
        && (subject.trim().is_empty() || subject.chars().count() > 200 || !plain_line(subject))
    {
        return Err("subject_contains must be 1 to 200 plain characters.".into());
    }
    Ok(())
}

/// The Vault entry was saved for this host: `imap <host>` or `imap <host> <label>`.
pub(crate) fn entry_matches_host(entry: &str, host: &str) -> bool {
    let Some(rest) = entry.strip_prefix("imap ") else {
        return false;
    };
    let named = rest.split(' ').next().unwrap_or("");
    !host.is_empty() && named.eq_ignore_ascii_case(host)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Position {
    /// UIDVALIDITY: when it changes, the server renumbered the mailbox.
    pub v: u64,
    /// Highest UID already seen.
    pub u: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mail {
    pub uid: u64,
    pub from_address: String,
    pub from_name: String,
    pub subject: String,
    pub date: String,
    pub message_id: String,
    pub excerpt: String,
    pub authenticated: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EmailOutcome {
    Baseline { state: String },
    Unchanged { state: String },
    /// New mail that passed the filters (possibly none passed; the position still moves on).
    Arrived { state: String, mails: Vec<Mail> },
    Failed { error: String, sign_in: bool },
}

#[derive(Debug)]
pub(crate) enum ImapError {
    /// The server refused the credentials: retrying will not help.
    SignIn(String),
    Other(String),
}

impl From<std::io::Error> for ImapError {
    fn from(error: std::io::Error) -> Self {
        Self::Other(error.to_string())
    }
}

/// Connects over TLS and runs one check.
pub(crate) async fn check(cfg: &EmailConfig, password: &str, previous: Option<&str>) -> EmailOutcome {
    let session = async {
        let tcp = tokio::net::TcpStream::connect((cfg.host.as_str(), cfg.port)).await?;
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let tls = tokio_rustls::rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| ImapError::Other(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from(cfg.host.clone())
            .map_err(|_| ImapError::Other("Invalid server name.".into()))?;
        let stream = tokio_rustls::TlsConnector::from(Arc::new(tls))
            .connect(name, tcp)
            .await?;
        run(stream, cfg, password, previous).await
    };
    match tokio::time::timeout(Duration::from_secs(120), session).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(ImapError::SignIn(error))) => EmailOutcome::Failed { error, sign_in: true },
        Ok(Err(ImapError::Other(error))) => EmailOutcome::Failed { error, sign_in: false },
        Err(_) => EmailOutcome::Failed {
            error: "The mail server did not answer in time.".into(),
            sign_in: false,
        },
    }
}

/// One check over an established connection (TLS in production, an in-memory pipe in tests).
pub(crate) async fn run<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    cfg: &EmailConfig,
    password: &str,
    previous: Option<&str>,
) -> Result<EmailOutcome, ImapError> {
    let mut imap = Imap::new(stream);
    let greeting = imap.line().await?;
    if !greeting.starts_with(b"* OK") && !greeting.starts_with(b"* PREAUTH") {
        return Err(ImapError::Other("The server did not greet as IMAP.".into()));
    }
    if !greeting.starts_with(b"* PREAUTH") {
        let login = format!("LOGIN {} {}", quoted(&cfg.username)?, quoted(password)?);
        let (ok, _, status) = imap.command(&login).await?;
        if !ok {
            return Err(ImapError::SignIn(format!(
                "The mail server refused the sign-in: {}",
                String::from_utf8_lossy(&status).trim()
            )));
        }
    }
    let (ok, untagged, status) = imap.command(&format!("EXAMINE {}", quoted(&cfg.mailbox)?)).await?;
    if !ok {
        return Err(ImapError::Other(format!(
            "Could not open {}: {}",
            cfg.mailbox,
            String::from_utf8_lossy(&status).trim()
        )));
    }
    let lines: Vec<Vec<u8>> = untagged.iter().map(|item| item.flat()).collect();
    let validity = lines
        .iter()
        .find_map(|line| bracket_number(line, b"[UIDVALIDITY "))
        .unwrap_or(0);
    let previous: Option<Position> = previous.and_then(|p| serde_json::from_str(p).ok());
    let outcome = match previous {
        Some(prev) if prev.v == validity => {
            let found = imap.search(&format!("UID SEARCH UID {}:*", prev.u + 1)).await?;
            let mut fresh: Vec<u64> = found.into_iter().filter(|uid| *uid > prev.u).collect();
            fresh.sort_unstable();
            fresh.truncate(MAX_PER_CHECK);
            match fresh.last() {
                None => EmailOutcome::Unchanged { state: position(validity, prev.u) },
                Some(&last) => {
                    let mails = imap.fetch(&fresh).await?;
                    EmailOutcome::Arrived {
                        state: position(validity, last),
                        mails: mails.into_iter().filter(|mail| passes(cfg, mail)).collect(),
                    }
                }
            }
        }
        // First check, or the server renumbered the mailbox: start from what is there now.
        _ => {
            let next = lines.iter().find_map(|line| bracket_number(line, b"[UIDNEXT "));
            let last = match next {
                Some(next) => next.saturating_sub(1),
                None => imap.search("UID SEARCH ALL").await?.into_iter().max().unwrap_or(0),
            };
            EmailOutcome::Baseline { state: position(validity, last) }
        }
    };
    let _ = imap.command("LOGOUT").await;
    Ok(outcome)
}

fn position(v: u64, u: u64) -> String {
    serde_json::to_string(&Position { v, u }).unwrap_or_default()
}

fn quoted(text: &str) -> Result<String, ImapError> {
    if text.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err(ImapError::SignIn("Names and passwords cannot contain line breaks.".into()));
    }
    Ok(format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"")))
}

fn bracket_number(line: &[u8], marker: &[u8]) -> Option<u64> {
    let at = line.windows(marker.len()).position(|w| w.eq_ignore_ascii_case(marker))? + marker.len();
    let digits: String = line[at..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .map(|b| *b as char)
        .collect();
    digits.parse().ok()
}

/// One untagged response: text interleaved with literals, in order.
#[derive(Debug, Default)]
struct Response {
    parts: Vec<Part>,
}

#[derive(Debug)]
enum Part {
    Text(Vec<u8>),
    Literal(Vec<u8>),
}

impl Response {
    fn flat(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for part in &self.parts {
            if let Part::Text(text) = part {
                out.extend_from_slice(text);
            }
        }
        out
    }
}

struct Imap<S> {
    io: BufReader<S>,
    tag: u32,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Imap<S> {
    fn new(stream: S) -> Self {
        Self { io: BufReader::new(stream), tag: 0 }
    }

    async fn line(&mut self) -> Result<Vec<u8>, ImapError> {
        let mut line = Vec::new();
        let read = tokio::time::timeout(IO_TIMEOUT, async {
            (&mut self.io)
                .take(MAX_RESPONSE_BYTES as u64)
                .read_until(b'\n', &mut line)
                .await
        })
        .await
        .map_err(|_| ImapError::Other("The mail server stopped answering.".into()))??;
        if read == 0 {
            return Err(ImapError::Other("The mail server closed the connection.".into()));
        }
        if !line.ends_with(b"\n") {
            return Err(ImapError::Other("The mail server sent an oversized response.".into()));
        }
        while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            line.pop();
        }
        Ok(line)
    }

    /// Sends a tagged command and collects untagged responses (with literals) until its tagged
    /// status. Returns `(ok, untagged, status line)`.
    async fn command(&mut self, command: &str) -> Result<(bool, Vec<Response>, Vec<u8>), ImapError> {
        self.tag += 1;
        let tag = format!("s{}", self.tag);
        let stream = self.io.get_mut();
        stream.write_all(format!("{tag} {command}\r\n").as_bytes()).await?;
        stream.flush().await?;
        let mut untagged = Vec::new();
        let mut current: Option<Response> = None;
        loop {
            let line = self.line().await?;
            if let Some(literal) = literal_size(&line) {
                if literal > MAX_RESPONSE_BYTES {
                    return Err(ImapError::Other("The mail server sent an oversized message.".into()));
                }
                let mut bytes = vec![0; literal];
                tokio::time::timeout(IO_TIMEOUT, self.io.read_exact(&mut bytes))
                    .await
                    .map_err(|_| ImapError::Other("The mail server stopped answering.".into()))??;
                let response = current.get_or_insert_with(Response::default);
                response.parts.push(Part::Text(line));
                response.parts.push(Part::Literal(bytes));
                continue;
            }
            if let Some(mut response) = current.take() {
                // The rest of a response that carried literals.
                response.parts.push(Part::Text(line));
                untagged.push(response);
                continue;
            }
            if line.starts_with(tag.as_bytes()) && line.get(tag.len()) == Some(&b' ') {
                let status = line[tag.len() + 1..].to_vec();
                return Ok((status.starts_with(b"OK"), untagged, status));
            }
            untagged.push(Response { parts: vec![Part::Text(line)] });
        }
    }

    async fn search(&mut self, command: &str) -> Result<Vec<u64>, ImapError> {
        let (ok, untagged, status) = self.command(command).await?;
        if !ok {
            return Err(ImapError::Other(format!(
                "Search failed: {}",
                String::from_utf8_lossy(&status).trim()
            )));
        }
        Ok(untagged
            .iter()
            .map(Response::flat)
            .filter_map(|line| {
                line.strip_prefix(b"* SEARCH")
                    .map(|rest| String::from_utf8_lossy(rest).into_owned())
            })
            .flat_map(|rest| {
                rest.split_whitespace()
                    .filter_map(|n| n.parse::<u64>().ok())
                    .collect::<Vec<_>>()
            })
            .collect())
    }

    async fn fetch(&mut self, uids: &[u64]) -> Result<Vec<Mail>, ImapError> {
        let set: Vec<String> = uids.iter().map(u64::to_string).collect();
        let command = format!(
            "UID FETCH {} (UID BODY.PEEK[HEADER.FIELDS (FROM SUBJECT DATE MESSAGE-ID AUTHENTICATION-RESULTS CONTENT-TYPE CONTENT-TRANSFER-ENCODING)] BODY.PEEK[TEXT]<0.{BODY_PEEK}>)",
            set.join(",")
        );
        let (ok, untagged, status) = self.command(&command).await?;
        if !ok {
            return Err(ImapError::Other(format!(
                "Fetching new mail failed: {}",
                String::from_utf8_lossy(&status).trim()
            )));
        }
        let mut mails: Vec<Mail> = untagged.iter().filter_map(parse_fetch).collect();
        mails.sort_by_key(|mail| mail.uid);
        Ok(mails)
    }
}

fn literal_size(line: &[u8]) -> Option<usize> {
    let open = line.strip_suffix(b"}")?;
    let start = open.iter().rposition(|b| *b == b'{')?;
    std::str::from_utf8(&open[start + 1..]).ok()?.parse().ok()
}

fn parse_fetch(response: &Response) -> Option<Mail> {
    let first = match response.parts.first()? {
        Part::Text(text) => text,
        Part::Literal(_) => return None,
    };
    let upper = String::from_utf8_lossy(first).to_ascii_uppercase();
    if !upper.starts_with("* ") || !upper.contains(" FETCH ") {
        return None;
    }
    let mut header = Vec::new();
    let mut text = Vec::new();
    let mut uid = None;
    let mut last_text = String::new();
    for part in &response.parts {
        match part {
            Part::Text(bytes) => {
                last_text = String::from_utf8_lossy(bytes).to_ascii_uppercase();
                if uid.is_none() {
                    uid = uid_in(&last_text);
                }
            }
            Part::Literal(bytes) => {
                if last_text.contains("HEADER") {
                    header = bytes.clone();
                } else if last_text.contains("TEXT]") {
                    text = bytes.clone();
                }
            }
        }
    }
    let uid = uid?;
    let headers = parse_headers(&String::from_utf8_lossy(&header));
    let get = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    };
    // The address comes from the raw header; only the display name is decoded, so an encoded
    // word can never supply or change the address. Two From headers count as no sender.
    let from_count = headers.iter().filter(|(key, _)| key.eq_ignore_ascii_case("from")).count();
    let (raw_name, from_address) = if from_count == 1 {
        split_address(&get("from"))
    } else {
        (String::new(), String::new())
    };
    let from_name = decode_words(&raw_name);
    Some(Mail {
        uid,
        from_name,
        subject: short(&decode_words(&get("subject")), 300),
        date: short(&get("date"), 80),
        message_id: short(get("message-id").trim(), 300),
        excerpt: excerpt(&get("content-type"), &get("content-transfer-encoding"), &text),
        authenticated: authentication(&headers, &from_address),
        from_address,
    })
}

fn uid_in(upper: &str) -> Option<u64> {
    let at = upper.find("UID ")? + 4;
    upper[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn short(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(limit).collect();
    if collapsed.chars().count() > limit {
        out.push('…');
    }
    out
}

/// RFC 5322 header block into (name, unfolded value) pairs.
pub(crate) fn parse_headers(block: &str) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in block.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    headers
}

/// A single `Name <addr>` or `addr` mailbox into (name, lowercase address). The address is
/// empty unless the header holds exactly one plain mailbox: no list, no group, one `<…>` at the
/// end, exactly one `@` with a non-empty local part and a domain of letters, digits, `.` and
/// `-`. Sender filters never match an empty address.
pub(crate) fn split_address(from: &str) -> (String, String) {
    let from = from.trim();
    // Commas, semicolons and colons outside a quoted display name mean a list or a group.
    let mut quoted = false;
    let mut escaped = false;
    for c in from.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' | ';' | ':' if !quoted => return (String::new(), String::new()),
            _ => {}
        }
    }
    let (name, address) = if from.ends_with('>') {
        let Some(open) = from.rfind('<') else {
            return (String::new(), String::new());
        };
        let name = from[..open].trim().trim_matches('"').trim();
        if name.contains(['<', '>']) {
            return (String::new(), String::new());
        }
        (name.to_owned(), &from[open + 1..from.len() - 1])
    } else if from.contains(['<', '>', ' ']) {
        return (String::new(), String::new());
    } else {
        (String::new(), from)
    };
    let address = address.trim().to_ascii_lowercase();
    let valid = address.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && !local.contains(['<', '>', ' ', '"'])
            && !domain.is_empty()
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && domain
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
    }) && address.matches('@').count() == 1;
    if valid { (name, address) } else { (name, String::new()) }
}

/// Whether the receiving server vouched for the From address.
///
/// Only the topmost `Authentication-Results` header counts: the receiving server adds it last,
/// and anything below it may have been written by the sender. Its results are read one by one:
/// `dmarc=pass` passes; otherwise `dkim=pass` whose signing domain (`header.d`) or `spf=pass`
/// whose envelope sender (`smtp.mailfrom`) is aligned with the From domain passes; `dmarc=fail`
/// always fails. Some(false) when nothing passes, None when there is no such header.
pub(crate) fn authentication(headers: &[(String, String)], from_address: &str) -> Option<bool> {
    let top = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("authentication-results"))
        .map(|(_, value)| without_comments(&value.to_ascii_lowercase()))?;
    let from_domain = from_address.rsplit_once('@').map_or("", |(_, d)| d).to_owned();
    let aligned = |domain: &str| {
        let domain = domain.trim().trim_matches(['<', '>', '"', '\'']);
        let domain = domain.rsplit_once('@').map_or(domain, |(_, d)| d);
        !domain.is_empty()
            && !from_domain.is_empty()
            && (from_domain == domain || from_domain.ends_with(&format!(".{domain}")))
    };
    let mut verdict = false;
    // The first `;`-separated part is the receiving server's id (and optional version).
    for result in top.split(';').skip(1) {
        let mut tokens = result.split_whitespace();
        let Some((method, outcome)) = tokens.next().and_then(|t| t.split_once('=')) else {
            continue;
        };
        let property = |name: &str| {
            result
                .split_whitespace()
                .find_map(|t| t.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')))
                .unwrap_or("")
        };
        match (method, outcome) {
            ("dmarc", "fail") => return Some(false),
            // DMARC must have judged this message's From domain.
            ("dmarc", "pass") if !from_domain.is_empty() && property("header.from") == from_domain => {
                verdict = true;
            }
            ("dkim", "pass") if aligned(property("header.d")) || aligned(property("header.i")) => {
                verdict = true;
            }
            ("spf", "pass") if aligned(property("smtp.mailfrom")) => verdict = true,
            _ => {}
        }
    }
    Some(verdict)
}

/// Drops RFC 5322 comments `( … )` (nested, with backslash escapes) and quoted strings, so text
/// a sender may have influenced inside them is never read as a result or property.
fn without_comments(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for c in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if depth > 0 || quoted => escaped = true,
            '"' if depth == 0 => {
                quoted = !quoted;
                out.push(' ');
            }
            '(' if !quoted => depth += 1,
            ')' if !quoted && depth > 0 => {
                depth -= 1;
                out.push(' ');
            }
            _ if depth > 0 || quoted => {}
            _ => out.push(c),
        }
    }
    out
}

pub(crate) fn passes(cfg: &EmailConfig, mail: &Mail) -> bool {
    if cfg.require_authenticated && mail.authenticated != Some(true) {
        return false;
    }
    let domain = mail.from_address.split_once('@').map(|(_, d)| d);
    let sender_ok = cfg.from.is_empty()
        || (!mail.from_address.is_empty()
            && cfg.from.iter().any(|allowed| {
                let allowed = allowed.trim().to_ascii_lowercase();
                allowed == "*"
                    || allowed
                        .strip_prefix("*@")
                        .is_some_and(|allowed_domain| domain == Some(allowed_domain))
                    || allowed == mail.from_address
            }));
    let subject_ok = cfg.subject_contains.as_deref().is_none_or(|needle| {
        mail.subject
            .to_lowercase()
            .contains(&needle.trim().to_lowercase())
    });
    sender_ok && subject_ok
}

/// RFC 2047 encoded words (`=?UTF-8?B?...?=`, `=?iso-8859-1?Q?...?=`).
pub(crate) fn decode_words(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    let mut last_was_word = false;
    while let Some(start) = rest.find("=?") {
        let before = &rest[..start];
        // Whitespace between two encoded words is dropped.
        if !(last_was_word && before.trim().is_empty()) {
            out.push_str(before);
        }
        let word = &rest[start + 2..];
        let decoded = (|| {
            let (charset, word) = word.split_once('?')?;
            let (encoding, word) = word.split_once('?')?;
            let end = word.find("?=")?;
            let bytes = match encoding.to_ascii_uppercase().as_str() {
                "B" => STANDARD.decode(word[..end].trim()).ok()?,
                "Q" => quoted_printable(&word[..end].replace('_', " "), false),
                _ => return None,
            };
            let consumed = charset.len() + encoding.len() + 2 + end + 2;
            Some((charset_text(charset, &bytes), consumed))
        })();
        match decoded {
            Some((text, consumed)) => {
                out.push_str(&text);
                rest = &rest[start + 2 + consumed..];
                last_was_word = true;
            }
            None => {
                out.push_str("=?");
                rest = &rest[start + 2..];
                last_was_word = false;
            }
        }
    }
    out.push_str(rest);
    out
}

fn charset_text(charset: &str, bytes: &[u8]) -> String {
    let charset = charset.split('*').next().unwrap_or(charset).to_ascii_lowercase();
    if matches!(charset.as_str(), "iso-8859-1" | "latin1" | "windows-1252" | "us-ascii" | "ascii")
        && std::str::from_utf8(bytes).is_err()
    {
        bytes.iter().map(|b| *b as char).collect()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn quoted_printable(text: &str, soft_breaks: bool) -> Vec<u8> {
    let text = if soft_breaks {
        text.replace("=\r\n", "").replace("=\n", "")
    } else {
        text.to_owned()
    };
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'='
            && i + 2 < bytes.len()
            && let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn decode_body(encoding: &str, body: &[u8]) -> Vec<u8> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let clean: Vec<u8> = body.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
            // The peek may cut a block short; decode whole blocks only.
            let whole = clean.len() / 4 * 4;
            STANDARD.decode(&clean[..whole]).unwrap_or_default()
        }
        "quoted-printable" => quoted_printable(&String::from_utf8_lossy(body), true),
        _ => body.to_vec(),
    }
}

fn param(content_type: &str, name: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|part| {
        let (key, value) = part.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().trim_matches('"').to_owned())
    })
}

fn strip_html(html: &str) -> String {
    crate::triggers::page_watch::visible_text(html)
}

/// A plain-text excerpt of the (possibly cut-off) body: the first text/plain part of a
/// multipart message, else the first text/html part as text.
pub(crate) fn excerpt(content_type: &str, encoding: &str, body: &[u8]) -> String {
    short(&body_text(content_type, encoding, body, 0).unwrap_or_default(), EXCERPT_CHARS)
}

fn body_text(content_type: &str, encoding: &str, body: &[u8], depth: usize) -> Option<String> {
    let kind = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let charset = param(content_type, "charset").unwrap_or_else(|| "utf-8".into());
    if kind.starts_with("multipart/") {
        if depth > 3 {
            return None;
        }
        let boundary = param(content_type, "boundary")?;
        let raw = String::from_utf8_lossy(body);
        let delimiter = format!("--{boundary}");
        let parts: Vec<&str> = raw.split(delimiter.as_str()).skip(1).collect();
        let mut html = None;
        for part in parts {
            let part = part.trim_start_matches(['\r', '\n']);
            let (head, content) = part
                .split_once("\r\n\r\n")
                .or_else(|| part.split_once("\n\n"))
                .unwrap_or((part, ""));
            let headers = parse_headers(head);
            let get = |name: &str| {
                headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            let part_type = get("content-type");
            let part_kind = part_type.to_ascii_lowercase();
            if part_kind.starts_with("multipart/") {
                if let Some(text) = body_text(&part_type, "", content.as_bytes(), depth + 1) {
                    return Some(text);
                }
            } else if part_kind.is_empty() || part_kind.starts_with("text/plain") {
                return body_text(&part_type, &get("content-transfer-encoding"), content.as_bytes(), depth + 1);
            } else if part_kind.starts_with("text/html") && html.is_none() {
                html = body_text(&part_type, &get("content-transfer-encoding"), content.as_bytes(), depth + 1);
            }
        }
        return html;
    }
    let decoded = charset_text(&charset, &decode_body(encoding, body));
    if kind.starts_with("text/html") {
        Some(strip_html(&decoded))
    } else if kind.is_empty() || kind.starts_with("text/") {
        Some(decoded)
    } else {
        None
    }
}

/// The event for one message that passed the filters.
pub(crate) fn event(cfg: &EmailConfig, state_validity: u64, mail: &Mail) -> (String, String, Value) {
    let identity = if mail.message_id.is_empty() {
        format!("{}:{state_validity}:{}", cfg.mailbox, mail.uid)
    } else {
        mail.message_id.clone()
    };
    let dedupe = format!(
        "email:{}",
        &crate::triggers::webhooks::secret_digest(&identity)[..24]
    );
    let subject = if mail.subject.is_empty() { "(no subject)" } else { &mail.subject };
    let summary = format!("Email from {}: {}", mail.from_address, short(subject, 160));
    let payload = json!({
        "mailbox": cfg.mailbox,
        "from": mail.from_address,
        "from_name": mail.from_name,
        "subject": mail.subject,
        "date": mail.date,
        "excerpt": mail.excerpt,
    });
    (dedupe, summary, payload)
}

pub(crate) fn validity_of(state: &str) -> u64 {
    serde_json::from_str::<Position>(state).map_or(0, |p| p.v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, duplex};

    fn config() -> EmailConfig {
        EmailConfig {
            host: "imap.example.com".into(),
            port: 993,
            username: "me@example.com".into(),
            password_entry: "imap imap.example.com work".into(),
            mailbox: "INBOX".into(),
            from: vec!["*@customer.com".into(), "boss@example.com".into()],
            subject_contains: None,
            require_authenticated: true,
        }
    }

    /// A scripted IMAP server: answers each client line with the next canned reply, checking
    /// the command it got.
    async fn serve(mut server: tokio::io::DuplexStream, script: Vec<(&'static str, String)>) {
        server.write_all(b"* OK IMAP ready\r\n").await.unwrap();
        let mut reader = BufReader::new(server);
        for (expect, reply) in script {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let (tag, command) = line.trim_end().split_once(' ').unwrap();
            assert!(command.starts_with(expect), "expected {expect}, got {command}");
            let reply = reply.replace("TAG", tag);
            reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    }

    fn literal(text: &str) -> String {
        format!("{{{}}}\r\n{text}", text.len())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn first_check_baselines_then_new_filtered_mail_arrives_read_only() {
        let cfg = config();
        // First check: baseline at UIDNEXT-1, opened with EXAMINE (read-only).
        let (client, server) = duplex(64 * 1024);
        let task = tokio::spawn(serve(
            server,
            vec![
                ("LOGIN \"me@example.com\" \"p\\\"w\"", "TAG OK signed in\r\n".into()),
                ("EXAMINE \"INBOX\"", "* 3 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n* OK [UIDNEXT 41] ok\r\nTAG OK [READ-ONLY] done\r\n".into()),
                ("LOGOUT", "* BYE\r\nTAG OK bye\r\n".into()),
            ],
        ));
        let outcome = run(client, &cfg, "p\"w", None).await.unwrap();
        task.await.unwrap();
        let EmailOutcome::Baseline { state } = outcome else { panic!("{outcome:?}") };
        assert_eq!(state, r#"{"v":77,"u":40}"#);

        // Second check: two new messages; one from an allowed sender, one not.
        let header1 = "From: =?UTF-8?B?QW7DoQ==?= <Ana@Customer.com>\r\nSubject: =?utf-8?Q?Refund_please?=\r\nDate: Tue, 1 Dec 2026 10:00:00 +0000\r\nMessage-ID: <m1@customer.com>\r\nAuthentication-Results: mx.example.com; dkim=pass header.d=customer.com; spf=pass; dmarc=pass header.from=customer.com\r\nContent-Type: multipart/alternative; boundary=\"b1\"\r\n\r\n";
        let body1 = "--b1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nMy order =E2=80=94 #123 never arrived.=\r\n Please help.\r\n--b1\r\nContent-Type: text/html\r\n\r\n<p>html</p>\r\n--b1--\r\n";
        let header2 = "From: spam@else.net\r\nSubject: Win\r\nAuthentication-Results: mx; dmarc=pass\r\n\r\n";
        let fetch = format!(
            "* 4 FETCH (UID 41 BODY[HEADER.FIELDS (FROM SUBJECT)] {} BODY[TEXT]<0> {})\r\n* 5 FETCH (UID 42 BODY[HEADER.FIELDS (FROM SUBJECT)] {} BODY[TEXT]<0> {})\r\nTAG OK fetched\r\n",
            literal(header1),
            literal(body1),
            literal(header2),
            literal("hi"),
        );
        let (client, server) = duplex(64 * 1024);
        let task = tokio::spawn(serve(
            server,
            vec![
                ("LOGIN", "TAG OK\r\n".into()),
                ("EXAMINE", "* OK [UIDVALIDITY 77] ok\r\nTAG OK\r\n".into()),
                ("UID SEARCH UID 41:*", "* SEARCH 41 42\r\nTAG OK\r\n".into()),
                ("UID FETCH 41,42 (UID BODY.PEEK[HEADER.FIELDS", fetch),
                ("LOGOUT", "TAG OK\r\n".into()),
            ],
        ));
        let outcome = run(client, &cfg, "pw", Some(&state)).await.unwrap();
        task.await.unwrap();
        let EmailOutcome::Arrived { state, mails } = outcome else { panic!("{outcome:?}") };
        assert_eq!(state, r#"{"v":77,"u":42}"#);
        assert_eq!(mails.len(), 1);
        let mail = &mails[0];
        assert_eq!(mail.from_address, "ana@customer.com");
        assert_eq!(mail.from_name, "Aná");
        assert_eq!(mail.subject, "Refund please");
        assert_eq!(mail.excerpt, "My order — #123 never arrived. Please help.");
        let (dedupe, summary, payload) = event(&cfg, 77, mail);
        assert!(dedupe.starts_with("email:"));
        assert_eq!(summary, "Email from ana@customer.com: Refund please");
        assert_eq!(payload["from_name"], "Aná");

        // Third check: nothing new (servers answer n:* with the last message).
        let (client, server) = duplex(64 * 1024);
        let task = tokio::spawn(serve(
            server,
            vec![
                ("LOGIN", "TAG OK\r\n".into()),
                ("EXAMINE", "* OK [UIDVALIDITY 77] ok\r\nTAG OK\r\n".into()),
                ("UID SEARCH UID 43:*", "* SEARCH 42\r\nTAG OK\r\n".into()),
                ("LOGOUT", "TAG OK\r\n".into()),
            ],
        ));
        let outcome = run(client, &cfg, "pw", Some(&state)).await.unwrap();
        task.await.unwrap();
        assert_eq!(outcome, EmailOutcome::Unchanged { state: r#"{"v":77,"u":42}"#.into() });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refused_sign_in_and_renumbered_mailbox() {
        let cfg = config();
        let (client, server) = duplex(4096);
        let task = tokio::spawn(serve(
            server,
            vec![("LOGIN", "TAG NO [AUTHENTICATIONFAILED] Invalid credentials\r\n".into())],
        ));
        let error = run(client, &cfg, "bad", None).await.unwrap_err();
        task.await.unwrap();
        assert!(matches!(error, ImapError::SignIn(ref why) if why.contains("Invalid credentials")));

        // UIDVALIDITY changed: start over from what is there, report nothing old.
        let (client, server) = duplex(4096);
        let task = tokio::spawn(serve(
            server,
            vec![
                ("LOGIN", "TAG OK\r\n".into()),
                ("EXAMINE", "* OK [UIDVALIDITY 99] ok\r\nTAG OK\r\n".into()),
                ("UID SEARCH ALL", "* SEARCH 1 2 9\r\nTAG OK\r\n".into()),
                ("LOGOUT", "TAG OK\r\n".into()),
            ],
        ));
        let outcome = run(client, &cfg, "pw", Some(r#"{"v":77,"u":42}"#)).await.unwrap();
        task.await.unwrap();
        assert_eq!(outcome, EmailOutcome::Baseline { state: r#"{"v":99,"u":9}"#.into() });
    }

    /// Real TLS and IMAP against a public server with made-up credentials: proves the TLS setup
    /// and the sign-in exchange end in a clean refusal. Needs the network, so it is opt-in.
    #[tokio::test(flavor = "current_thread")]
    #[ignore]
    async fn live_tls_sign_in_is_refused_cleanly() {
        let mut cfg = config();
        cfg.host = "imap.gmail.com".into();
        cfg.username = "nobody.swarmhub.test@gmail.com".into();
        let outcome = check(&cfg, "not-a-real-password", None).await;
        assert!(
            matches!(outcome, EmailOutcome::Failed { sign_in: true, .. }),
            "{outcome:?}"
        );
    }

    #[test]
    fn filters_and_authentication() {
        let mut cfg = config();
        let mut mail = Mail {
            uid: 1,
            from_address: "ana@customer.com".into(),
            from_name: String::new(),
            subject: "Complaint about billing".into(),
            date: String::new(),
            message_id: String::new(),
            excerpt: String::new(),
            authenticated: Some(true),
        };
        assert!(passes(&cfg, &mail));
        mail.authenticated = None;
        assert!(!passes(&cfg, &mail), "no Authentication-Results is not trusted by default");
        cfg.require_authenticated = false;
        assert!(passes(&cfg, &mail));
        mail.from_address = "ana@notcustomer.com".into();
        assert!(!passes(&cfg, &mail), "*@customer.com does not match notcustomer.com");
        cfg.from = vec![];
        cfg.subject_contains = Some("BILLING".into());
        assert!(passes(&cfg, &mail));
        cfg.subject_contains = Some("refund".into());
        assert!(!passes(&cfg, &mail));

        let from = "ana@customer.com";
        let headers = parse_headers("Authentication-Results: mx;\r\n dkim=pass header.d=customer.com;\r\n dmarc=fail\r\n");
        assert_eq!(authentication(&headers, from), Some(false));
        let headers = parse_headers("Authentication-Results: mx; spf=softfail smtp.mailfrom=customer.com\r\n");
        assert_eq!(authentication(&headers, from), Some(false));
        assert_eq!(authentication(&[], from), None);
        // DKIM must be signed by the From domain (or its parent), not any domain.
        let headers = parse_headers("Authentication-Results: mx; dkim=pass header.d=attacker.net\r\n");
        assert_eq!(authentication(&headers, from), Some(false));
        let headers = parse_headers("Authentication-Results: mx; dkim=pass header.d=customer.com\r\n");
        assert_eq!(authentication(&headers, from), Some(true));
        let headers = parse_headers("Authentication-Results: mx; spf=pass smtp.mailfrom=bounce@mail.customer.com\r\n");
        assert_eq!(authentication(&headers, "ana@mail.customer.com"), Some(true));
        // A forged pass lower in the message does not count; only the receiving server's
        // topmost header does.
        let headers = parse_headers(
            "Authentication-Results: mx.example.com; spf=fail smtp.mailfrom=customer.com; dmarc=none\r\nAuthentication-Results: forged; dmarc=pass header.from=customer.com\r\n",
        );
        assert_eq!(authentication(&headers, from), Some(false));
        // DMARC passing for another domain does not vouch for this From.
        let headers = parse_headers("Authentication-Results: mx; dmarc=pass header.from=attacker.net\r\n");
        assert_eq!(authentication(&headers, from), Some(false));
        let headers = parse_headers("Authentication-Results: mx; dmarc=pass (p=NONE) header.from=customer.com\r\n");
        assert_eq!(authentication(&headers, from), Some(true));
        // Text inside comments or quotes is never read as a result or a property.
        let headers = parse_headers(
            "Authentication-Results: mx; spf=fail (helo=x; dmarc=pass header.from=customer.com) smtp.mailfrom=evil.net\r\n",
        );
        assert_eq!(authentication(&headers, from), Some(false));
        let headers = parse_headers(
            "Authentication-Results: mx; dkim=pass (header.d=customer.com) header.d=evil.net\r\n",
        );
        assert_eq!(authentication(&headers, from), Some(false));
        // The server id itself (first part) is not read as a result.
        let headers = parse_headers("Authentication-Results: dmarc=pass.example; spf=none\r\n");
        assert_eq!(authentication(&headers, from), Some(false));
    }

    #[test]
    fn from_header_must_be_one_plain_mailbox() {
        assert_eq!(split_address("\"Ana, Sales\" <Ana@Customer.com>"), ("Ana, Sales".into(), "ana@customer.com".into()));
        assert_eq!(split_address("ana@customer.com").1, "ana@customer.com");
        for spoof in [
            "\"Ana\" <ana@customer.com>, x@evil.net",
            "x@evil.net, <ana@customer.com>",
            "undisclosed: ana@customer.com;",
            "a@evil.net@customer.com",
            "<a@evil.net> <ana@customer.com>",
            "ana@customer.com <x@evil.net",
            "ana@customer.com.",
            "@customer.com",
        ] {
            assert_eq!(split_address(spoof).1, "", "{spoof}");
        }
        let mut cfg = config();
        cfg.require_authenticated = false;
        let mail = |from: &str| Mail {
            uid: 1,
            from_address: split_address(from).1,
            from_name: String::new(),
            subject: String::new(),
            date: String::new(),
            message_id: String::new(),
            excerpt: String::new(),
            authenticated: Some(true),
        };
        assert!(passes(&cfg, &mail("ana@customer.com")));
        assert!(!passes(&cfg, &mail("ana@sub.customer.com")), "*@domain is that exact domain");
        assert!(!passes(&cfg, &mail("x@evil.net, ana@customer.com")));
        cfg.from = vec!["*".into()];
        assert!(!passes(&cfg, &mail("a@b@c")), "an unparseable sender never matches a sender filter");
    }

    #[test]
    fn encoded_words_and_repeated_from_headers_cannot_supply_the_sender() {
        // An encoded display name that decodes to an address does not become the address.
        let block = format!(
            "From: =?UTF-8?B?{}?= <x@evil.net>\r\nAuthentication-Results: mx; dmarc=pass header.from=evil.net\r\n",
            STANDARD.encode("ana@customer.com")
        );
        let response = Response {
            parts: vec![
                Part::Text(b"* 1 FETCH (UID 5 BODY[HEADER.FIELDS (FROM)] {0}".to_vec()),
                Part::Literal(block.into_bytes()),
                Part::Text(b")".to_vec()),
            ],
        };
        let mail = parse_fetch(&response).unwrap();
        assert_eq!(mail.from_address, "x@evil.net");
        assert_eq!(mail.from_name, "ana@customer.com");
        let response = Response {
            parts: vec![
                Part::Text(b"* 1 FETCH (UID 6 BODY[HEADER.FIELDS (FROM)] {0}".to_vec()),
                Part::Literal(b"From: ana@customer.com\r\nFrom: x@evil.net\r\n".to_vec()),
                Part::Text(b")".to_vec()),
            ],
        };
        assert_eq!(parse_fetch(&response).unwrap().from_address, "");
        // Bots can never request, fill or receive mailbox password entries.
        assert!(crate::vault::workload::reserved_name("imap imap.gmail.com work"));
        assert!(crate::vault::workload::reserved_name("IMAP imap.gmail.com"));
        assert!(!crate::vault::workload::reserved_name("imaps-token"));
    }

    #[test]
    fn excerpts_decode_base64_html_and_cut_blocks() {
        let b64 = STANDARD.encode("Hello there, the build is red.");
        assert_eq!(
            excerpt("text/plain; charset=utf-8", "base64", b64.as_bytes()),
            "Hello there, the build is red."
        );
        // A peek that cut base64 mid-block still yields the whole blocks before it.
        let cut = &b64[..b64.len() - 2];
        assert!(excerpt("text/plain", "base64", cut.as_bytes()).starts_with("Hello there"));
        assert_eq!(excerpt("text/html", "", b"<b>Deploy</b> failed<script>x</script>"), "Deploy failed");
        assert_eq!(excerpt("image/png", "base64", b"AAAA"), "");
        assert_eq!(decode_words("=?ISO-8859-1?Q?caf=E9?= time"), "café time");
        assert_eq!(decode_words("=?UTF-8?B?SGk=?= =?UTF-8?B?IHRoZXJl?="), "Hi there");
    }

    #[test]
    fn config_validation() {
        assert!(validate_config(&config()).is_ok());
        let mut bad = config();
        bad.from = vec!["not an address".into()];
        assert!(validate_config(&bad).is_err());
        let mut bad = config();
        bad.host = "imap.example.com/evil".into();
        assert!(validate_config(&bad).is_err());
        let mut bad = config();
        bad.mailbox = "In\"box".into();
        assert!(validate_config(&bad).is_err());
        // The Vault entry must be saved for this exact host.
        for entry in ["github token", "imap imap.example.com.evil.net", "imap", "imap-imap.example.com"] {
            let mut bad = config();
            bad.password_entry = entry.into();
            assert!(validate_config(&bad).is_err(), "{entry}");
        }
        let mut ok = config();
        ok.password_entry = "imap imap.example.com".into();
        assert!(validate_config(&ok).is_ok());
        ok.host = "IMAP.example.com".into();
        assert!(validate_config(&ok).is_ok());
        assert!(
            serde_json::from_value::<EmailConfig>(json!({"host":"h","username":"u","password_entry":"p","password":"oops"}))
                .is_err(),
            "a password in the config itself is refused"
        );
    }
}
