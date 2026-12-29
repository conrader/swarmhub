//! What an inbound message is, decided without a model: who sent it, in which conversation, whether it may carry a
//! one-time code (then it never goes on the board) and whether it is private.

use super::*;
use serde_json::Value;
use std::sync::LazyLock;

/// One inbound message, cleaned and cut to the limits of the board. `text` is the whole text the event carries; it
/// is only looked at, never stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Message {
    pub channel: String,
    pub account: String,
    pub message_ref: String,
    pub thread_id: String,
    pub sender: String,
    pub sender_address: String,
    pub recipient: String,
    pub subject: String,
    pub summary: String,
    pub link: String,
    pub text: String,
    /// Only what was written: without the sender, the subject and the name of the chat.
    pub body: String,
    /// A chat with one person (or a chat that does not say it is a group).
    pub direct_chat: bool,
    /// The time the event gives for the message. Only compared, to tell two copies of one mail.
    pub sent_ms: Option<i64>,
    /// It went straight to the bot that owns the trigger, not to one that sorts and passes on.
    pub straight: bool,
}

impl Message {
    /// Where the words of a route are looked for. A chat with one person is named after that person, and a contact
    /// saved as "Ana Blue Lamp" must not turn all that Ana writes into Blue Lamp's.
    pub(crate) fn topic(&self) -> &str {
        if self.direct_chat { &self.body } else { &self.text }
    }

    /// It may carry a code or a sign-in link, in its text or beside it: then it never goes on the board, whoever
    /// posts it.
    pub(crate) fn may_be_code(&self) -> bool {
        may_be_code(&self.text) || sign_in_link(&self.link)
    }
}

/// What a trigger event is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Read {
    /// `None`: nothing the board knows as mail or chat.
    pub shape: Option<String>,
    /// What others sent.
    pub messages: Vec<Message>,
    /// Messages the person's own account sent.
    pub own: usize,
    /// Items of a list that are no message the board knows, or that the event counts but does not carry.
    pub unread: usize,
}

/// Untrusted text on one line: no control, bidirectional or invisible characters, at most `limit` characters.
pub(crate) fn tidy(text: &str, limit: usize) -> String {
    let visible: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !matches!(*c as u32, 0xAD | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x2069 | 0xFEFF | 0xE0000..=0xE007F))
        .collect();
    crate::bots::plans::one_line(&visible, limit)
}

/// `gmail`, `imap` and `email` name the same conversations.
pub(crate) fn family(channel: &str) -> String {
    let channel = channel.trim().to_ascii_lowercase();
    match channel.as_str() {
        "gmail" | "email" | "mail" | "imap" => "mail".to_owned(),
        _ => channel,
    }
}

const CHATS: [&str; 9] =
    ["whatsapp", "telegram", "line", "wechat", "messenger", "signal", "sms", "imessage", "slack"];

fn known(channel: &str) -> bool {
    let family = family(channel);
    family == "mail" || CHATS.contains(&family.as_str())
}

fn text<'a>(value: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|found| !found.is_empty())
        .unwrap_or("")
}

fn id(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| match value.get(*key) {
            Some(Value::String(found)) if !found.trim().is_empty() => Some(found.trim().to_owned()),
            Some(Value::Number(found)) => Some(found.to_string()),
            _ => None,
        })
        .next()
        .unwrap_or_default()
}

const IDS: [&str; 6] = ["message_id", "messageId", "message_ref", "dedup_id", "sb_ref", "id"];
const THREADS: [&str; 7] = ["thread_id", "threadId", "chat_jid", "chat_id", "chatId", "chatJid", "channel_id"];
const SENDERS: [&str; 6] = ["from", "sender_jid", "sender_id", "senderId", "sender", "from_address"];
const BODIES: [&str; 7] = ["body", "transcript", "excerpt", "snippet", "text", "summary", "message"];

/// WhatsApp ids say so by their form, whatever the event calls its source.
fn whatsapp_id(id: &str) -> bool {
    whatsapp_jid(id).is_some()
}

