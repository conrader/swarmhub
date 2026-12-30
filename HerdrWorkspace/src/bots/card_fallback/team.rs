//! The person's own team: people a bot may write to once the main bot said so, without asking the person.
//!
//! Only the person edits it (`POST /api/bots/settings`); no bot tool knows the setting. A member is reached by the chat
//! ids the person gave, never by a chat's display name, which may be wrong. Empty until the person fills it in, and
//! then nobody is excused. Group chats are not accepted: others read along there.

use super::{CONJUNCTIONS, SENDGRID, Token, Words, clauses_of, comma, fits, fold, word, works};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The settings name, and the key it is kept under in `bot_state`.
pub(crate) const TEAM: &str = "internal_team";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Team {
    pub members: Vec<Member>,
    /// Always empty: a group chat stays with the person.
    pub groups: Vec<Chat>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Member {
    pub key: String,
    pub name: String,
    /// What else cards call them, without Polish marks: `ann*` is any word that starts with "ann". The first word of
    /// `name` and every alias count in their Polish case forms too (`case_forms`), so "Anna" alone finds "Annie".
    #[serde(default)]
    pub aliases: Vec<String>,
    pub chats: Vec<Chat>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Chat {
    pub platform: String,
    pub account_id: String,
    pub chat_id: String,
}

/// The messengers a member can be reached on, with the word of `BRAKES` that names each.
const PLATFORMS: &[(&str, &str)] = &[
    ("whatsapp", "~whatsapp*"),
    ("telegram", "~telegram*"),
    ("wechat", "~wechat*"),
    ("messenger", "~messenger*"),
];

/// The plain messaging words of the lists, excused on a message to one member of the team.
const MESSAGING: &[&str] = &[
    "~send*", "~sent", "~resend*", "send it", "send the", "send this", "~messag*", "~notif*", "wyslij*", "~wysla*",
    "~wysyl*", "~wiadomosc*", "~powiadom*", "~napisz*", "~napisa*", "~odpisz*", "~odpowiedz*", "~reply*", "~replies",
    "~respond*", "~odpowiedziec", "~odpowiedzmy", "~odpowiem*", "~odpowiadac", "~odpowiadaj*",
];

const SEND_VERBS: &[&str] = &[
    "send*", "resend*", "messag*", "notif*", "wysl*", "wysyl*", "napisz*", "napisa*", "odpisz*", "odpisa*", "powiadom*",
];

/// Someone else may read it, or it goes another way.
const OUTSIDERS: &[&str] = &[
    "email*", "mail*", "gmail*", "klient*", "client*", "customer*", "kontrahent*", "dostawc*", "vendor*", "supplier*",
    "partnerom", "partnerowi", "grup*", "group*", "wszyst*", "everyone", "everybody", "all", "lista", "listy",
    "newsletter*", "press", "social", "bank*", "urzad*", "urzed*", "prawnik*", "lawyer*",
];
/// How many words after a send verb may not name anybody else.
const RECIPIENT_REACH: usize = 5;
/// After one of these a name further on is a recipient too: "send Ann the note above on WhatsApp and Ben".
const JOINS: &[&str] = &["i", "oraz", "lub", "albo", "czy", "tez", "takze", "do", "and", "or", "also", "to"];
/// What a sentence starts with before its send verb when that is no name: "Czy wysłać …", "Raport wysłać …". Any other
/// capitalised word there may be the recipient ("Basi wysłać …"). `opens` knows the verbs.
const LEADS: &[&str] = &[
    "czy", "mam", "mamy", "moge", "mozemy", "mozna", "nie", "tak", "to", "teraz", "potem", "najpierw", "jutro", "dzis",
    "dzisiaj", "prosze", "tylko", "od", "do", "dla", "na", "po", "zaraz", "pozniej", "jeszcze", "ponownie", "znowu",
    "juz", "czemu", "temu", "gotowe", "i", "oraz", "ok", "okay", "yes", "no", "not", "should", "shall", "can", "may",
    "could", "would", "must", "please", "just", "only", "then", "first", "next", "now", "later", "today", "tomorrow",
    "also", "and", "or", "if", "when", "once", "after", "before", "we", "you", "lets", "let", "the", "this", "that",
    "raport", "wiadomosc", "notatke", "plik", "pliki", "link", "zdjecie", "tekst", "tresc", "odpowiedz", "podsumowanie",
    "szkic", "report", "message", "note", "file", "summary", "text", "draft",
];
/// Endings of a recipient in Polish, most often a surname: "Nowakowi", "Kowalskiemu", "Kowalskiej".
const DATIVES: &[&str] = &["owi", "emu", "skiej", "ckiej"];
/// Chat ids that end so are groups, channels or broadcast lists.
const SHARED_CHATS: &[&str] = &["@g.us", "@newsletter", "@broadcast", "@chatroom"];
/// Marks on an option, not names: "Send it to Ann (Recommended)".
const MARKS: &[&str] = &["recommended", "zalecane", "polecane", "rekomendowane"];
/// Polish numbers have nine digits.
const PHONE_DIGITS: usize = 9;

/// A card that writes to exactly one member of the team.
pub(super) struct Sends<'a> {
    pub member: &'a Member,
    pub chat: &'a Chat,
}

impl Sends<'_> {
    /// Whether this word of the lists only says that a message goes to the member, or over which messenger.
    pub(super) fn excuses(&self, rule: &str) -> bool {
        MESSAGING.contains(&rule)
            || PLATFORMS.iter().any(|(platform, word)| *platform == self.chat.platform && *word == rule)
    }
}

