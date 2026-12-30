//! An unanswered `choices` card goes to the main bot (Jarvis), so routine work does not wait for hours.
//!
//! - When: once the card has waited `card_jarvis_fallback_minutes` (10; 0 never), or at once while the person is
//!   offline (`card_jarvis_offline_immediate`): no app has asked this server for anything for more than
//!   `person_offline_grace_minutes` (5). After a start the person counts as just seen.
//! - First: with `card_jarvis_first` (off by default) such a card goes to the main bot as soon as it is posted, and
//!   the person does not see it meanwhile (`gate_until_ms`, `card_jarvis_hold_minutes` at most). The gate always
//!   ends: with the main bot's answer, when it gives the card back, when the person writes, or when its time is up.
//! - What: only `choices` cards of `bot_cards`, never a draft, never a card of the main bot itself, never a card
//!   the server posted (a quota choice). `judge` keeps every card whose own words show a hard brake with the person.
//!   A noun such as "invoice" is only a topic: it counts with an act beside it, or on a card that names no work
//!   (`TOPICS`). A message to one member of the person's own team is no hard brake (`Team::sends`). The words of the
//!   reply above decide only for a card that does not say what it is about; the main bot reads them in the ask.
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
use team::Sends;
pub(crate) use team::{TEAM, Team};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicI64, Ordering};

mod team;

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
/// How much of the reply above the card the main bot reads: its end.
const REPLY_CHARS: usize = 1_500;
/// Which rules decided a row of `bot_card_fallbacks` (`rules_version`), for the audit. Rows from before have none.
const RULES_VERSION: i64 = 3;
/// How far back `decisions` goes.
const DECISIONS_MS: i64 = 7 * 24 * 60 * MINUTE_MS;
const JARVIS_FIRST: &str = "jarvis_first";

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
    /// Cards the main bot may decide go to it at once, before the person sees them.
    pub card_jarvis_first: bool,
    /// The person sees such a card after this long, answered or not.
    pub card_jarvis_hold_minutes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            card_jarvis_fallback_minutes: 10,
            card_jarvis_offline_immediate: true,
            person_offline_grace_minutes: 5,
            card_jarvis_first: false,
            card_jarvis_hold_minutes: 7,
        }
    }
}

/// The numbers among the settings, with their lowest and highest values.
pub(crate) const BOUNDS: [(&str, u64, u64); 3] = [
    ("card_jarvis_fallback_minutes", 0, 1_440),
    ("person_offline_grace_minutes", 1, 1_440),
    ("card_jarvis_hold_minutes", 1, 60),
];
const OFFLINE_IMMEDIATE: &str = "card_jarvis_offline_immediate";
const FIRST: &str = "card_jarvis_first";
/// Every settings name kept here.
pub(crate) const NAMES: [&str; 5] = [BOUNDS[0].0, OFFLINE_IMMEDIATE, BOUNDS[1].0, FIRST, BOUNDS[2].0];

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
        let numbers = [
            &mut config.card_jarvis_fallback_minutes,
            &mut config.person_offline_grace_minutes,
            &mut config.card_jarvis_hold_minutes,
        ];
        for ((name, low, high), field) in BOUNDS.iter().zip(numbers) {
            if let Some(value) = wanted.get(*name) {
                *field = value
                    .as_u64()
                    .filter(|minutes| (*low..=*high).contains(minutes))
                    .ok_or_else(|| format!("{name} must be a whole number of minutes from {low} to {high}."))?;
            }
        }
        let switches = [
            (OFFLINE_IMMEDIATE, &mut config.card_jarvis_offline_immediate),
            (FIRST, &mut config.card_jarvis_first),
        ];
        for (name, field) in switches {
            if let Some(value) = wanted.get(name) {
                *field = value.as_bool().ok_or_else(|| format!("{name} must be true or false."))?;
            }
        }
        Ok(config)
    }

    /// Adds these settings to the fleet settings the app reads.
    pub(crate) fn show(&self, shown: &mut Value) {
        shown[BOUNDS[0].0] = json!(self.card_jarvis_fallback_minutes);
        shown[OFFLINE_IMMEDIATE] = json!(self.card_jarvis_offline_immediate);
        shown[BOUNDS[1].0] = json!(self.person_offline_grace_minutes);
        shown[FIRST] = json!(self.card_jarvis_first);
        shown[BOUNDS[2].0] = json!(self.card_jarvis_hold_minutes);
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
    /// Routine internal work by the card's own words, or a message to the person's own team: the main bot may answer.
    Routine,
    /// The card does not say what it is about, and nothing speaks against it: the main bot may answer, told so.
    Triage,
    /// The person decides, and why.
    Person(&'static str),
}

const AMBIGUOUS: &str = "ambiguous";
const SPEND: &str = "customer_billing_or_charge";
const OUTBOUND: &str = "external_outbound_send";
const ACCESS: &str = "prod_secret_mutation";
const DATA_LOSS: &str = "irreversible_unique_data_loss";
const HARD_BRAKE_FLAG: &str = "hard_brake_flag";

/// Words that keep a card with the person, by hard brake (`bot_agent_settings::HardBrake` names where there is
/// one). They apply whatever hard brakes are configured. `x*` is any word starting with x. A word after `~` is
/// too common in a bot's prose to mean anything there, so it counts only in the card itself. Polish is written
/// without its marks (`fold`). A word too many here costs a wait; a word too few lets a hard brake through.
const BRAKES: &[(&str, &[&str])] = &[
    (HARD_BRAKE_FLAG, &["hard brake*", "hardbrake*"]),
    (SPEND, &[
        "pay", "pays", "paid", "paying", "payment*", "payout*", "payable*", "prepay*", "repay*", "refund*",
        "reimburs*", "purchas*", "buy", "buys", "buying", "bought", "~order", "~orders", "~ordering", "~subscri*",
        "subscription*", "billing", "billed", "~bill", "~bills", "charge", "charges", "charged", "charging",
        "~wire", "stripe*", "paypal*", "revolut*", "iban", "~credit*", "~debit*", "money",
        "~spend*", "~spent", "~cost*", "~pric*", "~fee", "~fees", "~budget*", "~quota*", "~discount*", "donat*",
        "~deposit*", "~expens*", "~financ*", "~fund*", "~invest", "~investment*", "top up", "topup*", "~book",
        "~booking*", "~reserv*", "hotel*", "~flight*", "~rent*", "pln", "usd", "eur", "gbp", "chf", "thb", "jpy",
        "cny", "~btc", "~eth", "~usdt", "zl", "zloty*", "baht*", "dollar*", "euro", "euros",
        "zapla*", "placi*", "platn*", "oplac*", "oplat*", "zakup*", "kup", "kupi*",
        "kupn*", "zwrot*", "zamow*", "pieniad*", "pieniedz*", "~koszt*", "~cen", "~cena", "~ceny", "~cene",
        "abonament*", "subskryp*", "wydat*", "~budzet*", "kaucj*", "zaliczk*", "~rezerw*", "~wplac*", "wplat*",
        "wyplat*", "wyplac*", "renew*", "odnow*", "odnaw*", "przedluz*", "withdraw*", "przela*", "przelej*",
    ]),
    (OUTBOUND, &[
        "~send*", "~sent", "~resend*", "send it", "send the", "send this", "~email*", "~e mail*", "~mail*", "~gmail*",
        "~outlook", "~smtp", "~whatsapp*", "~telegram*", "~wechat*", "~messenger*", "~slack*", "~discord*",
        "linkedin*", "~twitter*", "tweet*", "~facebook*", "~instagram*", "~tiktok*", "~youtube*", "~reddit*", "~sms*",
        "~imessage*", "~dm", "~dms", "outreach*", "newsletter*", "~campaign*", "~customer*", "~client*", "~vendor*",
        "~supplier*", "~contact*", "~invit*", "~publish*", "~public*", "~post", "~posts", "~posting",
        "~posted", "~announc*", "~broadcast*", "~share*", "~sharing", "~forward*", "~notif*", "~messag*",
        "~upload*", "~submit*", "~submission*", "~social", "~press", "~phone*",
        "~external*", "~open source*",
        "wyslij*", "~wysla*", "~wysyl*", "~wiadomosc*", "~klient*", "~kontrahent*", "~dostawc*", "~opublik*",
        "~publikuj*", "~publikow*", "~udostepn*", "~zapros*", "~zaprasz*", "~odpisz*", "~powiadom*", "~napisz*", "~napisa*",
        "~skontakt*", "~zadzwon*", "~oglos*", "~reply*", "~replies", "~respond*", "~partner*", "~odpowiedziec",
        "~odpowiedzmy", "~odpowiem*", "~odpowiadac", "~odpowiadaj*",
    ]),
    (ACCESS, &[
        "password*", "passwd*", "passphrase*", "passcode*", "passkey*", "~secret*", "credential*", "api key*",
        "apikey*", "private key*", "access key*", "access token*", "api token*", "refresh token*", "~key", "~keys",
        "~token*", "~bearer", "oauth*", "2fa", "mfa", "totp*", "otp", "otps", "one time code*", "verification code*",
        "~login*", "~logout*", "~sign in", "~signin*", "~signed in", "~signup*", "~sign up",
        "captcha*", "recaptcha*", "~auth", "~authent*", "~authoriz*", "~authoris*", "~cert", "~certs",
        "~certificat*", "~gpg", "~pgp", "~vault*", "~permission*", "~privileg*", "~grant*", "pairing code*",
        "~revok*", "~rotat*", "~cookie*", "~env", "~dotenv", "~sudo", "~bypass*", "~overrid*", "~guardrail*",
        "~sandbox*", "~sso", "seed phrase*", "~account*", "~security", "~consent screen*",
        "haslo", "hasla", "haslem", "~klucz*", "~logowan*", "~kod parowan*", "~uprawn*", "poswiadczen*",
        "~konto", "~konta", "~kontem", "~koncie",
    ]),
    (DATA_LOSS, &[
        "~delet*", "~remov*", "~drop*", "~wip*", "~eras*", "~purg*", "~destroy*", "~destruct*", "~truncat*",
        "~reset*", "~overwrit*", "~forc*", "~discard*", "~prun*", "~uninstall*", "~rm", "rm rf", "~clean*", "~clear*",
        "irreversibl*", "~permanent*", "unrecoverabl*", "data loss", "~lose", "~loses", "~loss", "~lost",
        "~databas*", "~db", "~migrat*", "~restor*", "~backup*", "~format", "drop table*", "drop database*",
        "delete user*", "delete all", "delete the user*", "~volume*", "deactivat*", "dezaktyw*", "~migracj*",
        "~usun*", "~usuw*", "~skas*", "~kasow*", "~kasuj*", "~wyczysc*", "~czysc*", "~nadpis*", "nieodwracaln*",
        "~przywroc*", "~baza", "~baze", "~bazy",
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
        "komornik*", "egzekuc*", "w 8", "w 9", "w 8ben*", "podwyzk*", "pensj*",
    ]),
];

/// Nouns that name a hard brake's topic, not the act: work on an invoice parser pays no invoice. In the card one
/// counts as its brake when the card names no work (`works`), or when the card does it (`performed`). In a reply it
/// always counts, unless it is too common there (`~`).
struct Topic {
    brake: &'static str,
    nouns: &'static [&'static str],
    /// Acts on either side of the noun: Polish also puts the object first ("Przelew wykonać po wdrożeniu?").
    acts: &'static [&'static str],
    /// Acts only before it: behind it they mean something else ("the invoice fix to staging", "przelew do biura").
    before: &'static [&'static str],
    /// The nouns that are also the act itself: "Merge and transfer the domain".
    verbs: &'static [&'static str],
}

