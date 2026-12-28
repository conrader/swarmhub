//! An unanswered `choices` card goes to the main bot (Jarvis), so routine work does not wait for hours.
//!
//! - When: once the card has waited `card_jarvis_fallback_minutes` (10; 0 never), or at once while the person is
//!   offline (`card_jarvis_offline_immediate`): no app has asked this server for anything for more than
//!   `person_offline_grace_minutes` (5). After a start the person counts as just seen.
//! - What: only `choices` cards of `bot_cards`, never a draft, never a card of the main bot itself, never a card
//!   the server posted (a quota choice). `classify` fails closed: a card goes to the main bot only when its own
//!   words name routine internal work and neither it nor its reply shows a hard brake. Anything else waits for the
//!   person, exactly as before.
//! - How: one ask (`bot_messages`) from the card's bot to the main bot, once per card. One undelivered ask at a
//!   time and `MAX_OPEN` unanswered ones, so a busy main bot is not woken again and again. The same question of the
//!   same bot is not put to it twice within `SAME_TOPIC_MS`; a card that asks an open one again takes over its ask.
//! - The answer (`bot reply ID TEXT`) goes to the card's bot and withdraws the card. `ESCALATE_PERSON` or a decline
//!   leaves the card open for the person and is final. No answer in time leaves it open too, and asks nobody again.
//! - The person always wins: `card_life::close_at` ends the ask as soon as the card closes, and an answer first
//!   looks for anything the person wrote that no tick has seen yet. All of it is one SQLite write transaction.
//! - A card's own default (`bot_card_defaults`) goes first: while one waits, is queued or was sent, there is no
//!   fallback. (Defaults are disabled, and `card_defaults::tick` settles the old ones.)
//!
//! `bot_card_fallbacks` keeps what was decided for each card, for the daily audit.

use super::card_defaults::{asked, same_question};
use super::rules::{self, About, Closing, Message, Post};
use super::{Bot, Ctx, blocks, card_life, notes, quota_fallback, todo_autotrack};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicI64, Ordering};

const MINUTE_MS: i64 = 60_000;
/// The same question of the same bot goes to the main bot at most once in this time.
pub(crate) const SAME_TOPIC_MS: i64 = 10 * MINUTE_MS;
/// Cards the main bot has been asked about and not answered yet, at most.
const MAX_OPEN: i64 = 3;
/// What the main bot replies when the person must decide after all.
pub(crate) const ESCALATE: &str = "ESCALATE_PERSON";
/// The history code of what the main bot decided for the person.
pub(crate) const CODE: &str = "card_fallback";
/// A card with more text than this is not summed up for the main bot: the person reads it.
const CARD_CHARS: usize = 2_500;

// ---- Settings.

/// Kept under its own key, not in `bots::Settings`, for the same reason as `triggers::Quiet`: a server from before
/// this one must still read the saved settings after a rollback.
const CONFIG_KEY: &str = "card_jarvis_fallback";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Config {
    pub card_jarvis_fallback_minutes: u64,
    pub card_jarvis_offline_immediate: bool,
    pub person_offline_grace_minutes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self { card_jarvis_fallback_minutes: 10, card_jarvis_offline_immediate: true, person_offline_grace_minutes: 5 }
    }
}

/// The numbers among the settings, with their lowest and highest values.
pub(crate) const BOUNDS: [(&str, u64, u64); 2] =
    [("card_jarvis_fallback_minutes", 0, 1_440), ("person_offline_grace_minutes", 1, 1_440)];
const OFFLINE_IMMEDIATE: &str = "card_jarvis_offline_immediate";
/// Every settings name kept here.
pub(crate) const NAMES: [&str; 3] = [BOUNDS[0].0, OFFLINE_IMMEDIATE, BOUNDS[1].0];

impl Config {
    pub(crate) fn load(db: &Connection) -> rusqlite::Result<Self> {
        Ok(db
            .query_row("SELECT value FROM bot_state WHERE key=?1", [CONFIG_KEY], |row| row.get::<_, String>(0))
            .optional()?
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default())
    }

    pub(crate) fn save(&self, db: &Connection) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO bot_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![CONFIG_KEY, serde_json::to_string(self).unwrap_or_default()],
        )?;
        Ok(())
    }

    /// These settings with the wanted ones applied, or why they cannot be saved. Other keys are left alone.
    pub(crate) fn with(self, wanted: &Map<String, Value>) -> Result<Self, String> {
        let mut config = self;
        let numbers = [&mut config.card_jarvis_fallback_minutes, &mut config.person_offline_grace_minutes];
        for ((name, low, high), field) in BOUNDS.iter().zip(numbers) {
            if let Some(value) = wanted.get(*name) {
                *field = value
                    .as_u64()
                    .filter(|minutes| (*low..=*high).contains(minutes))
                    .ok_or_else(|| format!("{name} must be a whole number of minutes from {low} to {high}."))?;
            }
        }
        if let Some(value) = wanted.get(OFFLINE_IMMEDIATE) {
            config.card_jarvis_offline_immediate =
                value.as_bool().ok_or_else(|| format!("{OFFLINE_IMMEDIATE} must be true or false."))?;
        }
        Ok(config)
    }

    /// Adds these settings to the fleet settings the app reads.
    pub(crate) fn show(&self, shown: &mut Value) {
        shown[BOUNDS[0].0] = json!(self.card_jarvis_fallback_minutes);
        shown[OFFLINE_IMMEDIATE] = json!(self.card_jarvis_offline_immediate);
        shown[BOUNDS[1].0] = json!(self.person_offline_grace_minutes);
    }
}