/// Normalizes a WhatsApp JID to lowercase with any `:device` suffix stripped (e.g.
/// `48500100200:2@s.whatsapp.net` -> `48500100200@s.whatsapp.net`). Returns `None` for non-WhatsApp ids.
fn whatsapp_jid(id: &str) -> Option<String> {
    let (user, server) = id.trim().rsplit_once('@')?;
    if user.is_empty() || user.contains('@') || user.contains(char::is_whitespace) {
        return None;
    }
    let server = server.to_ascii_lowercase();
    if !matches!(server.as_str(), "g.us" | "lid" | "s.whatsapp.net" | "c.us") {
        return None;
    }
    let base = match user.split_once(':') {
        Some((base, device)) => {
            if base.is_empty() || device.is_empty() || !device.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            base
        }
        None => user,
    };
    if base.is_empty() {
        return None;
    }
    Some(format!("{base}@{server}").to_ascii_lowercase())
}

/// Canonical form for comparing WhatsApp JIDs: strips `:device`, lowercases, and folds legacy `@c.us`
/// into `@s.whatsapp.net`. Never conflates `@lid` with `@s.whatsapp.net`.
fn canonical_whatsapp_jid(id: &str) -> Option<String> {
    let norm = whatsapp_jid(id)?;
    let (user, server) = norm.split_once('@')?;
    let server = if server == "c.us" { "s.whatsapp.net" } else { server };
    Some(format!("{user}@{server}"))
}

/// Whether two strings name the same WhatsApp JID after lowercasing, `:device` stripping, and `@c.us` folding.
pub(crate) fn same_whatsapp_jid(a: &str, b: &str) -> bool {
    matches!((canonical_whatsapp_jid(a), canonical_whatsapp_jid(b)), (Some(a), Some(b)) if a == b)
}

/// Numeric user part of a phone-based WhatsApp JID (`@s.whatsapp.net` or `@c.us`), never `@lid` or `@g.us`.
fn whatsapp_phone_digits(jid: &str) -> Option<String> {
    let norm = canonical_whatsapp_jid(jid)?;
    let (user, server) = norm.split_once('@')?;
    if server != "s.whatsapp.net" || user.is_empty() || !user.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(user.to_owned())
}

/// Digits of a bare phone number containing only ASCII digits and common phone punctuation.
fn phone_digits(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || !raw.chars().all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | ' ' | '(' | ')' | '.'))
    {
        return None;
    }
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    (digits.len() >= 6).then_some(digits)
}

/// Seconds, milliseconds or a date with its offset. A date without one says no moment.
fn time(value: &Value) -> Option<i64> {
    ["received_at_ms", "timestamp_ms", "timestamp", "ts", "isoTime"].iter().find_map(|key| {
        let number = match value.get(*key)? {
            Value::Number(number) => number.as_f64()? as i64,
            Value::String(text) => match text.trim().parse() {
                Ok(number) => number,
                Err(_) => return Some(chrono::DateTime::parse_from_rfc3339(text.trim()).ok()?.timestamp_millis()),
            },
            _ => return None,
        };
        (number > 0).then_some(if number < 100_000_000_000 { number * 1_000 } else { number })
    })
}

/// The address in `Name <address>`, also when its end was cut off, or the text itself, in lowercase.
pub(crate) fn address(sender: &str) -> String {
    let inner = sender.rsplit_once('<').and_then(|(_, rest)| match rest.split_once('>') {
        Some((address, _)) => Some(address),
        None => rest.contains('@').then_some(rest),
    });
    inner.unwrap_or(sender).trim().to_lowercase()
}