const TOPICS: &[Topic] = &[
    Topic {
        brake: SPEND,
        nouns: &["faktur*", "invoic*", "przelew*", "rachun*", "~transfer*", "bank*"],
        acts: &[
            "approved", "authoriz*", "authoris*", "zrob*", "wykon*", "wysl*", "wyslij*", "wysyl*", "wrzuc*", "zlec*",
            "zatwierdz*", "zaakcept*", "podpis*", "wystaw*", "anuluj*", "anulow*", "ureguluj*", "uregulow*",
            "rozlicz*", "nada*",
        ],
        before: &[
            "make", "making", "do", "send", "sending", "approve", "sign", "issue", "execute", "submit", "initiate",
            "cancel*", "schedul*", "settle*", "stage", "staging",
        ],
        verbs: &["transfer*"],
    },
    Topic {
        brake: OUTBOUND,
        // "Szkic odpowiedzi" is a draft. The verbs of replying are in `BRAKES`; only "odpowiedz" is both.
        nouns: &["~publik*", "~odpowiedz*"],
        acts: &["wysl*", "wyslij*", "wysyl*", "napisz*", "zrob*"],
        before: &["send", "sending", "post", "posting", "submit"],
        verbs: &["odpowiedz"],
    },
    Topic {
        brake: ACCESS,
        nouns: &["~access*", "~dostep*", "~ssh"],
        acts: &[
            "daj", "dac", "dajmy", "dodaj*", "dodac*", "nada*", "odbier*", "odebra*", "przyzna*", "udziel*",
            "przydziel*", "zloz*", "ogranicz*",
        ],
        before: &[
            "grant*", "give", "gives", "giving", "revoke*", "remove*", "request*", "restore*", "get", "add", "rotate*",
            "limit*",
        ],
        verbs: &["access*"],
    },
    Topic {
        brake: DATA_LOSS,
        nouns: &["~danych", "~dane", "~data"],
        acts: &[
            "delet*", "remov*", "wip*", "eras*", "purg*", "usun*", "usuw*", "skas*", "kasow*", "kasuj*", "wyczysc*",
            "czysc*", "nadpis*",
        ],
        before: &[],
        verbs: &[],
    },
];
/// How many words from a topic noun its act may stand, and from a sign-in its "SSH".
const REACH: usize = 3;
/// Words that start another part of a sentence. A comma does too (`parted`).
const CONJUNCTIONS: &[&str] = &["i", "oraz", "lub", "albo", "ale", "potem", "nastepnie", "and", "or", "but", "then"];
/// After one of these, a conjunction or nothing at all, a word that may be a noun or a verb is read as the verb.
const VERB_LEADS: &[&str] = &[
    "to", "we", "you", "it", "they", "should", "can", "could", "must", "will", "please", "just", "also", "now", "first",
    "not", "lets", "before", "after", "without", "by", "prosze", "nie", "teraz", "najpierw",
];

/// Signing in to a panel is always the person's; signing in to the person's own server over SSH is work (`over_ssh`).
const SIGN_IN: &[&str] = &["~zalog*", "~log in", "~logged in"];

/// Reaches the person's running systems. That is work, not a hard brake: the main bot weighs the timing.
const DEPLOY: &[&str] = &[
    "deploy*", "redeploy*", "releas*", "~ship*", "rollout*", "roll out", "rollback*", "roll back", "~prod",
    "production", "~live", "wdroz*", "wdraz*", "wyda*",
];