// ---- Whether the person is there.

/// When one of the person's apps last asked this server for something. Not saved: after a start the person counts
/// as just seen, so a restart alone never makes them offline.
pub(crate) struct Presence(AtomicI64);

impl Default for Presence {
    fn default() -> Self {
        Self(AtomicI64::new(crate::history::now()))
    }
}

impl Presence {
    /// A request with the workspace's access token. Only the apps (`X-SwarmHub-App`) and a browser
    /// (`Sec-Fetch-Mode`) count, not a script that holds the token.
    pub(crate) fn seen(&self, headers: &axum::http::HeaderMap, now: i64) {
        if headers.contains_key("x-swarmhub-app") || headers.contains_key("sec-fetch-mode") {
            self.0.fetch_max(now, Ordering::Relaxed);
        }
    }

    pub(crate) fn last_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

// ---- The hard-brake guard.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Routine internal work by the card's own words: the main bot may answer it.
    Routine,
    /// The person decides, and why.
    Person(&'static str),
}

const AMBIGUOUS: &str = "ambiguous";
const SPEND: &str = "customer_billing_or_charge";
const OUTBOUND: &str = "external_outbound_send";

/// Words that keep a card with the person, by hard brake (`bot_agent_settings::HardBrake` names where there is
/// one). They apply whatever hard brakes are configured. `x*` is any word starting with x. A word after `~` is
/// too common in a bot's prose to mean anything there, so it counts only in the card itself. Polish is written
/// without its marks (`fold`). A word too many here costs a wait; a word too few lets a hard brake through.
const BRAKES: &[(&str, &[&str])] = &[
    ("hard_brake_flag", &["hard brake*", "hardbrake*"]),
    (SPEND, &[
        "pay", "pays", "paid", "paying", "payment*", "payout*", "payable*", "prepay*", "repay*", "invoic*", "refund*",
        "reimburs*", "purchas*", "buy", "buys", "buying", "bought", "~order", "~orders", "~ordering", "~subscri*",
        "subscription*", "billing", "billed", "~bill", "~bills", "charge", "charges", "charged", "charging",
        "~transfer*", "~wire", "stripe*", "paypal*", "revolut*", "bank*", "iban", "~credit*", "~debit*", "money",
        "~spend*", "~spent", "~cost*", "~pric*", "~fee", "~fees", "~budget*", "~quota*", "~discount*", "donat*",
        "~deposit*", "~expens*", "~financ*", "~fund*", "~invest", "~investment*", "top up", "topup*", "~book",
        "~booking*", "~reserv*", "hotel*", "~flight*", "~rent*", "pln", "usd", "eur", "gbp", "chf", "thb", "jpy",
        "cny", "~btc", "~eth", "~usdt", "zl", "zloty*", "baht*", "dollar*", "euro", "euros",
        "zapla*", "placi*", "platn*", "oplac*", "oplat*", "przelew*", "faktur*", "rachun*", "zakup*", "kup", "kupi*",
        "kupn*", "zwrot*", "zamow*", "pieniad*", "pieniedz*", "~koszt*", "~cen", "~cena", "~ceny", "~cene",
        "abonament*", "subskryp*", "wydat*", "~budzet*", "kaucj*", "zaliczk*", "~rezerw*", "~wplac*", "wplat*",
        "wyplat*",
    ]),
    (OUTBOUND, &[
        "~send*", "~sent", "~resend*", "send it", "send the", "send this", "~email*", "~e mail*", "~mail*", "~gmail*",
        "~outlook", "~smtp", "~whatsapp*", "~telegram*", "~wechat*", "~messenger*", "~slack*", "~discord*",
        "linkedin*", "~twitter*", "tweet*", "~facebook*", "~instagram*", "~tiktok*", "~youtube*", "~reddit*", "~sms*",
        "~imessage*", "~dm", "~dms", "outreach*", "newsletter*", "~campaign*", "~customer*", "~client*", "~vendor*",
        "~supplier*", "~partner*", "~contact*", "~invit*", "~publish*", "~public*", "~post", "~posts", "~posting",
        "~posted", "~announc*", "~broadcast*", "~share*", "~sharing", "~forward*", "~notif*", "~messag*",
        "~respond*", "~reply*", "~replies", "~upload*", "~submit*", "~submission*", "~social", "~press", "~phone*",
        "~external*", "~open source*",
        "wyslij*", "~wysla*", "~wysyl*", "~wiadomosc*", "~klient*", "~kontrahent*", "~dostawc*", "~opublik*",
        "~publik*", "~udostepn*", "~zapros*", "~zaprasz*", "~odpisz*", "~odpowiedz*", "~powiadom*", "~napisz*",
        "~skontakt*", "~zadzwon*", "~oglos*",
    ]),
    ("prod_secret_mutation", &[
        "password*", "passwd*", "passphrase*", "passcode*", "passkey*", "~secret*", "credential*", "api key*",
        "apikey*", "private key*", "access key*", "access token*", "api token*", "refresh token*", "~key", "~keys",
        "~token*", "~bearer", "oauth*", "2fa", "mfa", "totp*", "otp", "otps", "one time code*", "verification code*",
        "~login*", "~log in", "~logged in", "~logout*", "~sign in", "~signin*", "~signed in", "~signup*", "~sign up",
        "captcha*", "recaptcha*", "~auth", "~authent*", "~authoriz*", "~authoris*", "~cert", "~certs",
        "~certificat*", "~ssh", "~gpg", "~pgp", "~vault*", "~permission*", "~privileg*", "~access*", "~grant*",
        "~revok*", "~rotat*", "~cookie*", "~env", "~dotenv", "~sudo", "~bypass*", "~overrid*", "~guardrail*",
        "~sandbox*", "~sso", "seed phrase*", "~account*", "~security",
        "haslo", "hasla", "haslem", "~klucz*", "~logowan*", "~zalog*", "~dostep*", "~uprawn*", "poswiadczen*",
        "~konto", "~konta", "~kontem", "~koncie",
    ]),
    ("irreversible_unique_data_loss", &[
        "~delet*", "~remov*", "~drop*", "~wip*", "~eras*", "~purg*", "~destroy*", "~destruct*", "~truncat*",
        "~reset*", "~overwrit*", "~forc*", "~discard*", "~prun*", "~uninstall*", "~rm", "rm rf", "~clean*", "~clear*",
        "irreversibl*", "~permanent*", "unrecoverabl*", "data loss", "~lose", "~loses", "~loss", "~lost",
        "~databas*", "~db", "~migrat*", "~restor*", "~backup*", "~format", "drop table*", "drop database*",
        "delete user*", "delete all", "delete the user*", "~data", "~volume*",
        "~usun*", "~usuw*", "~skas*", "~kasow*", "~kasuj*", "~wyczysc*", "~czysc*", "~nadpis*", "nieodwracaln*",
        "~przywroc*", "~baza", "~baze", "~bazy", "~danych", "~dane",
    ]),
    ("legal_tax_or_hr", &[
        "legal*", "law", "laws", "lawyer*", "attorney*", "solicitor*", "~court*", "lawsuit*", "litigat*", "~sue",
        "~contract*", "~agreement*", "nda", "ndas", "~gdpr", "~rodo", "tax", "taxes", "taxed", "taxation", "vat",
        "~pit", "~cit", "zus", "ksef", "jpk", "pcc", "epu", "~complian*", "~licens*", "~licenc*", "trademark*",
        "patent*", "~copyright*", "notar*", "~sign", "~signs", "~signed", "~signing", "~signature*", "docusign*",
        "~terms", "~policy", "~policies", "~hr", "employee*", "employment*", "~employ*", "~hire*", "~hiring",
        "~fire", "~fired", "~firing", "~candidate*", "salar*", "payroll*", "~terminat*", "~resign*", "~visa*",
        "passport*", "immigrat*", "insuranc*", "~medical*", "~doctor*", "~patient*",
        "prawn*", "~prawo", "~sad", "~sadu", "sadow*", "~sadzie", "~umow*", "~podpis*", "podat*", "pozew*", "pozwu",
        "zatrudn*", "zwolnien*", "~zwoln*", "wynagrodz*", "~pracowni*", "~urzad*", "~urzed*", "ubezpiecz*",
        "komornik*", "egzekuc*",
    ]),
];

/// Reaches the person's running systems: not a hard brake by name, but not clearly routine either.
const UNCLEAR: &[&str] = &[
    "deploy*", "redeploy*", "releas*", "~ship*", "rollout*", "roll out", "rollback*", "roll back", "~prod",
    "production", "~live", "wdroz*", "wdraz*", "wyda*",
];

/// Routine internal work. A card that names none of it is ambiguous ("Go ahead?"), and stays with the person.
const ROUTINE: &[&str] = &[
    "merge*", "merging", "rebas*", "branch*", "commit*", "pr", "prs", "pull request*", "cherry pick*", "worktree*",
    "test", "tests", "testing", "tested", "retest*", "retry*", "rerun*", "lint*", "refactor*", "build*", "rebuild*",
    "compil*", "ci", "review*", "docs", "documentation", "readme", "renam*", "helper*", "todo*", "subtask*",
    "backlog*", "priorit*", "fix", "fixes", "fixing", "bug*", "patch*", "ui", "layout*", "prototyp*", "spec", "specs",
    "investigat*", "debug*", "benchmark*", "implement*", "cache*", "caching", "module*", "galaz*", "testy", "testow*",
    "zadani*", "napraw*", "popraw*", "dokumentac*", "refaktor*",
];

/// Lower case without Polish marks, combining marks or invisible characters, which could split or hide a word.
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| {
            !matches!(c, '\u{ad}' | '\u{300}'..='\u{36f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}' | '\u{feff}')
        })
        .map(|c| match c {
            'ą' => 'a',
            'ć' => 'c',
            'ę' => 'e',
            'ł' => 'l',
            'ń' => 'n',
            'ó' => 'o',
            'ś' => 's',
            'ź' | 'ż' => 'z',
            other => other,
        })
        .collect()
}