/// Reads one message. What an item of a list does not say, the event around it may.
fn message(channel: &str, outer: &Value, value: &Value, fallback_id: &str) -> Message {
    let either = |keys: &[&str]| {
        let own = text(value, keys);
        if own.is_empty() { text(outer, keys) } else { own }
    };
    let flag = |keys: &[&str]| {
        [value, outer].into_iter().find_map(|from| keys.iter().find_map(|key| from.get(*key)?.as_bool()))
    };
    let mail = family(channel) == "mail";
    let mut thread = id(value, &THREADS);
    if thread.is_empty() {
        thread = id(outer, &THREADS);
    }
    let group = flag(&["is_group", "isGroup"]).unwrap_or_else(|| thread.to_ascii_lowercase().ends_with("@g.us"));
    let name = text(value, &["sender_name", "from_name"]);
    let mut from = text(value, &SENDERS);
    if from.is_empty() && !mail && !group {
        from = text(outer, &SENDERS);
    }
    let sender = match (name, from) {
        ("", "") => "(unknown sender)".to_owned(),
        ("", from) => from.to_owned(),
        (name, from) if mail && !from.is_empty() && !from.contains('<') => format!("{name} <{from}>"),
        (name, _) => name.to_owned(),
    };
    let subject = text(value, &["subject", "chat_title", "chat_name"]);
    // Links to media are never kept, not even inside the text.
    let links: Vec<&str> = value
        .get("mediaUrls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|link| !link.trim().is_empty())
        .collect();
    let body = BODIES
        .iter()
        .map(|key| links.iter().fold(text(value, &[*key]).to_owned(), |body, link| body.replace(link, "")).trim().to_owned())
        .find(|body| !body.is_empty())
        .unwrap_or_default();
    let mut media = text(value, &["media_type", "mediaType"]);
    if media.is_empty() {
        media = text(value, &["mediaMimeType"]).split('/').next().unwrap_or_default();
    }
    if media.is_empty() && (!links.is_empty() || value.get("hasMedia").and_then(Value::as_bool) == Some(true)) {
        media = "media";
    }
    let shown = match (body.as_str(), media) {
        ("", "") if subject.is_empty() => "(no text)".to_owned(),
        ("", "") => subject.to_owned(),
        ("", media) => format!("[{media}]"),
        (body, _) => body.to_owned(),
    };
    let own_id = id(value, &IDS);
    let link = if media.is_empty() { text(value, &["link", "url", "permalink"]) } else { "" };
    // A chat id says nothing about the contents, and its digits can pass for a card number.
    let written_by = if whatsapp_id(&sender) { "" } else { sender.as_str() };
    // In a direct WhatsApp chat without an explicit sender JID, the chat JID identifies the sender
    // while `sender` keeps the contact's display name for display.
    let sender_addr = if !from.is_empty() {
        from
    } else if !mail && !group && whatsapp_id(&thread) {
        thread.as_str()
    } else {
        sender.as_str()
    };
    Message {
        channel: tidy(&channel.to_ascii_lowercase(), MAX_CHANNEL_CHARS),
        account: tidy(either(&["account_email", "account_id", "account", "mailbox"]), MAX_ACCOUNT_CHARS),
        message_ref: tidy(if own_id.is_empty() { fallback_id } else { &own_id }, MAX_MESSAGE_REF_CHARS),
        thread_id: tidy(&thread, MAX_THREAD_ID_CHARS),
        sender: tidy(&sender, MAX_SENDER_CHARS),
        sender_address: tidy(&address(sender_addr), MAX_SENDER_CHARS),
        recipient: tidy(&either(&["to", "recipient"]).to_lowercase(), 500),
        subject: tidy(subject, MAX_SUBJECT_CHARS),
        summary: tidy(&shown, MAX_SUMMARY_CHARS),
        link: if link.starts_with("https://") && !link.contains(char::is_whitespace) && link.len() <= MAX_LINK_CHARS {
            tidy(link, MAX_LINK_CHARS)
        } else {
            String::new()
        },
        text: format!("{written_by}\n{subject}\n{body}"),
        body,
        direct_chat: !mail && !group,
        sent_ms: time(value).or_else(|| time(outer)),
        straight: false,
    }
}

/// Reads one trigger event: no shape and no messages for anything that is not mail or chat.
pub(crate) fn read(source_kind: &str, config: &Value, dedupe_key: &str, summary: &str, payload: &Value) -> Read {
    if source_kind == "email" {
        let mut found = message("email", payload, payload, dedupe_key);
        let mailbox = text(config, &["mailbox"]);
        found.account = tidy(text(config, &["username"]), MAX_ACCOUNT_CHARS);
        if !mailbox.is_empty() && !mailbox.eq_ignore_ascii_case("inbox") {
            found.account = tidy(&format!("{}/{mailbox}", found.account), MAX_ACCOUNT_CHARS);
        }
        return Read { shape: Some("imap".to_owned()), messages: vec![found], ..Read::default() };
    }
    let mut out = Read::default();
    if source_kind != "webhook" || !payload.is_object() {
        return out;
    }
    let source = crate::triggers::webhooks::event_source(payload, summary).unwrap_or_default().to_ascii_lowercase();
    // The channel, and whether only the form of the chat id gave it.
    let channel_of = |value: &Value| {
        let own = text(value, &["source", "channel"]).to_ascii_lowercase();
        let named = text(payload, &["channel"]).to_ascii_lowercase();
        let said = [own, source.clone(), named].into_iter().find(|name| known(name));
        let chat = [value, payload].into_iter().map(|from| id(from, &THREADS)).find(|chat| !chat.is_empty());
        if chat.is_some_and(|chat| whatsapp_id(&chat)) {
            return Some(("whatsapp".to_owned(), said.is_none()));
        }
        said.map(|name| (name, false))
    };
    let mut one = |value: &Value, fallback: &str, batch: &str| {
        let Some((channel, straight)) = channel_of(value).filter(|_| value.is_object()) else {
            out.unread += 1;
            return;
        };
        let shape = if straight { format!("{channel}_to_owner") } else { format!("{channel}{batch}") };
        out.shape.get_or_insert(shape);
        let own = [value, payload]
            .into_iter()
            .find_map(|from| ["from_me", "fromMe"].iter().find_map(|key| from.get(*key)?.as_bool()));
        if own == Some(true) {
            out.own += 1;
            return;
        }
        out.messages.push(Message { straight, ..message(&channel, payload, value, fallback) });
    };
    let list = [("messages", ""), ("items", "count"), ("events", ""), ("batchedMessages", "batchedCount")]
        .iter()
        .find_map(|(key, count)| Some((payload.get(*key)?.as_array().filter(|list| !list.is_empty())?, *count)));
    let Some((list, count)) = list else {
        one(payload, dedupe_key, "");
        out.unread = 0;
        return out;
    };
    for value in list {
        // Without an id of its own an item is known by what it says, not by its place in the list.
        let mut said = value.clone();
        if let Some(said) = said.as_object_mut() {
            said.remove("n");
        }
        one(value, &format!("{dedupe_key}#{}", &sha256_hex(&said.to_string())[..16]), "_batch");
    }
    if out.shape.is_none() {
        return Read::default();
    }
    let counted = payload.get(count).and_then(Value::as_u64).and_then(|count| usize::try_from(count).ok()).unwrap_or(0);
    out.unread += counted.saturating_sub(list.len());
    out
}

/// The names of an event's fields, those of its list items as `items[].name`; never a value. A name that could
/// itself be data (an address, a number) is not repeated.
pub(crate) fn field_names(payload: &Value) -> Vec<String> {
    fn plain(name: &str) -> &str {
        let ok = name.len() <= 40
            && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            && name.chars().filter(char::is_ascii_digit).count() < 4;
        if ok { name } else { "(unnamed)" }
    }
    let mut names = std::collections::BTreeSet::new();
    for (name, value) in payload.as_object().into_iter().flatten() {
        names.insert(plain(name).to_owned());
        for item in value.as_array().into_iter().flatten().filter_map(Value::as_object) {
            names.extend(item.keys().map(|key| format!("{}[].{}", plain(name), plain(key))));
        }
    }
    names.into_iter().take(60).collect()
}

/// Whether the text may carry a one-time code, a sign-in link or a credential. It answers yes when in doubt: such a
/// message stays on its direct route and never reaches the board.
pub(crate) fn may_be_code(text: &str) -> bool {
    static STRONG: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\botp\b|\b[2m]fa\b|pass-?code|one[- ]?time|single[- ]use|magic[- ]link|\bblik\b",
            r"|\b(?:verification|security|log-?in|log in|sign[- ]?in|access|auth\w*|confirmation|activation|pairing|recovery|backup|unlock|reset)\s+(?:code|pin|token|link)s?\b",
            r"|\bcode\b.{0,20}\b(?:log ?in|sign ?in|verif\w*)",
            r"|\bkod\w{0,3}\s+(?:weryfik|autoryz|jednoraz|dost[eę]p|logowa|aktywac|potwierdz|bezpiecz|sms|pin)",
            r"|has[lł]\w*\s+jednoraz|(?:reset|zmian|zmie[nń])\w*\s+(?:\w+\s+){0,3}(?:password|has[lł])|password\s+reset",
            r"|\b(?:set|choose|create|ustaw|utw[oó]rz)\s+(?:\w+\s+){0,2}(?:password|has[lł]\w*)|\bforg[eo]t\w*\s+(?:\w+\s+)?password",
            r"|\bverify\s+(?:your|this|it)\b|\bconfirm\s+(?:your\s+)?(?:sign|log ?in|e-?mail|identity|device)",
            r"|\b(?:finish|complete|continue|resume)\s+(?:your\s+)?(?:logging|signing|log|sign)[ -]?(?:in|up)\b",
            r"|\blinks?\s+to\s+(?:log|sign)[ -]?in\b|\blink\w*\s+(?:do\s+)?(?:logowani|zalogowani|resetowani|aktywac)\w*",
            r"|\b(?:doko[nń]cz|potwierd[zź])\w*\s+(?:\w+\s+)?logowani\w*",
            r"|验证码|驗證碼|校验码|รหัส|인증|認証コード|best[aä]tigungscode|c[oó]digo|code\s+de\s+\w+|codice",
        ))
        .unwrap()
    });
    // Words that make a short number next to them a code.
    static WEAK: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\b(?:codes?|kod\w{0,3}|pin|tokens?|passwords?|has[lł]\w{0,2}|passwor[dt]|verif\w*|weryfik\w*|authenti\w*|authori[sz]\w*|autoryz\w*",
            r"|log[ -]?in|logging in|sign[ -]?in|signing in|logowani\w*|zaloguj\w*",
            r"|(?:do\s+not|don['’]?t|never)\s+(?:share|forward|disclose|reveal)",
            r"|nie\s+(?:podawaj|udost[eę]pniaj|przekazuj|ujawniaj|pokazuj|zdradzaj|wysy[lł]aj)\w*",
            r"|(?:valid|expires?|wa[zż]n[yae]|wygas\w*)\s+(?:\w+\s+){0,3}[0-9]{1,3}\s*(?:min|sec|sek)\w*",
            r")\b",
        ))
        .unwrap()
    });
    static SPACED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\b[0-9]{2,4}[ -][0-9]{2,4}\b").unwrap());
    // "FB-48291 to confirm": what the number is for says it is a code.
    static NUMBER_TO: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\b([0-9]{3}[ -][0-9]{3,4}|[a-z0-9][a-z0-9-]{2,10}[a-z0-9])\s+(?:to|aby|[zż]eby)\s+",
            r"(?:continue|proceed|confirm|verify|validate|activate|authenticate|unlock|log[ -]?in|sign[ -]?in",
            r"|potwierdzi[cć]|zalogowa[cć]|kontynuowa[cć]|doko[nń]czy[cć]|aktywowa[cć]|zweryfikowa[cć]|odblokowa[cć])",
        ))
        .unwrap()
    });
    // "Use X7K9 to finish", "Enter 482913".
    static USE_TO: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\b(?:use|enter|type|input|u[zż]yj|wpisz|wprowad[zź]|przepisz)\s+(?:(?:the|this|number|numer\w*)\s+)?",
            r"([0-9]{3}[ -][0-9]{3,4}|[a-z0-9][a-z0-9-]{2,10}[a-z0-9])\s+(?:to|aby|[zż]eby)\s+",
            r"(?:finish|complete|access|register|reset|join|connect|pair|link|approve|log|sign|continue|proceed|confirm)",
        ))
        .unwrap()
    });
    static ENTER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\b(?:enter|type|input|wpisz|wprowad[zź]|przepisz)\s+(?:(?:the|this|number|numer\w*)\s+)?",
            r"([0-9]{3}[ -][0-9]{3,4}|[a-z0-9][a-z0-9-]{2,10}[a-z0-9])\b",
        ))
        .unwrap()
    });
    let digits = |text: &str| text.chars().filter(char::is_ascii_digit).count();
    let holds = |pattern: &regex::Regex, least: usize| pattern.captures_iter(text).any(|hit| digits(&hit[1]) >= least);
    if STRONG.is_match(text) || sign_in_link(text) || holds(&NUMBER_TO, 4) || holds(&USE_TO, 1) || holds(&ENTER, 4) {
        return true;
    }
    if matches!(detect_disallowed_content(text), Some(kind) if !matches!(kind, "payment card number" | "bank account number")) {
        return true;
    }
    // A line that is nothing but a short number.
    let bare = |line: &str| {
        (4..=8).contains(&digits(line)) && line.trim().chars().all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.'))
    };
    if text.lines().any(bare) {
        return true;
    }
    WEAK.is_match(text)
        && (SPACED.is_match(text)
            || text.split(|c: char| !c.is_alphanumeric()).any(|word| {
                (4..=12).contains(&word.chars().count()) && word.chars().any(|c| c.is_ascii_digit())
            }))
}