/// Routine internal work. A card that names neither this nor a deployment does not say what it is about ("Go ahead?").
const ROUTINE: &[&str] = &[
    "merge*", "merging", "rebas*", "branch*", "commit*", "pr", "prs", "pull request*", "cherry pick*", "worktree*",
    "test", "tests", "testing", "tested", "retest*", "retry*", "rerun*", "lint*", "refactor*", "build*", "rebuild*",
    "compil*", "ci", "review*", "docs", "documentation", "readme", "renam*", "helper*", "todo*", "subtask*",
    "backlog*", "priorit*", "fix", "fixes", "fixing", "bug*", "patch*", "ui", "layout*", "prototyp*", "spec", "specs",
    "investigat*", "debug*", "benchmark*", "implement*", "cache*", "caching", "module*", "galaz*", "testy", "testow*",
    "zadani*", "napraw*", "popraw*", "dokumentac*", "refaktor*", "read only check*", "read only run*", "read only pass*",
    "read only prob*", "read only quer*", "read only question*", "read only inspect*", "read only audit*",
    "read only scan*", "read only look*", "read only step*",
    "przygot*", "prepar*", "wgra*", "import*", "sprawdz*", "podmien*", "przenie*", "przenos*", "replac*",
];

/// Brand names whose capitals are no word boundary: "TestFlight" books no flight, "InPost" posts nothing.
const BRANDS: &[&str] = &["InPost", "TestFlight", "SendGrid"];
/// A brand that starts like a send verb, and what the lists read instead: naming it sends nothing.
const SENDGRID: (&str, &str) = ("sendgrid", "grid");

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
    let words: Vec<&str> = folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| if word == SENDGRID.0 { SENDGRID.1 } else { word })
        .collect();
    format!(" {} ", words.join(" "))
}

/// A text as the word lists read it: its words as written, and again with `sendEmail`, `100USD` and `PLN5` split.
struct Words {
    whole: String,
    split: String,
}

impl Words {
    fn of(text: &str) -> Self {
        Self { whole: spaced(text), split: spaced(&apart(text)) }
    }

    fn has(&self, rule: &str) -> bool {
        let wanted = match rule.strip_suffix('*') {
            Some(start) => format!(" {start}"),
            None => format!(" {rule} "),
        };
        self.whole.contains(&wanted) || self.split.contains(&wanted)
    }
}

/// A text with `sendEmail`, `100USD` and `PLN5` split into their words, and brand names left whole.
fn apart(text: &str) -> String {
    let text = BRANDS.iter().fold(text.to_owned(), |text, brand| text.replace(brand, &brand.to_lowercase()));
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
    apart
}

/// Whether one folded word is what a rule of the lists names.
fn fits(word: &str, rule: &str) -> bool {
    match rule.strip_suffix('*') {
        Some(start) => word.starts_with(start),
        None => word == rule,
    }
}

/// The word that names work the main bot may decide about, if the text names any.
fn works(words: &Words) -> Option<&'static str> {
    ROUTINE.iter().chain(DEPLOY).map(|rule| rule.trim_start_matches('~')).find(|rule| words.has(rule))
}

/// A hard brake a text shows, and the word of the lists that shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hit {
    name: &'static str,
    word: &'static str,
}

/// The noun of `topic` that counts as its brake in this card, if any.
fn acted(topic: &Topic, text: &str, words: &Words, sends: Option<&Sends<'_>>) -> Option<&'static str> {
    let mut named = topic
        .nouns
        .iter()
        .copied()
        .filter(|noun| words.has(noun.trim_start_matches('~')) && !sends.is_some_and(|sends| sends.excuses(noun)))
        .map(|noun| noun.trim_start_matches('~'));
    if works(words).is_none() {
        return named.next();
    }
    let split = apart(text);
    named.find(|noun| {
        [text, split.as_str()]
            .into_iter()
            .any(|text| clauses_of(text).iter().any(|clause| performed(topic, noun, text, clause)))
    })
}

/// Whether another part of the sentence starts at the word `at`.
fn parted(text: &str, words: &[Token], at: usize) -> bool {
    CONJUNCTIONS.contains(&word(words, at)) || comma(text, words, at)
}

/// Whether a comma stands before the word `at`.
fn comma(text: &str, words: &[Token], at: usize) -> bool {
    at > 0 && at < words.len() && text[words[at - 1].0.end..words[at].0.start].contains(',')
}

/// Whether this sentence does what `noun` of `topic` names: an act stands beside it, or it is the act itself.
fn performed(topic: &Topic, noun: &str, text: &str, words: &[Token]) -> bool {
    let any = |rules: &[&str], word: &str| rules.iter().any(|rule| fits(word, rule));
    (0..words.len()).filter(|&at| fits(word(words, at), noun)).any(|at| {
        let leads = at == 0 || parted(text, words, at) || CONJUNCTIONS.contains(&word(words, at - 1));
        if (leads || VERB_LEADS.contains(&word(words, at - 1))) && any(topic.verbs, word(words, at)) {
            return true;
        }
        if words[at.saturating_sub(REACH)..at].iter().any(|(_, said)| any(topic.acts, said) || any(topic.before, said)) {
            return true;
        }
        // "poprawkę faktur i wysłać …" does something else next. A noun that leads is the object of all that follows:
        // "Fakturę sprawdzić i zatwierdzić".
        (at + 1..words.len().min(at + 1 + REACH))
            .take_while(|&next| leads || !parted(text, words, next))
            .any(|next| any(topic.acts, word(words, next)))
    })
}

/// Whether every sign-in `rule` names in this text is one over SSH: "ssh" within `REACH` words, in the same part of the
/// sentence. "Log in to the panel or skip SSH?" is not.
fn over_ssh(text: &str, rule: &str) -> bool {
    let said: Vec<&str> = rule.split(' ').collect();
    let split = apart(text);
    let mut found = false;
    for text in [text, split.as_str()] {
        for words in clauses_of(text) {
            for at in 0..words.len() {
                if !said.iter().enumerate().all(|(offset, part)| fits(word(&words, at + offset), part)) {
                    continue;
                }
                found = true;
                let end = at + said.len();
                let after = (end..words.len().min(end + REACH))
                    .take_while(|&next| !parted(text, &words, next))
                    .any(|next| word(&words, next) == "ssh");
                let before = (at.saturating_sub(REACH)..at)
                    .rev()
                    .take_while(|&back| !parted(text, &words, back + 1))
                    .any(|back| word(&words, back) == "ssh");
                if !after && !before {
                    return false;
                }
            }
        }
    }
    found
}

/// The first hard brake a text shows. `own`: the text is a card or an answer to one, so the common words count too.
/// `sends`: it is a message to a member of the team, whose plain messaging words are excused.
fn brake(text: &str, own: bool, sends: Option<&Sends<'_>>) -> Option<Hit> {
    let hit = |name, word| Some(Hit { name, word });
    if text.contains(['$', '€', '£', '¥', '฿', '₿', '₩', '₹', '₽']) {
        return hit(SPEND, "a currency sign");
    }
    // The messenger, as opposed to a line of code.
    if own && text.split(|c: char| !c.is_alphanumeric()).any(|word| word == "LINE") {
        return hit(OUTBOUND, "LINE");
    }
    let words = Words::of(text);
    for (name, rules) in BRAKES {
        let shown = rules.iter().copied().find(|rule| match rule.strip_prefix('~') {
            Some(common) => own && words.has(common) && !sends.is_some_and(|sends| sends.excuses(rule)),
            None => words.has(rule) && !sends.is_some_and(|sends| sends.excuses(rule)),
        });
        let topic = || {
            let topic = TOPICS.iter().find(|topic| topic.brake == *name)?;
            if own {
                acted(topic, text, &words, sends)
            } else {
                topic.nouns.iter().copied().find(|noun| !noun.starts_with('~') && words.has(noun))
            }
        };
        let sign_in = || {
            SIGN_IN
                .iter()
                .map(|rule| rule.trim_start_matches('~'))
                .find(|rule| own && *name == ACCESS && words.has(rule) && !over_ssh(text, rule))
        };
        if let Some(word) = shown.or_else(topic).or_else(sign_in) {
            return hit(*name, word.trim_start_matches('~'));
        }
    }
    // Letters of another script (Thai, Cyrillic look-alikes) are words these lists cannot read.
    if text.chars().any(|c| c.is_alphabetic() && c > '\u{24f}') {
        return hit(AMBIGUOUS, "another script");
    }
    if own && text.contains('@') {
        return hit(AMBIGUOUS, "@");
    }
    None
}

/// Every hard-brake word of a reply, for the main bot to weigh (twelve at most).
fn brake_words(reply: &str) -> Vec<&'static str> {
    let words = Words::of(reply);
    let listed = BRAKES.iter().flat_map(|(_, rules)| rules.iter());
    let topics = TOPICS.iter().flat_map(|topic| topic.nouns.iter());
    let sign = reply.contains(['$', '€', '£', '¥', '฿', '₿', '₩', '₹', '₽']).then_some("a currency sign");
    sign.into_iter()
        .chain(listed.chain(topics).copied().filter(|rule| !rule.starts_with('~') && words.has(rule)))
        .take(12)
        .collect()
}