impl Member {
    /// The first word of the name: a surname alone may be somebody else's.
    fn first_name(&self) -> &str {
        self.name.split_whitespace().next().unwrap_or_default()
    }

    /// Whether this word of the card names them. A case form counts only with a capital: "Marka" is also a word.
    fn called(&self, card: &str, (at, word): &Token) -> bool {
        self.aliases.iter().any(|alias| fits(word, &fold(alias)))
            || (card[at.clone()].starts_with(char::is_uppercase)
                && self
                    .aliases
                    .iter()
                    .map(|alias| alias.strip_suffix('*').unwrap_or(alias))
                    .chain([self.first_name()])
                    .any(|name| case_forms(name).contains(word)))
    }
}

/// A first name in the Polish cases a card may use for a recipient, folded: "Anna", "Anny", "Annie", …; "Marek",
/// "Marka", "Markowi", …. Whole words, never a stem, so "Adrian" does not take in "Adrianie" (to Adriana). Empty for
/// what is no name of at least three letters.
fn case_forms(name: &str) -> Vec<String> {
    const MASCULINE: &[&str] = &["a", "owi", "em", "iem"];
    let name = fold(name);
    if name.chars().count() < 3 || !name.chars().all(char::is_alphabetic) {
        return Vec::new();
    }
    let mut forms = vec![name.clone()];
    let mut add = |stem: &str, endings: &[&str]| forms.extend(endings.iter().map(|ending| format!("{stem}{ending}")));
    if let Some(stem) = name.strip_suffix('a') {
        if stem.ends_with('i') {
            add(stem, &["", "i", "e"]);
        } else {
            add(stem, &["y", "i", "e"]);
            // The dative softens the last consonant.
            let softened = [
                ("d", "dzie"), ("t", "cie"), ("n", "nie"), ("r", "rze"), ("k", "ce"), ("g", "dze"), ("j", "i"),
                ("b", "bie"), ("p", "pie"), ("w", "wie"), ("m", "mie"), ("f", "fie"), ("s", "sie"), ("z", "zie"),
            ];
            for (last, ending) in softened {
                if let Some(start) = stem.strip_suffix(last) {
                    add(start, &[ending]);
                }
            }
        }
    } else if let Some(stem) = name.strip_suffix('y') {
        add(stem, &["ego", "emu", "ym"]);
    } else if let Some(stem) = name.strip_suffix('i') {
        add(stem, &["iego", "iemu", "im"]);
    } else if let Some(stem) = name.strip_suffix('o') {
        add(stem, MASCULINE);
    } else if !name.ends_with(['e', 'u']) {
        add(&name, MASCULINE);
        // "Marek" and "Paweł" lose their e.
        for (last, short) in [("ek", "k"), ("el", "l")] {
            if let Some(start) = name.strip_suffix(last) {
                add(&format!("{start}{short}"), MASCULINE);
            }
        }
    }
    forms
}

/// Whether a text may hold a phone number: a `+` before a digit, or many digits with nothing but separators between.
fn phone(text: &str) -> bool {
    let (mut digits, mut plus) = (0, false);
    for c in text.chars() {
        match c {
            '+' => (digits, plus) = (0, true),
            c if c.is_numeric() => {
                digits += 1;
                if plus || digits >= PHONE_DIGITS {
                    return true;
                }
            }
            ' ' | '-' | '.' | '/' | '(' | ')' | '\u{a0}' => {}
            _ => (digits, plus) = (0, false),
        }
    }
    false
}