/// Whether the text has a web address that signs somebody in or sets a password: the address says so itself, or the
/// words around it do.
pub(crate) fn sign_in_link(text: &str) -> bool {
    static ADDRESS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)https?://|\bwww\.").unwrap());
    static CARRIES: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)https?://\S*[?&/#](?:magic\w*|magic[-_]link|otp|one[-_]?time\w*|\w*token|passwordless|oob_?code",
            r"|reset[-_]?password|password[-_]?reset|(?:verify|confirm)[-_]?e?mail)[=/?]\S{4,}",
        ))
        .unwrap()
    });
    static ABOUT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\b(?:(?:log|sign)[ -]?in|(?:logging|signing)\s+in|passwords?|zaloguj\w*|logowani\w*",
            r"|(?:activate|unlock|recover)\s+(?:your|the|this)|(?:zweryfikuj|aktywuj|odblokuj)\w*)\b",
        ))
        .unwrap()
    });
    CARRIES.is_match(text) || (ADDRESS.is_match(text) && ABOUT.is_match(text))
}

/// Whether the text looks like a family, health, HR, legal, identity or bank matter. It errs towards private.
pub(crate) fn looks_private(text: &str) -> bool {
    static PRIVATE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\b(?:",
            // Family
            r"m[ou]m|mommy|mummy|mother|dad|daddy|father|wife|husband|daughters?|sons?|family|kids?|divorce|wedding|sisters?|brothers?|siblings?",
            r"|grand(?:ma|pa|mother|father|parents?|sons?|daughters?|child(?:ren)?)|granny|aunt(?:ie)?s?|uncles?|cousins?|nephews?|nieces?|fianc[eé]+s?|\w+-in-law",
            r"|[zż]on[aąyęo]|[zż]onie|m[aą][zż]|m[eę][zż](?:a|em|owi)|mam[aoąyę]|mamie|tat[aoąyę]|tacie|rodzic\w*|c[oó]r(?:k\w*|ce|ek|eczk\w*)|syn(?:a|em|owi|ek|ka|u|[oó]w|ow\w+)?|rodzin\w*|dzieck\w*|dzieci|rozw[oó]d\w*",
            // Not `aliment\w*`: French and Spanish say so of a power supply and of food. "Rozwieźć" is to deliver.
            r"|rozwi(?:e[sś][cć]|[eoó]d[lł]\w*|edzi\w*)|aliment(?:y|[oó]w|om|ami|ach|acyjn\w*)|alimenciar\w*|testament\w*",
            r"|babci\w*|dziad(?:ek|k\w+|zi\w+)|brat(?:a|u|em|owi|ow\w+)?|braci\w*|siost\w*|te[sś]ci\w*|cioci\w*|ciot\w*|wuj(?:ek|k\w+|a|u|em)?|kuzyn\w*|wnu(?:k|cz)\w*|narzecz\w*",
            // Health
            r"|health\w*|medic\w*|doctor\w*|clinic\w*|hospital\w*|patient\w*|diagnos\w*|prescription\w*|therap\w*|surgery|lab results?|blood test\w*|zdrow\w*|lekar\w*|recept(?:a|y|ę|e|ą|om|ami|ach)?|szpital\w*|przychodni\w*|pacjent\w*|bada[nń]\w*|leczeni\w*|chorob\w*",
            r"|usg|mri|rtg|ekg|x-?rays?|ultrasound|tomogra\w*|dentists?|dental|dentyst\w*|stomatolog\w*|pharmac\w*|apte[kc]\w*|lek(?:i|[oó]w|ami|ach|u|iem)?|tabletk\w*|psych(?:iat|olog|oter)\w*|terap\w*|pregnan\w*|miscarriage|ci[aą][zż]\w*|szczepi\w*|vaccin\w*|onkolog\w*|ginekolog\w*|kardiolog\w*|pediatr\w*|doktor\w*",
            // A visit is a doctor's only when it says so: a customer's visit is ordinary business.
            r"|wizy[tc]\w*\s+(?:kontroln\w*|domow\w*|u\s+(?:dr|specjalist\w*|okulist\w*|ortoped\w*)|w\s+gabinec\w*)",
            // HR
            r"|salar\w*|payroll|payslip\w*|resign\w*|terminat\w*|employment|employee\w*|sick leave|leave request|maternity|candidate\w*|recruit\w*|offer letters?|severance|performance reviews?|laid off|layoffs?|(?:fire|fired|firing) (?:him|her|them)|(?:be|being|been|get|got|was|were) fired",
            r"|wynagrodze[nń]\w*|wyp[lł]at\w*|wypowiedze[nń]\w*|um[oó]w\w* (?:o prac\w*|o dzie[lł]\w*|zleceni\w*)|urlop\w*|pracowni\w*|zwolni\w*|zwalnia\w*|kadr\w*|podwy[zż](?:k|c|ek)\w*|pensj\w*|li[sś][tc]\w* p[lł]ac\w*|rekrut\w*",
            // Legal
            r"|legal\w*|lawsuit\w*|lawyer\w*|attorney\w*|solicitor\w*|court|subpoena|litigation|settlement|cease and desist|prawn\w*|adwoka[tc]\w*|radc\w*|kancelari\w*|s[aą]d(?:u|em|owy|owe|owa|owej)?|poz[e]?w\w*|wezwa[nń]\w*|komornik\w*|windykac\w*",
            r"|ndas?|non-?disclosure|notar(?:y|i\w*)|um[oó]w\w* sp[oó][lł]\w*|police|policj\w*|prokurat\w*|sign(?:ed|ing)? (?:\w+ )?(?:contract|agreement)s?|podpis\w* (?:\w+ )?um[oó]w\w*",
            // Identity papers
            r"|pesel\w*|passport\w*|paszport\w*|dow[oó]d\w* osobist\w*|social security",
            // Bank
            r"|bank\w*|iban|swift|wire transfer|account balance|account statement|credit card|debit card|loan\w*|mortgage\w*|przelew\w*|wyci[aą]g\w*|kredyt\w*|po[zż]yczk\w*|kart[aęy]|saldo|konto|konta",
            r")\b|ธนาคาร|โรงพยาบาล|银行|医院",
            // Not the end of an address such as `shop.hr`.
            r"|(?:^|[^\w.@-])hr(?:\W|$)",
        ))
        .unwrap()
    });
    // Sick leave. `L4` by itself is also a graphics card, a network layer or a shelf: only as Polish speaks of it. Kept
    // apart because `PRIVATE` is not far from the size a pattern may have.
    static SICK_LEAVE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\b(?:(?:na|mam|masz|ma|maj[aą]|mia[lł]\w*|wzi[aąeę][lł]\w*|we[zź]mie|bierze|bior[aąeę]|bra[lł]\w*|dosta[lł]\w*|przyni[oó]s[lł]\w*",
            r"|wystawi[lł]\w*|przed[lł]u[zż]\w*|druk(?:u|i|iem)?|moje|jej|jego|d[lł]ugi(?:e|m)|kolejn(?:e|ym)|dni|tydzie[nń]|tygodni\w*) l-?4",
            r"|nieobecn\w*\W{1,3}l-?4|l-?4 na (?:\w+ )?(?:dni|dzie[nń]|tydzie[nń]|tygodni\w*|miesi[aą]c\w*)",
            r"|l-?4 (?:od|do) (?:jutra|dzi[sś]|dzisiaj|wczoraj|poniedzia[lł]\w*|wtork\w*|[sś]rod\w*|czwartk\w*|pi[aą]tk\w*|sobot\w*|niedziel\w*|ko[nń]ca",
            r"|[0-9]{1,2}(?:[./-][0-9]+| (?:stycz|lut|mar|kwie|maj|czerw|lip|sierp|wrze|pa[zź]dz|list|grud)\w*)))\b",
        ))
        .unwrap()
    });
    // "A testament to the team's work" is no last will.
    static PRAISE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(?:\b(?:an?|the|is|are|was|were|as|another|stands?)|['’]s) (\w+ )?testament to\b",
        )
        .unwrap()
    });
    // A mail breaks its lines anywhere, also inside a phrase.
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = PRAISE.replace_all(&flat, "$1");
    PRIVATE.is_match(&flat) || SICK_LEAVE.is_match(&flat) || detect_disallowed_content(text).is_some()
}