// ---- Routine web popups.
//
// "Accept the welcome modal's terms, without connecting apps, and run the read-only test" is a step on the way, but
// `terms` and `cookie` are hard-brake words. They are excused only inside the exact phrases below. Everything else
// the card says still goes through every list, and through `POPUP_STAYS`.

const POPUPS: &[&str] =
    &["modal", "modals", "popup", "popups", "banner", "banners", "dialog", "dialogs", "overlay", "overlays"];
/// Getting past one.
const PAST: &[&str] = &[
    "accept", "accepting", "dismiss", "dismissing", "close", "closing", "reject", "rejecting", "decline", "declining",
    "skip", "skipping",
];
/// What may stand between `cookie` and the popup it names.
const COOKIE_POPUP: &[&str] =
    &["cookie", "cookies", "consent", "privacy", "policy", "notice", "preferences", "settings"];
/// A popup with one of these does more than stand in the way, or its card is about the person's own product.
const POPUP_STAYS: &[&str] = &[
    "connect*", "link*", "allow*", "enabl*", "instal*", "regist*", "join*", "enrol*", "opt in", "upgrad*", "trial*",
    "download*", "write*", "binding", "condition*", "behalf", "compan*", "firm*", "business*", "enterprise*",
    "organis*", "organiz*", "age", "adult*", "camera*", "microphone*", "location*", "design*", "wording", "our",
    "user*", "visitor*", "default*", "launch*", "polacz*",
];
const LINKING: &[&str] = &["connect", "connecting", "reconnect", "reconnecting", "link", "linking"];
/// Linking one of these gives access to an account, whatever else the card says.
const LINKED: &[&str] = &[
    "app", "apps", "integration", "integrations", "google", "meta", "apple", "icloud", "microsoft", "calendar", "drive",
    "dropbox", "notion",
];
/// Before "without connecting apps", these turn it round: "it cannot go on without …", "why not connect …".
const TURNS: &[&str] = &[
    "not", "t", "cannot", "cant", "never", "no", "nothing", "why", "if", "unless", "impossible", "fail", "fails",
    "failed", "stuck", "blocked", "only", "instead", "rather", "than", "stop",
];

/// A word of a text as the lists read it, and where it stands.
type Token = (std::ops::Range<usize>, String);

/// The words of a text by sentence: no phrase below reaches over the end of one.
fn sentences(text: &str) -> Vec<Vec<Token>> {
    tokens(text, true)
}

/// `sentences`, but a full stop inside a word ("1.2", "app.example.com") ends none.
fn clauses_of(text: &str) -> Vec<Vec<Token>> {
    tokens(text, false)
}

fn tokens(text: &str, every_stop: bool) -> Vec<Vec<Token>> {
    let mut all = Vec::new();
    let mut sentence: Vec<Token> = Vec::new();
    let mut start = None;
    for (at, c) in text.char_indices().chain([(text.len(), '\n')]) {
        if c.is_alphanumeric() {
            start = start.or(Some(at));
            continue;
        }
        if let Some(from) = start.take() {
            sentence.push((from..at, fold(&text[from..at])));
        }
        let inside = c == '.' && !every_stop && text[at..].chars().nth(1).is_some_and(char::is_alphanumeric);
        if matches!(c, '.' | '?' | '!' | ';' | '\n') && !inside && !sentence.is_empty() {
            all.push(std::mem::take(&mut sentence));
        }
    }
    all
}

/// The word at `at`, or nothing.
fn word(words: &[Token], at: usize) -> &str {
    words.get(at).map_or("", |(_, word)| word.as_str())
}

/// Whether a popup is named at `at`.
fn popup(words: &[Token], at: usize) -> bool {
    POPUPS.contains(&word(words, at)) || (word(words, at) == "pop" && matches!(word(words, at + 1), "up" | "ups"))
}

/// Where "without connecting any apps" ends, for the linking word at `verb`. `None`: it is not plainly declined.
fn declined(words: &[Token], verb: usize) -> Option<usize> {
    let before = |back: usize| verb.checked_sub(back).map_or("", |at| word(words, at));
    let from = match before(1) {
        "without" | "never" | "dont" => verb - 1,
        "t" if before(2) == "don" => verb - 2,
        "not" if before(2) == "do" || word(words, verb).ends_with("ing") => verb - 1,
        _ => return None,
    };
    if words[..from].iter().any(|(_, said)| TURNS.contains(&said.as_str())) {
        return None;
    }
    let mut end = None;
    for at in verb + 1..words.len() {
        match word(words, at) {
            "app" | "apps" | "account" | "accounts" | "service" | "services" | "anything" => end = Some(at + 1),
            "a" | "an" | "any" | "the" | "your" | "my" | "its" | "other" | "or" => {}
            _ => break,
        }
    }
    end.filter(|&end| {
        !matches!(
            word(words, end),
            "but" | "except" | "other" | "besides" | "beyond" | "apart" | "unless" | "until" | "first" | "yet"
                | "only" | "just" | "merely" | "solely"
                | "is" | "was" | "are" | "were" | "be" | "would" | "will" | "can" | "cannot" | "cant" | "could"
                | "should" | "may" | "might" | "impossible" | "blocked" | "fails" | "failed"
        )
    })
}

/// A card, or an answer to one, with the phrases of a routine popup and "in which order" taken out.
struct Excused {
    rest: String,
    /// It names a routine popup: `POPUP_STAYS` applies.
    popup: bool,
    /// Getting past that popup is what it is about, which is routine work by itself.
    step: bool,
    /// It links an app or an account.
    links: bool,
}