/// The words of a text, each with a space on both sides.
fn spaced(text: &str) -> String {
    let folded = fold(text);
    let words: Vec<&str> = folded.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).collect();
    format!(" {} ", words.join(" "))
}

/// A text as the word lists read it: its words as written, and again with `sendEmail`, `100USD` and `PLN5` split.
struct Words {
    whole: String,
    split: String,
}

impl Words {
    fn of(text: &str) -> Self {
        let visible: Vec<char> = text
            .chars()
            .filter(|c| {
                !matches!(c, '\u{ad}' | '\u{300}'..='\u{36f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{2069}' | '\u{feff}')
            })
            .collect();
        let mut apart = String::with_capacity(text.len() + 16);
        for (i, &c) in visible.iter().enumerate() {
            if let Some(&last) = i.checked_sub(1).and_then(|j| visible.get(j)) {
                let next = visible.get(i + 1).copied();
                let acronym_word = last.is_uppercase() && c.is_uppercase() && next.is_some_and(char::is_lowercase);
                if (last.is_lowercase() && c.is_uppercase())
                    || acronym_word
                    || (last.is_alphabetic() && c.is_numeric())
                    || (last.is_numeric() && c.is_alphabetic())
                {
                    apart.push(' ');
                }
            }
            apart.push(c);
        }
        Self { whole: spaced(text), split: spaced(&apart) }
    }