/// Order numbers named as such in the text.
pub(crate) fn orders(text: &str) -> Vec<String> {
    static ORDER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:\border|\bpurchase order|\bp\.?o\.?|\bzam[oó]wieni\w*|\bbestellung|\bpedido|\bcommande|订单号?|คำสั่งซื้อ)\s*(?:number|num|no\.?|nr\.?|id)?\s*[:#]?\s*#?([A-Z0-9][A-Z0-9/-]{4,39})").unwrap()
    });
    let mut found: Vec<String> = ORDER
        .captures_iter(text)
        .map(|hit| hit[1].trim_end_matches(['-', '/']).to_ascii_lowercase())
        .filter(|order| order.chars().filter(char::is_ascii_digit).count() >= 4)
        .collect();
    found.sort();
    found.dedup();
    found.truncate(8);
    found
}

/// An address that many senders write from (a marketplace or notice address) says nothing about the owner.
pub(crate) fn shared_address(sender: &str) -> bool {
    let address = address(sender);
    let Some((local, _)) = address.split_once('@') else { return false };
    let plain: String = local.chars().filter(char::is_ascii_alphanumeric).collect();
    ["noreply", "donotreply", "notif", "notice", "feedback", "mailer", "postmaster", "alert", "automat", "powiadomieni", "nieodpowiadaj", "service", "message", "marketplace"]
        .iter()
        .any(|mark| plain.contains(mark))
}