impl Excused {
    fn of(text: &str) -> Self {
        let sentences = sentences(text);
        let mut out: Vec<std::ops::Range<usize>> = Vec::new();
        let (mut links, mut undeclined) = (false, false);
        for words in &sentences {
            for at in (0..words.len()).filter(|&at| LINKING.contains(&word(words, at))) {
                if let Some(end) = declined(words, at) {
                    out.push(words[at].0.start..words[end - 1].0.end);
                } else {
                    undeclined = true;
                    links |= (at + 1..at + 5).any(|next| LINKED.contains(&word(words, next)));
                }
            }
        }
        // One option links nothing and another one does.
        links |= undeclined && !out.is_empty();
        let all = Words::of(text);
        let read_only =
            all.has("read only") && !["not read only", "non read only", "t read only"].iter().any(|rule| all.has(rule));
        // Terms are routine only on a card that says it links nothing or only reads.
        let bounded = read_only || !out.is_empty();
        let (mut any, mut step, mut terms) = (false, false, false);
        for words in &sentences {
            let mut named = false;
            for at in 0..words.len() {
                let first = at + usize::from(matches!(word(words, at), "gdpr" | "rodo"));
                match word(words, first) {
                    "terms" if first == at && bounded && popup(words, at + 1) => {
                        out.push(words[at].0.clone());
                        (named, terms) = (true, true);
                    }
                    "cookie" | "cookies" => {
                        let end = (first..words.len())
                            .find(|&next| !COOKIE_POPUP.contains(&word(words, next)))
                            .unwrap_or(words.len());
                        if popup(words, end) {
                            out.push(words[at].0.start..words[end - 1].0.end);
                            named = true;
                        }
                    }
                    // Any other consent dialog may be the one that links an account.
                    "consent" if first == at => named |= matches!(word(words, at + 1), "banner" | "banners"),
                    "welcome" if first == at && word(words, at + 1) == "to" => {
                        named |= (at + 2..at + 12).any(|next| popup(words, next));
                    }
                    "welcome" if first == at => named |= bounded && popup(words, at + 1),
                    // Of steps, not of goods: "the order" and "a test order" stay with the person.
                    "order"
                        if first == at
                            && at > 1
                            && matches!(word(words, at - 1), "which" | "what")
                            && word(words, at - 2) == "in" =>
                    {
                        out.push(words[at].0.clone());
                    }
                    // Canceling a read-only test/check ("Drop the Meta AI test") is not dropping data/tables.
                    "drop" if first == at && bounded => {
                        let tail = (at + 1..words.len().min(at + 6)).map(|i| word(words, i)).collect::<Vec<_>>();
                        let ends_test = tail.iter().any(|w| matches!(*w, "test" | "tests" | "check" | "checks" | "probe" | "experiment"));
                        let names_data = tail.iter().any(|w| {
                            matches!(*w, "table" | "tables" | "database" | "databases" | "db" | "data" | "schema" | "column" | "index" | "row" | "rows" | "volume" | "file" | "files")
                        });
                        if ends_test && !names_data {
                            out.push(words[at].0.clone());
                        }
                    }
                    _ => {}
                }
            }
            any |= named;
            step |= named && words.iter().any(|(_, said)| PAST.contains(&said.as_str()));
        }
        // An option names the same terms again: "Accept the terms and run (f) first".
        for words in sentences.iter().filter(|_| terms) {
            for at in (0..words.len()).filter(|&at| word(words, at) == "terms") {
                let verb = if at > 0 && word(words, at - 1) == "the" { at.checked_sub(2) } else { at.checked_sub(1) };
                if verb.is_some_and(|verb| PAST.contains(&word(words, verb)))
                    && !matches!(word(words, at + 1), "of" | "for" | "with" | "from")
                {
                    out.push(words[at].0.clone());
                }
            }
        }
        let rest = text
            .char_indices()
            .map(|(at, c)| if out.iter().any(|excused| excused.contains(&at)) { ' ' } else { c })
            .collect();
        Self { rest, popup: any, step, links }
    }
}

/// The first hard brake a card, or an answer to one, shows. `Ok(true)`: it is about getting past a routine popup.
fn own_brake(text: &str, sends: Option<&Sends<'_>>) -> Result<bool, Hit> {
    let card = Excused::of(text);
    if let Some(hit) = brake(&card.rest, true, sends) {
        return Err(hit);
    }
    if card.links {
        return Err(Hit { name: ACCESS, word: "links an app or an account" });
    }
    let words = Words::of(&card.rest);
    if card.popup && let Some(word) = POPUP_STAYS.iter().copied().find(|rule| words.has(rule)) {
        return Err(Hit { name: AMBIGUOUS, word });
    }
    Ok(card.step)
}

/// Who decides a card, and what decided it, for the audit and the main bot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub class: Class,
    /// The word that decided it, and whether it stands in the card or in the reply.
    pub matched: Option<String>,
    /// The key of the team member the card would write to.
    pub team: Option<String>,
}

impl Verdict {
    fn person(name: &'static str) -> Self {
        Self { class: Class::Person(name), matched: None, team: None }
    }

    fn braked(hit: Hit, place: &str) -> Self {
        Self { matched: Some(format!("{} ({place})", hit.word)), ..Self::person(hit.name) }
    }

    /// As `bot_card_fallbacks.class` keeps it.
    fn name(&self) -> &'static str {
        match self.class {
            Class::Routine if self.team.is_some() => TEAM_SEND,
            Class::Routine => "routine",
            Class::Triage => UNCLEAR,
            Class::Person(_) => "person",
        }
    }
}

const TEAM_SEND: &str = "team_send";
const UNCLEAR: &str = "unclear";

/// Who decides a card with this question and these options, asked in `reply` (its visible text).
pub(crate) fn judge(question: &str, options: &str, reply: &str, team: &Team) -> Verdict {
    let card = format!("{question}\n{options}");
    let sends = team.sends(&card);
    let step = match own_brake(&card, sends.as_ref()) {
        Ok(step) => step,
        Err(hit) => return Verdict::braked(hit, "card"),
    };
    if options.trim().is_empty() || card.chars().count() > CARD_CHARS {
        return Verdict::person(AMBIGUOUS);
    }
    let said = Words::of(reply);
    if BRAKES.iter().any(|(name, rules)| *name == HARD_BRAKE_FLAG && rules.iter().any(|rule| said.has(rule))) {
        return Verdict::braked(Hit { name: HARD_BRAKE_FLAG, word: "hard brake" }, "reply");
    }
    let work = works(&Words::of(&card));
    if step || sends.is_some() || work.is_some() {
        return Verdict {
            class: Class::Routine,
            matched: work.map(|word| format!("{word} (card)")),
            team: sends.map(|sends| sends.member.key.clone()),
        };
    }
    // The card does not say what it is about, so the words before it speak for it.
    match brake(reply, false, None) {
        Some(hit) => Verdict::braked(hit, "reply"),
        None => Verdict { class: Class::Triage, matched: None, team: None },
    }
}

// ---- Asking the main bot.