    fn has(&self, rule: &str) -> bool {
        let wanted = match rule.strip_suffix('*') {
            Some(start) => format!(" {start}"),
            None => format!(" {rule} "),
        };
        self.whole.contains(&wanted) || self.split.contains(&wanted)
    }
}

/// The first hard brake a text shows. `own`: the text is a card or an answer to one, so the common words count too.
fn brake(text: &str, own: bool) -> Option<&'static str> {
    if text.contains(['$', '€', '£', '¥', '฿', '₿', '₩', '₹', '₽']) {
        return Some(SPEND);
    }
    // The messenger, as opposed to a line of code.
    if own && text.split(|c: char| !c.is_alphanumeric()).any(|word| word == "LINE") {
        return Some(OUTBOUND);
    }
    let words = Words::of(text);
    let shows = |rule: &&str| match rule.strip_prefix('~') {
        Some(common) => own && words.has(common),
        None => words.has(rule),
    };
    if let Some((name, _)) = BRAKES.iter().find(|(_, rules)| rules.iter().any(|rule| shows(rule))) {
        return Some(*name);
    }
    // Letters of another script (Thai, Cyrillic look-alikes) are words these lists cannot read.
    let unread = text.chars().any(|c| c.is_alphabetic() && c > '\u{24f}');
    let unclear = (own && text.contains('@')) || UNCLEAR.iter().any(|rule| shows(rule));
    (unread || unclear).then_some(AMBIGUOUS)
}

/// Who decides a card with this question and these options, asked in `reply` (its visible text).
pub(crate) fn classify(question: &str, options: &str, reply: &str) -> Class {
    let card = format!("{question}\n{options}");
    if let Some(name) = brake(&card, true).or_else(|| brake(reply, false)) {
        return Class::Person(name);
    }
    let words = Words::of(&card);
    if options.trim().is_empty()
        || card.chars().count() > CARD_CHARS
        || !ROUTINE.iter().any(|rule| words.has(rule))
    {
        return Class::Person(AMBIGUOUS);
    }
    Class::Routine
}

// ---- Asking the main bot.