/// Whether others read along in this chat, by its id alone.
fn shared(chat: &Chat) -> bool {
    let id = chat.chat_id.to_ascii_lowercase();
    SHARED_CHATS.iter().any(|end| id.ends_with(end))
        || (chat.platform == "telegram" && id.starts_with('-'))
        || (chat.platform == "wechat" && id.starts_with("@@"))
}

/// Whether the first word of a sentence is plainly a verb: "Wdrożyć", "Deploy", "Wyślij".
fn opens(raw: &str, word: &str) -> bool {
    raw.ends_with(['ć', 'Ć'])
        || SEND_VERBS.iter().any(|rule| fits(word, rule))
        || works(&Words::of(raw)).is_some()
}

/// "DPD" or "CSV", as opposed to a name.
fn acronym(raw: &str) -> bool {
    (2..=5).contains(&raw.chars().count()) && !raw.chars().any(char::is_lowercase)
}

impl Team {
    /// The saved team. One that cannot be read excuses nobody.
    pub(crate) fn load(db: &Connection) -> rusqlite::Result<Self> {
        Ok(db
            .query_row("SELECT value FROM bot_state WHERE key=?1", [TEAM], |row| row.get::<_, String>(0))
            .optional()?
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default())
    }

    pub(crate) fn save(&self, db: &Connection) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO bot_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![TEAM, serde_json::to_string(self).unwrap_or_default()],
        )?;
        Ok(())
    }

    /// The team the person sent, or why it cannot be saved.
    pub(crate) fn wanted(value: &Value) -> Result<Self, String> {
        let team: Self = serde_json::from_value(value.clone()).map_err(|_| {
            format!(
                "{TEAM} must be {{\"members\":[{{\"key\",\"name\",\"aliases\":[…],\"chats\":[{{\"platform\",\"account_id\",\"chat_id\"}}]}}],\"groups\":[]}}."
            )
        })?;
        match team.problem() {
            Some(problem) => Err(problem),
            None => Ok(team),
        }
    }

    fn problem(&self) -> Option<String> {
        if !self.groups.is_empty() {
            return Some(format!("{TEAM}: group chats stay with the person, so `groups` must be empty."));
        }
        if self.members.len() > 20 {
            return Some(format!("{TEAM} has at most 20 members."));
        }
        for (at, member) in self.members.iter().enumerate() {
            let earlier = &self.members[..at];
            let key = &member.key;
            if key.is_empty()
                || key.len() > 32
                || !key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                || earlier.iter().any(|other| other.key == *key)
            {
                return Some(format!("{TEAM}: each `key` is 1 to 32 lowercase letters, digits or dashes, and used once."));
            }
            let name = member.name.trim();
            if name.is_empty() || name.chars().count() > 80 || name.contains(char::is_control) {
                return Some(format!("{TEAM}: give {key} a name of 1 to 80 characters on one line."));
            }
            // A shorter stem would name half the dictionary.
            let alias = |alias: &String| {
                let stem = fold(alias.strip_suffix('*').unwrap_or(alias));
                stem.chars().count() >= 3 && stem.chars().all(char::is_alphabetic)
            };
            if member.aliases.len() > 10 || !member.aliases.iter().all(alias) {
                return Some(format!("{TEAM}: give {key} at most 10 aliases, each one word of at least 3 letters, with * for any ending."));
            }
            if member.aliases.is_empty() && case_forms(member.first_name()).is_empty() {
                return Some(format!("{TEAM}: give {key} an alias, or a name that starts with a word of at least 3 letters."));
            }
            if member.chats.is_empty() || member.chats.len() > 5 {
                return Some(format!("{TEAM}: give {key} 1 to 5 chats."));
            }
            for chat in &member.chats {
                let plain = |id: &str| {
                    !id.is_empty() && id.len() <= 200 && !id.contains(|c: char| c.is_whitespace() || c.is_control())
                };
                if !PLATFORMS.iter().any(|(platform, _)| *platform == chat.platform)
                    || !plain(&chat.account_id)
                    || !plain(&chat.chat_id)
                {
                    return Some(format!("{TEAM}: a chat of {key} needs a platform (whatsapp, telegram, wechat or messenger), an account_id and a chat_id."));
                }
                if shared(chat) {
                    return Some(format!("{TEAM}: a chat of {key} is a group. Group chats stay with the person."));
                }
                if earlier.iter().any(|other| other.chats.contains(chat)) {
                    return Some(format!("{TEAM}: a chat of {key} already belongs to another member."));
                }
            }
        }
        None
    }

    pub(super) fn member(&self, key: &str) -> Option<&Member> {
        self.members.iter().find(|member| member.key == key)
    }

    /// The members' names for a sentence: "Ann, Ben or Cid".
    pub(super) fn names(&self) -> Option<String> {
        let names: Vec<String> = self.members.iter().map(|member| super::notes::line(&member.name)).collect();
        match names.split_last()? {
            (last, []) => Some(last.clone()),
            (last, rest) => Some(format!("{} or {last}", rest.join(", "))),
        }
    }

    /// Whom a card, or an answer to one, writes to: exactly one member, named in a sentence with a send verb, and
    /// nobody else. When unsure it is no team send, and the messaging words keep the card with the person.
    pub(super) fn sends(&self, card: &str) -> Option<Sends<'_>> {
        if self.members.is_empty() || card.contains('@') || phone(card) {
            return None;
        }
        let words = Words::of(card);
        if OUTSIDERS.iter().any(|rule| words.has(rule)) {
            return None;
        }
        let clauses = clauses_of(card);
        let named: Vec<&Member> = self
            .members
            .iter()
            .filter(|member| clauses.iter().flatten().any(|token| member.called(card, token)))
            .collect();
        let [member] = named[..] else { return None };
        let verb = |(_, word): &Token| word != SENDGRID.0 && SEND_VERBS.iter().any(|rule| fits(word, rule));
        let called = |token: &Token| member.called(card, token);
        if !clauses.iter().any(|clause| clause.iter().any(verb) && clause.iter().any(called)) {
            return None;
        }
        let stranger = |token: &Token| {
            let (at, said) = token;
            let raw = &card[at.clone()];
            raw.starts_with(char::is_uppercase)
                && !called(token)
                && !PLATFORMS.iter().any(|(platform, _)| said.starts_with(platform))
                && !(said.starts_with("twoj") || said == "ci")
                && !MARKS.contains(&said.as_str())
                && !acronym(raw)
        };
        // Polish may name the recipient first: "Kowalskiemu wysłać to samo co Halinie?"
        let before = |clause: &[Token], at: usize| {
            // "message" and "notification" are nouns too, and in English nobody is named before the verb.
            if ["messag", "notif"].iter().any(|noun| clause[at].1.starts_with(noun)) {
                return false;
            }
            let other = |token: &Token| stranger(token) && !LEADS.contains(&token.1.as_str());
            if clause[..at].iter().any(|token| other(token) && DATIVES.iter().any(|end| token.1.ends_with(end))) {
                return true;
            }
            // Back from the verb to where its part of the sentence starts. A conjunction or a comma before a name
            // joins recipients instead ("Basi i Halinie wysłać").
            let (mut name, mut joined) = (false, false);
            for here in (0..at).rev() {
                if CONJUNCTIONS.contains(&word(clause, here)) || comma(card, clause, here + 1) {
                    if !name {
                        return false;
                    }
                    joined = true;
                }
                if CONJUNCTIONS.contains(&word(clause, here)) {
                    continue;
                }
                let token = &clause[here];
                let raw = &card[token.0.clone()];
                name = raw.starts_with(char::is_uppercase);
                // Every sentence starts with a capital, so its first word says less.
                if other(token) && (here > 0 || ((joined || at <= 2) && !opens(raw, &token.1))) {
                    return true;
                }
            }
            false
        };
        let others = clauses.iter().any(|clause| {
            (0..clause.len()).any(|at| {
                verb(&clause[at])
                    && (before(clause, at)
                        || (at + 1..clause.len()).any(|next| {
                            (next <= at + RECIPIENT_REACH || JOINS.contains(&clause[next - 1].1.as_str()))
                                && stranger(&clause[next])
                        }))
            })
        });
        if others {
            return None;
        }
        // The messenger the card names, else the member's first chat.
        let chat = member
            .chats
            .iter()
            .find(|chat| words.has(&format!("{}*", chat.platform)))
            .or_else(|| member.chats.first())?;
        Some(Sends { member, chat })
    }
}