/// Decides once for every open card that has no row yet, and whether the person sees it already. `card_life::record`
/// asks for it as soon as a card is recorded, so no feed shows a card that goes to the main bot first.
pub(super) fn classify_new(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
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
    let main = super::main_bot(ctx.db)?;
    let (config, team) = (Config::load(ctx.db)?, Team::load(ctx.db)?);
    for (card, bot, question, options, posted_ms, reply, detail) in new {
        let options = options.unwrap_or_default();
        let system = detail.as_deref() == Some("quota_choice") || options.lines().any(quota_fallback::is_choice);
        let (braked, why, verdict) = if main.as_ref().is_some_and(|main| main.id == bot) {
            (false, Some("main_bot"), None)
        } else if system {
            (true, Some("system"), None)
        } else {
            // A reply that cannot be read says nothing about its card.
            let verdict = reply.map_or_else(
                || Verdict::person(AMBIGUOUS),
                |text| judge(&question, &options, &blocks::visible(&text), &team),
            );
            match verdict.class {
                Class::Routine | Class::Triage => (false, None, Some(verdict)),
                Class::Person(why) => (true, Some(why), Some(verdict)),
            }
        };
        let gate = if why.is_none() { gate(ctx, &config, main.as_ref(), &bot, card, &question, posted_ms)? } else { None };
        ctx.db.execute(
            "INSERT OR IGNORE INTO bot_card_fallbacks
                 (card,bot,asked_ms,eligible,hard_brake_blocked,blocked_by,created_ms,gate_until_ms,class,matched,team,rules_version)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                card,
                bot,
                posted_ms,
                why.is_none(),
                braked,
                why,
                ctx.now,
                gate,
                verdict.as_ref().map(Verdict::name),
                verdict.as_ref().and_then(|verdict| verdict.matched.as_deref()),
                verdict.as_ref().and_then(|verdict| verdict.team.as_deref()),
                RULES_VERSION
            ],
        )?;
    }
    Ok(())
}

/// Whether a card still waits for its own default (`bot_card_defaults`). The main bot is not asked about it then
/// (`run`), so hiding it could only keep it from the person until the default decides.
fn defaulted(db: &Connection, card: i64) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM bot_cards c JOIN bot_card_defaults d ON d.reply=c.reply AND d.card=c.card
                       WHERE c.id=?1 AND c.kind='choice' AND d.state IN ('waiting','queued','sent'))",
    )?
    .query_row([card], |row| row.get(0))
}

/// Until when the person does not see this new card, because the main bot decides it first. `None`: it shows at once,
/// also when the main bot would not be asked now.
fn gate(
    ctx: &Ctx<'_>,
    config: &Config,
    main: Option<&Bot>,
    bot: &str,
    card: i64,
    question: &str,
    posted_ms: i64,
) -> rusqlite::Result<Option<i64>> {
    let until = posted_ms.min(ctx.now).saturating_add(minutes(config.card_jarvis_hold_minutes));
    if !config.card_jarvis_first
        || until <= ctx.now
        || !main.is_some_and(|main| main.takes_messages && !main.sleeping)
        || !super::one(ctx.db, bot)?.is_some_and(|bot| bot.may_message && !bot.sleeping)
        || asked_lately(ctx, bot, card, question)?
        || defaulted(ctx.db, card)?
    {
        return Ok(None);
    }
    Ok(Some(until))
}

/// Whether the person sees no card of this reply yet: the main bot has every one of them first.
pub(super) fn hides_all(db: &Connection, now: i64, reply: i64) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT count(*)>0 AND count(*)=count(f.card)
         FROM bot_cards c LEFT JOIN bot_card_fallbacks f ON f.card=c.id AND f.gate_ended IS NULL AND f.gate_until_ms>?2
         WHERE c.reply=?1 AND c.state='open'",
    )?
    .query_row([reply, now], |row| row.get(0))
}

/// How the feed shows a card the person does not see yet: who decides it, and the person's time zone.
pub(super) struct Deciding {
    name: String,
    zone: chrono_tz::Tz,
}

impl Deciding {
    /// `None` while the person sees every open card.
    pub(super) fn load(db: &Connection, now: i64) -> rusqlite::Result<Option<Self>> {
        let any: bool = db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM bot_card_fallbacks WHERE gate_ended IS NULL AND gate_until_ms>?1)")?
            .query_row([now], |row| row.get(0))?;
        if !any {
            return Ok(None);
        }
        let name = super::main_bot(db)?.map_or_else(|| "The main bot".to_owned(), |bot| notes::line(&bot.name));
        Ok(Some(Self { name, zone: crate::person_profile::effective_timezone(db)? }))
    }

    pub(super) fn reason(&self, until: i64) -> String {
        format!("{} is deciding (until {})", self.name, clock(until, self.zone))
    }
}

/// "12:07" on the person's clock.
fn clock(at_ms: i64, zone: chrono_tz::Tz) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms)
        .map_or_else(String::new, |at| at.with_timezone(&zone).format("%H:%M").to_string())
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
    route: Option<String>,
    /// Until when the person does not see it; `None` once that ended, or when they saw it from the start.
    gated_until_ms: Option<i64>,
    class: Option<String>,
    team: Option<String>,
}

const CARD: &str = "SELECT c.id,c.bot,c.reply,c.card,c.question,coalesce(c.options,''),c.state,f.asked_ms,f.fallback_reason,
            f.route,CASE WHEN f.gate_ended IS NULL THEN f.gate_until_ms END,f.class,f.team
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
        route: row.get(9)?,
        gated_until_ms: row.get(10)?,
        class: row.get(11)?,
        team: row.get(12)?,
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
    end_gates(ctx, &config)?;
    let offline =
        config.card_jarvis_offline_immediate && ctx.now - seen_ms > minutes(config.person_offline_grace_minutes);
    if !offline && config.card_jarvis_fallback_minutes == 0 && !config.card_jarvis_first {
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
        let reason = if card.gated_until_ms.is_some() {
            JARVIS_FIRST
        } else if offline {
            "person_offline"
        } else if config.card_jarvis_fallback_minutes > 0
            && ctx.now - card.asked_ms >= minutes(config.card_jarvis_fallback_minutes)
        {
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
            || asked_lately(ctx, &card.bot, card.id, &card.question)?
        {
            continue;
        }
        ask(ctx, &main, &origin, &card, reason, config.card_jarvis_fallback_minutes)?;
        sent += 1;
    }
    Ok(sent)
}