/// Decides once for every open card that has no row yet.
fn classify_new(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    type Row = (i64, String, String, Option<String>, i64, Option<String>, Option<String>);
    let new: Vec<Row> = ctx
        .db
        .prepare_cached(
            "SELECT c.id,c.bot,c.question,c.options,c.posted_ms,j.text,j.detail
             FROM bot_cards c LEFT JOIN journal j ON j.id=c.reply
             WHERE c.state='open' AND c.kind='choice'
               AND NOT EXISTS (SELECT 1 FROM bot_card_fallbacks f WHERE f.card=c.id)
             ORDER BY c.id",
        )?
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?))
        })?
        .collect::<Result<_, _>>()?;
    if new.is_empty() {
        return Ok(());
    }
    let main = super::main_bot(ctx.db)?.map(|bot| bot.id);
    for (card, bot, question, options, posted_ms, reply, detail) in new {
        let options = options.unwrap_or_default();
        let system = detail.as_deref() == Some("quota_choice") || options.lines().any(quota_fallback::is_choice);
        let (braked, why) = if main.as_deref() == Some(bot.as_str()) {
            (false, Some("main_bot"))
        } else if system {
            (true, Some("system"))
        } else {
            // A reply that cannot be read says nothing about its card.
            match reply.map_or(Class::Person(AMBIGUOUS), |text| classify(&question, &options, &blocks::visible(&text))) {
                Class::Routine => (false, None),
                Class::Person(why) => (true, Some(why)),
            }
        };
        ctx.db.execute(
            "INSERT OR IGNORE INTO bot_card_fallbacks (card,bot,asked_ms,eligible,hard_brake_blocked,blocked_by,created_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![card, bot, posted_ms, why.is_none(), braked, why, ctx.now],
        )?;
    }
    Ok(())
}

struct Card {
    id: i64,
    bot: String,
    reply: i64,
    ordinal: i64,
    question: String,
    options: String,
    state: String,
    asked_ms: i64,
    reason: Option<String>,
}

const CARD: &str = "SELECT c.id,c.bot,c.reply,c.card,c.question,coalesce(c.options,''),c.state,f.asked_ms,f.fallback_reason
     FROM bot_card_fallbacks f JOIN bot_cards c ON c.id=f.card";

fn read_card(row: &rusqlite::Row<'_>) -> rusqlite::Result<Card> {
    Ok(Card {
        id: row.get(0)?,
        bot: row.get(1)?,
        reply: row.get(2)?,
        ordinal: row.get(3)?,
        question: row.get(4)?,
        options: row.get(5)?,
        state: row.get(6)?,
        asked_ms: row.get(7)?,
        reason: row.get(8)?,
    })
}

/// One tick's work, isolated: an error here is logged and undone alone, never the rest of the tick. `seen_ms`:
/// when the person was last there (`Presence`).
pub(crate) fn tick(ctx: &Ctx<'_>, seen_ms: i64) -> rusqlite::Result<()> {
    card_life::isolated(ctx, "card_fallback", "put unanswered cards to the main bot", || run(ctx, seen_ms).map(|_| ()));
    Ok(())
}

fn minutes(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX).saturating_mul(MINUTE_MS)
}

/// Puts the cards that are due to the main bot, oldest question first. Returns how many.
pub(crate) fn run(ctx: &Ctx<'_>, seen_ms: i64) -> rusqlite::Result<usize> {
    classify_new(ctx)?;
    let config = Config::load(ctx.db)?;
    let offline =
        config.card_jarvis_offline_immediate && ctx.now - seen_ms > minutes(config.person_offline_grace_minutes);
    if !offline && config.card_jarvis_fallback_minutes == 0 {
        return Ok(0);
    }
    let Some(main) = super::main_bot(ctx.db)?.filter(|bot| bot.takes_messages && !bot.sleeping) else {
        return Ok(0);
    };
    let waiting: Vec<Card> = ctx
        .db
        .prepare_cached(&format!(
            "{CARD} WHERE c.state='open' AND c.kind='choice' AND f.eligible=1 AND f.hard_brake_blocked=0
               AND f.fallback_ms IS NULL AND f.jarvis_escalated=0
               AND NOT EXISTS (SELECT 1 FROM bot_card_defaults d
                               WHERE d.reply=c.reply AND d.card=c.card AND d.state IN ('waiting','queued','sent'))
             ORDER BY f.asked_ms,c.id"
        ))?
        .query_map([], read_card)?
        .collect::<Result<_, _>>()?;
    let mut sent = 0;
    for card in waiting {
        let reason = if offline {
            "person_offline"
        } else if ctx.now - card.asked_ms >= minutes(config.card_jarvis_fallback_minutes) {
            "timeout"
        } else {
            continue;
        };
        if !room(ctx.db)? {
            break;
        }
        // The person turned messages to other bots off for this bot: its card is not passed on either.
        let Some(origin) = super::one(ctx.db, &card.bot)?.filter(|bot| !bot.main && bot.may_message && !bot.sleeping)
        else {
            continue;
        };
        if origin.id == main.id
            || card_life::person_answer(ctx.db, &origin, card.reply, &card.question, true)?.is_some()
            || asked_lately(ctx, &card)?
        {
            continue;
        }
        ask(ctx, &main, &origin, &card, reason, config.card_jarvis_fallback_minutes)?;
        sent += 1;
    }
    Ok(sent)
}