/// Whether `needle` stands in `text` as a whole word or phrase, whatever the case.
pub(crate) fn has_phrase(text: &str, needle: &str) -> bool {
    let (text, needle) = (text.to_lowercase(), needle.trim().to_lowercase());
    if needle.is_empty() {
        return false;
    }
    text.match_indices(&needle).any(|(at, hit)| {
        let before = text[..at].chars().next_back();
        let after = text[at + hit.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// The words and phrases of a route's `contains`, which has `|` between them.
pub(crate) fn phrases(contains: &str) -> Vec<&str> {
    contains.split('|').map(str::trim).filter(|phrase| !phrase.is_empty()).collect()
}

/// Whether one of those stands in `text`.
pub(crate) fn has_any_phrase(text: &str, contains: &str) -> bool {
    phrases(contains).into_iter().any(|phrase| has_phrase(text, phrase))
}

/// `ana@example.test`, `Ana <ana@example.test>`, `*@example.test`, a chat id, a WhatsApp JID/phone or a name.
/// The address of the sender decides, never what stands in the name beside it. For WhatsApp, a JID (or bare
/// phone number matching `@s.whatsapp.net`/`@c.us`) also matches a direct chat's `thread_id` (and a `@g.us`
/// group JID matches `thread_id`), because inbound WhatsApp entries store the contact's display name in
/// `sender` and may carry the JID in `thread_id`.
pub(crate) fn sender_is(message: &Message, pattern: &str) -> bool {
    let wanted = address(pattern);
    if let Some(domain) = wanted.strip_prefix("*@") {
        return !domain.is_empty() && message.sender_address.rsplit_once('@').is_some_and(|(_, own)| own == domain);
    }
    if wanted.is_empty() {
        return false;
    }
    // Check WhatsApp bare-phone routes before raw `sender_address == wanted`, so a spoofed phone
    // display name cannot bypass the JID anti-impersonation guard on group/LID/mismatched chats.
    if !wanted.contains('@')
        && family(&message.channel) == "whatsapp"
        && let Some(digits) = phone_digits(&wanted)
    {
        if whatsapp_phone_digits(&message.sender_address).as_deref() == Some(digits.as_str())
            || (message.direct_chat
                && whatsapp_phone_digits(&message.thread_id).as_deref() == Some(digits.as_str()))
        {
            return true;
        }
        if whatsapp_id(&message.sender_address) || whatsapp_id(&message.thread_id) {
            return false;
        }
        return phone_digits(&message.sender_address).as_deref() == Some(digits.as_str());
    }
    if message.sender_address == wanted {
        return true;
    }
    if let Some(wanted_jid) = canonical_whatsapp_jid(&wanted) {
        if canonical_whatsapp_jid(&message.sender_address).as_deref() == Some(wanted_jid.as_str()) {
            return true;
        }
        // Never match an individual sender JID against a group chat's `@g.us` thread_id.
        let is_group_jid = wanted_jid.ends_with("@g.us");
        return family(&message.channel) == "whatsapp"
            && (message.direct_chat || is_group_jid)
            && canonical_whatsapp_jid(&message.thread_id).as_deref() == Some(wanted_jid.as_str());
    }
    if !wanted.contains('@') {
        return message.sender.trim().to_lowercase() == wanted;
    }
    false
}