/// Shows the person every card whose time with the main bot is up, and tells them: they have not heard of it yet.
/// With `card_jarvis_first` turned off that is every hidden card.
fn end_gates(ctx: &Ctx<'_>, config: &Config) -> rusqlite::Result<()> {
    let over: Vec<Card> = ctx
        .db
        .prepare_cached(&format!(
            "{CARD} WHERE c.state='open' AND f.gate_ended IS NULL AND f.gate_until_ms IS NOT NULL
               AND (f.gate_until_ms<=?1 OR NOT ?2) ORDER BY c.id"
        ))?
        .query_map(params![ctx.now, config.card_jarvis_first], read_card)?
        .collect::<Result<_, _>>()?;
    for card in over {
        let origin = super::one(ctx.db, &card.bot)?;
        // Words of the person no tick has seen yet close the card: nothing is left to tell them.
        let answered = match &origin {
            Some(origin) => card_life::person_answer(ctx.db, origin, card.reply, &card.question, true)?.is_some(),
            None => false,
        };
        ctx.db.execute(
            "UPDATE bot_card_fallbacks SET gate_ended=?2 WHERE card=?1",
            params![card.id, if answered { "person" } else { "expired" }],
        )?;
        if let Some(origin) = origin.filter(|_| !answered) {
            let line = format!("Card #{} needs your decision: \"{}\"", card.id, quota_fallback::one_line(&card.question));
            record(ctx, &origin, None, &line, true)?;
        }
    }
    Ok(())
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
fn asked_lately(ctx: &Ctx<'_>, bot: &str, card: i64, question: &str) -> rusqlite::Result<bool> {
    let lately: Vec<String> = ctx
        .db
        .prepare_cached(
            "SELECT c.question FROM bot_card_fallbacks f JOIN bot_cards c ON c.id=f.card
             WHERE f.bot=?1 AND f.fallback_ms>?2 AND f.card!=?3",
        )?
        .query_map(params![bot, ctx.now - SAME_TOPIC_MS, card], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mine = same_question(question);
    Ok(lately.iter().any(|question| same_question(question) == mine))
}

/// The reply up to its card number `ordinal`; all of it when that card is not found.
fn above(visible: &str, ordinal: i64) -> &str {
    let mut at = 0;
    for line in visible.split_inclusive('\n') {
        let fence = line.trim_start();
        let info = fence.trim_start_matches('`');
        if fence.len() - info.len() >= 3
            && info.split_whitespace().next().is_some_and(|word| word.eq_ignore_ascii_case("choices"))
            && i64::try_from(asked(&visible[..at]).len()) == Ok(ordinal)
        {
            return &visible[..at];
        }
        at += line.len();
    }
    visible
}

/// What the main bot may decide, as the person ruled.
fn ruling(team: &Team) -> String {
    let messages = team.names().map_or_else(String::new, |names| format!(" and messages only to {names}"));
    format!(
        "The person's ruling #79794: decide reversible work yourself, including deploys that can be rolled back{messages}. \
         Reply {ESCALATE} for: money or a paid commitment; anyone outside the team; publishing to the public; secrets, \
         sign-ins or access; loss of unique data; legal, tax or employment; and also product direction, names, prices, \
         launch dates, or a deploy whose timing the person has not settled. If unsure, escalate: the card then stays \
         open for the person."
    )
}

fn ask(ctx: &Ctx<'_>, main: &Bot, origin: &Bot, card: &Card, reason: &str, after: u64) -> rusqlite::Result<i64> {
    let reply: String = ctx
        .db
        .query_row("SELECT text FROM journal WHERE id=?1", [card.reply], |row| row.get(0))
        .optional()?
        .unwrap_or_default();
    let reply = blocks::visible(&reply);
    let recommended = asked(&reply)
        .into_iter()
        .find(|asked| asked.ordinal == card.ordinal && asked.question == card.question)
        .and_then(|asked| asked.recommended);
    let options: Vec<String> =
        card.options.lines().enumerate().map(|(index, option)| format!("{}. {option}", index + 1)).collect();
    let team = Team::load(ctx.db)?;
    let class = match (card.class.as_deref(), card.team.as_deref().and_then(|key| team.member(key))) {
        (Some(TEAM_SEND), Some(member)) => format!("team send to {}", notes::line(&member.name)),
        (Some(UNCLEAR), _) => "unclear: the card does not say what it is about, so judge it by the reply above it".to_owned(),
        _ => "routine".to_owned(),
    };
    let braked = brake_words(&reply);
    let above = match above(&reply, card.ordinal).trim() {
        "" => "(nothing)",
        above => above.char_indices().rev().nth(REPLY_CHARS - 1).map_or(above, |(from, _)| &above[from..]),
    };
    let text = format!(
        "Card #{} of \"{}\" waits for the person. Reason: {}.\nClass: {class}.\nHard-brake words in its reply: {}.\n\
         Question: {}\nOptions:\n{}\nRecommended: {}\n\
         The reply above the card (its end):\n<<<\n{above}\n>>>\n\
         Decide it for the person within your operational mandate: reply with one option, or with a concrete directive.\n{}",
        card.id,
        notes::line(&origin.name),
        match (reason, card.gated_until_ms) {
            ("timeout", _) => format!("timeout_{after}m"),
            (_, Some(until)) => format!("{reason}, the person sees the card at {} if you do not decide it", clock(until, ctx.zone)),
            _ => reason.to_owned(),
        },
        if braked.is_empty() { "none".to_owned() } else { braked.join(", ") },
        card.question,
        options.join("\n"),
        recommended.as_deref().unwrap_or("none"),
        ruling(&team),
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
        "UPDATE bot_card_fallbacks SET fallback_reason=?2,fallback_ms=?3,fallback_msg_id=?4,route=?5
         WHERE card=?1 AND fallback_ms IS NULL",
        // The column's CHECK knows no third reason, and the previous release must still open this database.
        params![
            card.id,
            (reason != JARVIS_FIRST).then_some(reason),
            ctx.now,
            id,
            if reason == JARVIS_FIRST { JARVIS_FIRST } else { "fallback" }
        ],
    )?;
    Ok(id)
}

// ---- For a question in plain words (`text_question`), read by the same lists.

/// The first hard brake a question shows by its own words, the common ones included.
pub(super) fn question_brake(question: &str) -> Option<&'static str> {
    // No team: a question that writes to somebody is the person's, whoever it is.
    own_brake(question, None).err().map(|hit| hit.name)
}

/// The first hard brake a longer text shows, by the words that mean one in any text.
pub(super) fn text_brake(text: &str) -> Option<&'static str> {
    brake(text, false, None).map(|hit| hit.name)
}

/// Whether a text names routine internal work.
pub(super) fn names_work(text: &str) -> bool {
    names(text, ROUTINE)
}

/// Whether a text has a word of these rules, written as in `BRAKES`.
pub(super) fn names(text: &str, rules: &[&str]) -> bool {
    let words = Words::of(text);
    rules.iter().any(|rule| words.has(rule))
}

pub(super) fn folded(text: &str) -> String {
    fold(text)
}

// ---- What becomes of it.

/// The card this ask is about, if it is one of ours.
pub(super) fn card_of(db: &Connection, message: i64) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached("SELECT card FROM bot_card_fallbacks WHERE fallback_msg_id=?1")?
        .query_row([message], |row| row.get(0))
        .optional()
}