/// Whether the main bot can take another card: the last one reached it, and it is not behind on several.
fn room(db: &Connection) -> rusqlite::Result<bool> {
    let (open, undelivered): (i64, i64) = db.query_row(
        "SELECT count(*),count(*) FILTER (WHERE m.delivered_ms IS NULL)
         FROM bot_messages m JOIN bot_card_fallbacks f ON f.fallback_msg_id=m.id WHERE m.state='open'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(undelivered == 0 && open < MAX_OPEN)
}

/// Whether this bot's same question went to the main bot within `SAME_TOPIC_MS`, whatever its options were.
fn asked_lately(ctx: &Ctx<'_>, card: &Card) -> rusqlite::Result<bool> {
    let lately: Vec<String> = ctx
        .db
        .prepare_cached(
            "SELECT c.question FROM bot_card_fallbacks f JOIN bot_cards c ON c.id=f.card
             WHERE f.bot=?1 AND f.fallback_ms>?2 AND f.card!=?3",
        )?
        .query_map(params![card.bot, ctx.now - SAME_TOPIC_MS, card.id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mine = same_question(&card.question);
    Ok(lately.iter().any(|question| same_question(question) == mine))
}

fn ask(ctx: &Ctx<'_>, main: &Bot, origin: &Bot, card: &Card, reason: &str, after: u64) -> rusqlite::Result<i64> {
    let reply: String = ctx
        .db
        .query_row("SELECT text FROM journal WHERE id=?1", [card.reply], |row| row.get(0))
        .optional()?
        .unwrap_or_default();
    let recommended = asked(&blocks::visible(&reply))
        .into_iter()
        .find(|asked| asked.ordinal == card.ordinal && asked.question == card.question)
        .and_then(|asked| asked.recommended);
    let options: Vec<String> =
        card.options.lines().enumerate().map(|(index, option)| format!("{}. {option}", index + 1)).collect();
    let text = format!(
        "Card #{} of \"{}\" waits for the person. Reason: {}.\nQuestion: {}\nOptions:\n{}\nRecommended: {}\n\
         Decide it for the person within your operational mandate: reply with one option, or with a concrete directive.\n\
         If it is really a hard brake (money, anything sent outside, secrets or sign-in, data loss, legal, tax or \
         employment), or you are not sure, reply {ESCALATE}: the card then stays open for the person.",
        card.id,
        notes::line(&origin.name),
        if reason == "timeout" { format!("timeout_{after}m") } else { reason.to_owned() },
        card.question,
        options.join("\n"),
        recommended.as_deref().unwrap_or("none"),
    );
    // Anchored to the card's reply, which is no task: no later message of the bot joins this piece of work.
    let work: i64 = ctx.db.query_row(
        "INSERT INTO bot_work (started_by,owner,origin,anchor,chain,started_ms) VALUES (?1,?1,'none',?2,?3,?4) RETURNING id",
        params![origin.id, card.reply, serde_json::to_string(&[&origin.id, &main.id]).unwrap_or_default(), ctx.now],
        |row| row.get(0),
    )?;
    let id: i64 = ctx.db.query_row(
        "INSERT INTO bot_messages (work,kind,sender,receiver,text,state,via,sent_ms)
         VALUES (?1,'ask',?2,?3,?4,'open','card_fallback',?5) RETURNING id",
        params![work, origin.id, main.id, text, ctx.now],
        |row| row.get(0),
    )?;
    for bot in [&origin.id, &main.id] {
        rules::entry(ctx, bot, "message", &text, About { code: Some("ask"), message: Some(id), ..About::default() }, false, false)?;
    }
    rules::post(ctx, Post {
        bot: &main.id,
        text: &notes::card_fallback(ctx.cmd, &origin.name, id, &text),
        cause: "message",
        message: Some(id),
        work: Some(work),
        ..Post::default()
    })?;
    ctx.db.execute(
        "UPDATE bot_card_fallbacks SET fallback_reason=?2,fallback_ms=?3,fallback_msg_id=?4 WHERE card=?1 AND fallback_ms IS NULL",
        params![card.id, reason, ctx.now, id],
    )?;
    Ok(id)
}

// ---- What becomes of it.

/// The card this ask is about, if it is one of ours.
pub(super) fn card_of(db: &Connection, message: i64) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached("SELECT card FROM bot_card_fallbacks WHERE fallback_msg_id=?1")?
        .query_row([message], |row| row.get(0))
        .optional()
}

/// `new` asks what the open card `old` asked, which is about to close as replaced. The clock keeps running from
/// the first time, a card the main bot gave back stays with the person, and an unanswered ask is now about `new`:
/// the main bot is not asked twice. When `new` may not go to the main bot, the ask ends with `old`.
pub(super) fn inherit(ctx: &Ctx<'_>, old: i64, new: i64) -> rusqlite::Result<()> {
    classify_new(ctx)?;
    ctx.db.execute(
        "UPDATE bot_card_fallbacks SET
             asked_ms=min(asked_ms,coalesce((SELECT asked_ms FROM bot_card_fallbacks WHERE card=?1),asked_ms)),
             jarvis_escalated=max(jarvis_escalated,coalesce((SELECT jarvis_escalated FROM bot_card_fallbacks WHERE card=?1),0))
         WHERE card=?2",
        params![old, new],
    )?;
    let open: Option<(String, i64, i64)> = ctx
        .db
        .query_row(
            "SELECT f.fallback_reason,f.fallback_ms,f.fallback_msg_id
             FROM bot_card_fallbacks f JOIN bot_messages m ON m.id=f.fallback_msg_id
             WHERE f.card=?1 AND m.state IN ('open','expired') AND f.obsolete_ms IS NULL
               AND EXISTS (SELECT 1 FROM bot_card_fallbacks n WHERE n.card=?2 AND n.eligible=1 AND n.fallback_ms IS NULL)",
            params![old, new],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((reason, at, message)) = open {
        ctx.db.execute(
            "UPDATE bot_card_fallbacks SET fallback_reason=NULL,fallback_ms=NULL,fallback_msg_id=NULL,obsolete_ms=?2 WHERE card=?1",
            params![old, ctx.now],
        )?;
        ctx.db.execute(
            "UPDATE bot_card_fallbacks SET fallback_reason=?2,fallback_ms=?3,fallback_msg_id=?4 WHERE card=?1",
            params![new, reason, at, message],
        )?;
    } else {
        ctx.db.execute(
            "UPDATE bot_card_fallbacks SET jarvis_escalated=1
             WHERE card=?2 AND EXISTS (
                 SELECT 1 FROM bot_card_fallbacks f JOIN bot_messages m ON m.id=f.fallback_msg_id
                 WHERE f.card=?1 AND f.fallback_ms IS NOT NULL AND m.state='stopped'
             )",
            params![old, new],
        )?;
    }
    Ok(())
}

/// Card `card` closed (`card_life::close_at`), and not by the main bot's answer: what the main bot was asked no
/// longer matters. An ask it has not read is not typed, and an answer that still comes is refused.
pub(super) fn card_closed(db: &Connection, now: i64, card: i64) -> rusqlite::Result<()> {
    let message: Option<i64> = db
        .query_row(
            "SELECT fallback_msg_id FROM bot_card_fallbacks
             WHERE card=?1 AND fallback_msg_id IS NOT NULL AND resolved_by_jarvis_ms IS NULL
               AND jarvis_escalated=0 AND obsolete_ms IS NULL",
            [card],
            |row| row.get(0),
        )
        .optional()?;
    let Some(message) = message else { return Ok(()) };
    db.execute("UPDATE bot_card_fallbacks SET obsolete_ms=?2 WHERE card=?1", params![card, now])?;
    let receiver: Option<String> = db
        .query_row("SELECT receiver FROM bot_messages WHERE id=?1 AND state='open'", [message], |row| row.get(0))
        .optional()?;
    let Some(receiver) = receiver else { return Ok(()) };
    db.execute("UPDATE bot_messages SET state='stopped',ended_ms=?2,deadline_ms=NULL WHERE id=?1", params![message, now])?;
    db.execute(
        "UPDATE bot_outbox SET state='dropped',detail='The card closed first.' WHERE cause='message' AND message=?1 AND state='pending'",
        [message],
    )?;
    todo_autotrack::on_exchange_dismissed(db, &receiver, message, "ask", "The card closed first", now)?;
    Ok(())
}

/// The option an answer names: its words (any case, quotes and end punctuation dropped) or its number.
fn picked<'a>(options: &'a str, answer: &str) -> Option<&'a str> {
    let said = same_question(answer.trim().trim_matches(|c| matches!(c, '"' | '“' | '”' | '\'' | '`')));
    let options: Vec<&str> = options.lines().collect();
    options.iter().copied().find(|option| same_question(option) == said).or_else(|| {
        let number: usize = said.strip_prefix("option ").unwrap_or(&said).trim().parse().ok()?;
        options.get(number.checked_sub(1)?).copied()
    })
}

/// The main bot answers the ask `about` for card `card` (`rules::close`). `Ok` is what its agent reads; an `Err`
/// says why nothing was sent.
pub(super) fn close(
    ctx: &Ctx<'_>,
    bot: &Bot,
    about: &Message,
    card: i64,
    closing: Closing<'_>,
    via: &str,
) -> rusqlite::Result<Result<String, String>> {
    let id = about.id;
    let card = ctx.db.query_row(&format!("{CARD} WHERE f.card=?1"), [card], read_card)?;
    let over = |why: &str| Ok(Err(format!("Card #{} {why}, so nothing was sent for ask #{id}.", card.id)));
    if card.state != "open" {
        return over("is no longer open: the person answered it or it closed another way");
    }
    let Some(origin) = super::one(ctx.db, &card.bot)? else {
        return over("belongs to a bot that was removed");
    };
    // The person may have written a moment ago, before any tick looked at the card.
    if let Some(state) = card_life::person_answer(ctx.db, &origin, card.reply, &card.question, true)? {
        card_life::close_at(ctx.db, ctx.now, card.id, state, None)?;
        return over("was answered by the person first");
    }
    // A late answer still helps while the card waits. One the main bot gave back, or whose ask was stopped, is over.
    if !bot.main || !matches!(about.state.as_str(), "open" | "expired") {
        return over("is left to the person");
    }
    let answer = match closing {
        Closing::Accept => {
            return Ok(Err(format!(
                "An ask needs an answer, not an acceptance: {} bot reply {id} \"THE OPTION\", or \"{ESCALATE}\".",
                ctx.cmd
            )));
        }
        Closing::Decline(why) => {
            return escalate(ctx, bot, &origin, about, &card, rules::clean(why, 600).as_deref().unwrap_or(ESCALATE), via);
        }
        Closing::Reply(text) => match rules::clean(text, blocks::ANSWER_CHARS) {
            Some(text) => text,
            None => return Ok(Err("Write the answer: plain text, up to 6000 characters.".into())),
        },
    };
    if answer.to_uppercase().contains(ESCALATE) {
        return escalate(ctx, bot, &origin, about, &card, &answer, via);
    }
    let choice = match picked(&card.options, &answer) {
        Some(option) => option.to_owned(),
        // The card was routine; a directive in the main bot's own words must be as well.
        None => match brake(&answer, true) {
            Some(name) => {
                return Ok(Err(format!(
                    "Nothing was sent: your answer to ask #{id} is not one of the card's options and may touch a hard brake ({name}). Reply with exactly one option, or with {ESCALATE} to leave the card to the person."
                )));
            }
            None => answer,
        },
    };
    let main = notes::line(&bot.name);
    let short = quota_fallback::one_line(&choice);
    let how = if card.reason.as_deref() == Some("timeout") { "timeout" } else { "offline" };
    let reply = rules::back(ctx, about, "reply", &choice, via)?;
    rules::close_message(ctx, id, "answered")?;
    // Before the card closes: `card_closed` leaves a resolved card alone.
    ctx.db.execute(
        "UPDATE bot_card_fallbacks SET resolved_by_jarvis_ms=?2,choice=?3 WHERE card=?1",
        params![card.id, ctx.now, choice],
    )?;
    card_life::close_at(
        ctx.db,
        ctx.now,
        card.id,
        "withdrawn",
        Some(&format!("Resolved by {main} ({how} fallback): {short}")),
    )?;
    todo_autotrack::on_exchange_answered(ctx.db, &bot.id, about.work, id, &about.kind, &choice, ctx.now)?;
    rules::post(ctx, Post {
        bot: &origin.id,
        text: &notes::card_fallback_answer(&bot.name, card.id, &quota_fallback::one_line(&card.question), &choice),
        cause: "outcome",
        message: Some(reply),
        work: Some(about.work),
        ..Post::default()
    })?;
    let why = if how == "timeout" { "you had not answered" } else { "you were offline" };
    record(ctx, &origin, reply, &format!(
        "{main} answered card #{} for you ({why}): \"{}\" → {short}",
        card.id,
        quota_fallback::one_line(&card.question)
    ))?;
    Ok(Ok(format!(
        "Answered card #{} for the person: {} gets it as its next message, and the card is withdrawn.",
        card.id,
        notes::line(&origin.name)
    )))
}

/// The main bot leaves the card to the person, for good.
fn escalate(
    ctx: &Ctx<'_>,
    bot: &Bot,
    origin: &Bot,
    about: &Message,
    card: &Card,
    why: &str,
    via: &str,
) -> rusqlite::Result<Result<String, String>> {
    let decline = rules::back(ctx, about, "decline", why, via)?;
    rules::close_message(ctx, about.id, "declined")?;
    ctx.db.execute("UPDATE bot_card_fallbacks SET jarvis_escalated=1 WHERE card=?1", [card.id])?;
    todo_autotrack::on_exchange_dismissed(ctx.db, &bot.id, about.id, &about.kind, "Left to the person", ctx.now)?;
    record(ctx, origin, decline, &format!(
        "{} left card #{} to you: \"{}\"",
        notes::line(&bot.name),
        card.id,
        quota_fallback::one_line(&card.question)
    ))?;
    Ok(Ok(format!("Card #{} stays open for the person. You are not asked about it again.", card.id)))
}

/// A line for the person in the history of the card's bot: unread, no notification, and no agent is woken.
fn record(ctx: &Ctx<'_>, origin: &Bot, message: i64, line: &str) -> rusqlite::Result<i64> {
    rules::entry(ctx, &origin.id, "notice", line, About { code: Some(CODE), message: Some(message), ..About::default() }, true, false)
}

#[cfg(test)]
mod tests;
