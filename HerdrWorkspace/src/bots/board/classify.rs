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
    /// A chat with one person (or a chat that does not say it is a group).
    pub direct_chat: bool,
    /// The time the event gives for the message. Only compared, to tell two copies of one mail.
    pub sent_ms: Option<i64>,
    /// It went straight to the bot that owns the trigger, not to one that sorts and passes on.
    pub straight: bool,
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
    id.rsplit_once('@').is_some_and(|(own, server)| {
        !own.is_empty()
            && !own.contains(char::is_whitespace)
            && ["g.us", "lid", "s.whatsapp.net", "c.us"].iter().any(|known| server.eq_ignore_ascii_case(known))
    })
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

/// The address in `Name <address>`, or the text itself, in lowercase.
pub(crate) fn address(sender: &str) -> String {
    let inner = sender
        .rsplit_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .map_or(sender, |(address, _)| address);
    inner.trim().to_lowercase()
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
    Message {
        channel: tidy(&channel.to_ascii_lowercase(), MAX_CHANNEL_CHARS),
        account: tidy(either(&["account_email", "account_id", "account", "mailbox"]), MAX_ACCOUNT_CHARS),
        message_ref: tidy(if own_id.is_empty() { fallback_id } else { &own_id }, MAX_MESSAGE_REF_CHARS),
        thread_id: tidy(&thread, MAX_THREAD_ID_CHARS),
        sender: tidy(&sender, MAX_SENDER_CHARS),
        sender_address: tidy(&address(if from.is_empty() { &sender } else { from }), MAX_SENDER_CHARS),
        recipient: tidy(&either(&["to", "recipient"]).to_lowercase(), 500),
        subject: tidy(subject, MAX_SUBJECT_CHARS),
        summary: tidy(&shown, MAX_SUMMARY_CHARS),
        link: if link.starts_with("https://") && !link.contains(char::is_whitespace) && link.len() <= MAX_LINK_CHARS {
            tidy(link, MAX_LINK_CHARS)
        } else {
            String::new()
        },
        text: format!("{written_by}\n{subject}\n{body}"),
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
            r"|\b(?:verification|security|log-?in|log in|sign[- ]?in|access|auth\w*|confirmation|activation|pairing|recovery|backup|unlock)\s+(?:code|pin|token|link)s?\b",
            r"|\bcode\b.{0,20}\b(?:log ?in|sign ?in|verif\w*)",
            r"|\bkod\w{0,3}\s+(?:weryfik|autoryz|jednoraz|dost[eę]p|logowa|aktywac|potwierdz|bezpiecz|sms|pin)",
            r"|has[lł]\w*\s+jednoraz|(?:reset|zmian|zmie[nń])\w*\s+(?:\w+\s+)?(?:password|has[lł])|password\s+reset",
            r"|\bverify\s+(?:your|this|it)\b|\bconfirm\s+(?:your\s+)?(?:sign|log ?in|e-?mail|identity|device)",
            r"|验证码|驗證碼|校验码|รหัส|인증|認証コード|best[aä]tigungscode|c[oó]digo|code\s+de\s+\w+|codice",
        ))
        .unwrap()
    });
    static WEAK: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:codes?|kod\w{0,3}|pin|tokens?|passwords?|has[lł]\w{0,2}|passwor[dt]|verif\w*|weryfik\w*|authenti\w*|authori[sz]\w*|autoryz\w*)\b").unwrap()
    });
    static SPACED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\b[0-9]{2,4}[ -][0-9]{2,4}\b").unwrap());
    if STRONG.is_match(text) {
        return true;
    }
    if matches!(detect_disallowed_content(text), Some(kind) if !matches!(kind, "payment card number" | "bank account number")) {
        return true;
    }
    // A line that is nothing but a short number.
    let bare = |line: &str| {
        let digits = line.chars().filter(char::is_ascii_digit).count();
        (4..=8).contains(&digits) && line.trim().chars().all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.'))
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

/// Whether the text looks like a family, health, HR, legal or bank matter. It errs towards private.
pub(crate) fn looks_private(text: &str) -> bool {
    static PRIVATE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\b(?:",
            // Family
            r"m[ou]m|mommy|mummy|mother|dad|daddy|father|wife|husband|daughter|son|family|kids?|divorce|wedding|[zż]on[aąyę]|m[aą][zż]|mam[aoąyę]|tat[aoąyę]|c[oó]rk\w*|syn(?:a|em|owi|ek|ka)?|rodzin\w*|dzieck\w*|dzieci|rozw[oó]d\w*",
            // Health
            r"|health\w*|medic\w*|doctor|clinic\w*|hospital\w*|patient\w*|diagnos\w*|prescription\w*|therap\w*|surgery|lab results?|blood test\w*|zdrow\w*|lekar\w*|recept[aęy]|szpital\w*|przychodni\w*|pacjent\w*|badani\w*|wizyt\w*|leczeni\w*|chorob\w*",
            // HR
            r"|salar\w*|payroll|payslip\w*|resign\w*|terminat\w*|employment|employee\w*|sick leave|leave request|maternity|candidate\w*|recruit\w*|wynagrodzeni\w*|wyp[lł]at\w*|wypowiedzeni\w*|umow\w* o prac\w*|urlop\w*|pracowni\w*|zwolnieni\w*|kadr\w*",
            // Legal
            r"|legal\w*|lawsuit\w*|lawyer\w*|attorney\w*|court|subpoena|litigation|settlement|cease and desist|prawn\w*|adwokat\w*|kancelari\w*|s[aą]d(?:u|em|owy|owe|owa|owej)?|poz[e]?w\w*|wezwani\w*|komornik\w*|windykac\w*",
            // Bank
            r"|bank\w*|iban|swift|wire transfer|account balance|account statement|credit card|debit card|loan\w*|mortgage\w*|przelew\w*|wyci[aą]g\w*|kredyt\w*|po[zż]yczk\w*|kart[aęy]|saldo|konto|konta",
            r")\b|ธนาคาร|โรงพยาบาล|银行|医院",
        ))
        .unwrap()
    });
    PRIVATE.is_match(text) || detect_disallowed_content(text).is_some()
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

/// `ana@example.test`, `*@example.test`, a chat id or a name.
pub(crate) fn sender_is(message: &Message, pattern: &str) -> bool {
    let pattern = pattern.trim().to_lowercase();
    match pattern.strip_prefix("*@") {
        Some(domain) => message.sender_address.rsplit_once('@').is_some_and(|(_, own)| own == domain),
        None => {
            !pattern.is_empty()
                && (message.sender_address == address(&pattern)
                    || (!pattern.contains('@') && message.sender.to_lowercase() == pattern))
        }
    }
}