/// `new` asks what the open card `old` asked, which is about to close as replaced. The clock keeps running from
/// the first time, and so does the time the person does not see the card: what they already saw is not hidden again.
/// A card the main bot gave back stays with the person, and an unanswered ask is now about `new`:
/// the main bot is not asked twice. When `new` may not go to the main bot, the ask ends with `old`.
pub(super) fn inherit(ctx: &Ctx<'_>, old: i64, new: i64) -> rusqlite::Result<()> {
    classify_new(ctx)?;
    let shows = defaulted(ctx.db, new)?;
    ctx.db.execute(
        "UPDATE bot_card_fallbacks SET
             asked_ms=min(asked_ms,coalesce((SELECT asked_ms FROM bot_card_fallbacks WHERE card=?1),asked_ms)),
             jarvis_escalated=max(jarvis_escalated,coalesce((SELECT jarvis_escalated FROM bot_card_fallbacks WHERE card=?1),0)),
             gate_until_ms=CASE WHEN eligible=1 AND NOT ?3 THEN (SELECT gate_until_ms FROM bot_card_fallbacks WHERE card=?1) END,
             gate_ended=CASE WHEN eligible=1 AND NOT ?3 THEN (SELECT gate_ended FROM bot_card_fallbacks WHERE card=?1) END
         WHERE card=?2",
        params![old, new, shows],
    )?;
    let open: Option<(Option<String>, i64, i64, Option<String>)> = ctx
        .db
        .query_row(
            "SELECT f.fallback_reason,f.fallback_ms,f.fallback_msg_id,f.route
             FROM bot_card_fallbacks f JOIN bot_messages m ON m.id=f.fallback_msg_id
             WHERE f.card=?1 AND m.state IN ('open','expired') AND f.obsolete_ms IS NULL
               AND EXISTS (SELECT 1 FROM bot_card_fallbacks n WHERE n.card=?2 AND n.eligible=1 AND n.fallback_ms IS NULL)",
            params![old, new],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((reason, at, message, route)) = open {
        ctx.db.execute(
            "UPDATE bot_card_fallbacks SET fallback_reason=NULL,fallback_ms=NULL,fallback_msg_id=NULL,route=NULL,obsolete_ms=?2 WHERE card=?1",
            params![old, ctx.now],
        )?;
        ctx.db.execute(
            "UPDATE bot_card_fallbacks SET fallback_reason=?2,fallback_ms=?3,fallback_msg_id=?4,route=?5 WHERE card=?1",
            params![new, reason, at, message, route],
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
    // Nobody is going to decide it before the person any more.
    ctx.db.execute(
        "UPDATE bot_card_fallbacks SET gate_ended='escalated'
         WHERE card=?1 AND jarvis_escalated=1 AND gate_until_ms IS NOT NULL AND gate_ended IS NULL",
        [new],
    )?;
    Ok(())
}

/// Card `card` closed (`card_life::close_at`), and not by the main bot's answer: what the main bot was asked no
/// longer matters. An ask it has not read is not typed, and an answer that still comes is refused.
pub(super) fn card_closed(db: &Connection, now: i64, card: i64) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE bot_card_fallbacks SET gate_ended='person'
         WHERE card=?1 AND gate_until_ms IS NOT NULL AND gate_ended IS NULL
           AND EXISTS(SELECT 1 FROM bot_cards WHERE id=?1 AND state IN ('answered','answered_in_chat'))",
        [card],
    )?;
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
    let team = Team::load(ctx.db)?;
    let written = format!("{}\n{}", card.question, card.options);
    // The member the card writes to, unless the person changed the team since.
    let sends = team.sends(&written).filter(|sends| card.team.as_deref() == Some(sends.member.key.as_str()));
    // Only that member excused the card's messaging words. Without them it is an ordinary message outside.
    if card.team.is_some() && sends.is_none() {
        let why = format!("{ESCALATE}: the card writes to somebody who is no longer in the person's team.");
        return escalate(ctx, bot, &origin, about, &card, &why, via);
    }
    let choice = match picked(&card.options, &answer) {
        Some(option) => option.to_owned(),
        // The card was routine; a directive in the main bot's own words must be as well.
        None => match own_brake(
            &answer,
            team.sends(&answer).filter(|other| sends.as_ref().is_some_and(|sends| sends.member == other.member)).as_ref(),
        ) {
            Err(Hit { name, .. }) => {
                return Ok(Err(format!(
                    "Nothing was sent: your answer to ask #{id} is not one of the card's options and may touch a hard brake ({name}). Reply with exactly one option, or with {ESCALATE} to leave the card to the person."
                )));
            }
            Ok(_) => answer,
        },
    };
    let main = notes::line(&bot.name);
    let short = quota_fallback::one_line(&choice);
    let first = card.route.as_deref() == Some(JARVIS_FIRST);
    let how = match card.reason.as_deref() {
        _ if first => "asked first",
        Some("timeout") => "timeout fallback",
        _ => "offline fallback",
    };
    let reply = rules::back(ctx, about, "reply", &choice, via)?;
    rules::close_message(ctx, id, "answered")?;
    // Before the card closes: `card_closed` leaves a resolved card alone.
    ctx.db.execute(
        "UPDATE bot_card_fallbacks SET resolved_by_jarvis_ms=?2,choice=?3,
             gate_ended=CASE WHEN gate_until_ms IS NOT NULL THEN coalesce(gate_ended,'answered') END
         WHERE card=?1",
        params![card.id, ctx.now, choice],
    )?;
    card_life::close_at(
        ctx.db,
        ctx.now,
        card.id,
        "withdrawn",
        Some(&format!("Resolved by {main} ({how}): {short}")),
    )?;
    todo_autotrack::on_exchange_answered(ctx.db, &bot.id, about.work, id, &about.kind, &choice, ctx.now)?;
    rules::post(ctx, Post {
        bot: &origin.id,
        text: &notes::card_fallback_answer(
            &bot.name,
            card.id,
            &quota_fallback::one_line(&card.question),
            &choice,
            first,
            sends.as_ref().map(|sends| (sends.member.name.as_str(), sends.chat.chat_id.as_str())),
        ),
        cause: "outcome",
        message: Some(reply),
        work: Some(about.work),
        ..Post::default()
    })?;
    let question = quota_fallback::one_line(&card.question);
    let line = match card.reason.as_deref() {
        _ if first => format!("{main} decided card #{} for you: \"{question}\" → {short}", card.id),
        Some("timeout") => format!("{main} answered card #{} for you (you had not answered): \"{question}\" → {short}", card.id),
        _ => format!("{main} answered card #{} for you (you were offline): \"{question}\" → {short}", card.id),
    };
    record(ctx, &origin, Some(reply), &line, false)?;
    Ok(Ok(format!(
        "Answered card #{} for the person: {} gets it as its next message, and the card is withdrawn.",
        card.id,
        notes::line(&origin.name)
    )))
}

/// The main bot leaves the card to the person, for good. A card the person has not seen yet notifies them now.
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
    ctx.db.execute(
        "UPDATE bot_card_fallbacks SET jarvis_escalated=1,
             gate_ended=CASE WHEN gate_until_ms IS NOT NULL THEN coalesce(gate_ended,'escalated') END
         WHERE card=?1",
        [card.id],
    )?;
    todo_autotrack::on_exchange_dismissed(ctx.db, &bot.id, about.id, &about.kind, "Left to the person", ctx.now)?;
    let line =
        format!("{} left card #{} to you: \"{}\"", notes::line(&bot.name), card.id, quota_fallback::one_line(&card.question));
    record(ctx, origin, Some(decline), &line, card.gated_until_ms.is_some())?;
    Ok(Ok(format!("Card #{} stays open for the person. You are not asked about it again.", card.id)))
}

/// A line for the person in the history of the card's bot: unread, and no agent is woken. `notify`: the card is
/// theirs now, and this is the first they hear of it.
fn record(ctx: &Ctx<'_>, origin: &Bot, message: Option<i64>, line: &str, notify: bool) -> rusqlite::Result<i64> {
    rules::entry(ctx, &origin.id, "notice", line, About { code: Some(CODE), message, ..About::default() }, true, notify)
}

/// What the main bot decided for the person in the last seven days, newest first (`GET /api/bots/card-decisions`).
pub(super) fn decisions(db: &Connection, now: i64) -> rusqlite::Result<Vec<Value>> {
    db.prepare_cached(
        "SELECT f.card,f.bot,b.name,c.question,f.choice,f.resolved_by_jarvis_ms,f.route,f.class,f.team
         FROM bot_card_fallbacks f JOIN bot_cards c ON c.id=f.card LEFT JOIN bots b ON b.id=f.bot
         WHERE f.resolved_by_jarvis_ms>=?1 ORDER BY f.resolved_by_jarvis_ms DESC,f.card DESC LIMIT 500",
    )?
    .query_map([now - DECISIONS_MS], |row| {
        Ok(json!({
            "card": row.get::<_, i64>(0)?,
            "bot": row.get::<_, String>(1)?,
            "bot_name": row.get::<_, Option<String>>(2)?,
            "question": row.get::<_, String>(3)?,
            "choice": row.get::<_, Option<String>>(4)?,
            "decided_ms": row.get::<_, i64>(5)?,
            "route": row.get::<_, Option<String>>(6)?,
            "class": row.get::<_, Option<String>>(7)?,
            "team": row.get::<_, Option<String>>(8)?,
        }))
    })?
    .collect()
}

#[cfg(test)]
mod tests;
