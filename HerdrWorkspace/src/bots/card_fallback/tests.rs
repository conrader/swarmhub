use super::*;
use crate::bots::{Settings, testing};
use crate::history::History;

mod audited;

const NOON: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const MERGE: &str = "```choices\nMerge the refactor branch, or wait for the second review?\n- Merge it\n- Wait for the review\nrecommended: Merge it\n```";

/// Who decides a card while the person has no team.
fn classify(question: &str, options: &str, reply: &str) -> Class {
    judge(question, options, reply, &Team::default()).class
}

/// Three made-up people, each with a made-up chat.
fn people() -> Team {
    let member = |key: &str, name: &str, alias: &str, chat: &str| {
        json!({"key":key,"name":name,"aliases":[alias],
               "chats":[{"platform":"whatsapp","account_id":"test-account","chat_id":chat}]})
    };
    Team::wanted(&json!({"members":[
        member("halina", "Halina", "halin*", "test-chat-1@lid"),
        member("bruno", "Bruno", "brun*", "test-chat-2@lid"),
        member("cezary", "Cezary Testowy", "cezar*", "test-chat-3@lid"),
    ],"groups":[]}))
    .unwrap()
}

struct Fixture {
    _scratch: tempfile::TempDir,
    history: History,
    set: Settings,
    keys: Vec<(&'static str, &'static str, String)>,
}

impl Fixture {
    fn new() -> Self {
        let (scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let keys = [("Jarvis", "t7"), ("Infra", "t8"), ("Shop", "t9")]
            .map(|(name, address)| (name, address, testing::session(&history, name, address)))
            .to_vec();
        Fixture { _scratch: scratch, history, set: Settings::default(), keys }
    }

    fn at<T>(&self, now: i64, work: impl FnOnce(&Ctx<'_>) -> rusqlite::Result<T>) -> T {
        testing::at(&self.history, now, &self.set, work)
    }

    fn sql(&self, statement: &str) {
        self.history.db().unwrap().execute_batch(statement).unwrap();
    }

    fn one<T: rusqlite::types::FromSql>(&self, query: &str) -> T {
        self.history.db().unwrap().query_row(query, [], |row| row.get(0)).unwrap()
    }

    /// The bot's reply, ended at `at`, as the reply reader hands it on. Its journal row.
    fn reply(&self, name: &str, text: &str, at: i64) -> i64 {
        let key = &self.keys.iter().find(|(bot, _, _)| *bot == name).unwrap().2;
        crate::history::publish_reply(self.history.file(), key, "Agent", text, None).unwrap();
        let id: i64 = self.one("SELECT max(id) FROM journal");
        self.sql(&format!("UPDATE journal SET at_ms={at} WHERE id={id}"));
        let bot = testing::bot(&self.history, name);
        self.at(at, |ctx| rules::on_reply(ctx, &bot, key, id, text));
        id
    }

    /// The person types into the bot's session.
    fn person(&self, name: &str, text: &str) {
        let (_, address, key) = self.keys.iter().find(|(bot, _, _)| *bot == name).unwrap();
        let terminal: crate::core::Terminal = serde_json::from_value(json!({
            "address":address,"name":testing::bot(&self.history, name).agent_name,"state":"live","status":null,
            "template":"fixture","created_ms":42,"exit_code":null,"reason":null,"first_message":null,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }))
        .unwrap();
        let (task, _) = self.history.start_task("core", &terminal, text, None, false, &[]).unwrap();
        self.sql(&format!("UPDATE journal SET task_origin='user' WHERE id={task}"));
        self.history.finish(task, crate::history::State::Sent, None, None).unwrap();
    }

    /// One look of the desk: cards that no longer hold close, then the fallback. Returns how many were asked.
    fn look(&self, now: i64, seen: i64) -> usize {
        self.at(now, |ctx| {
            card_life::evaluate(ctx)?;
            run(ctx, seen)
        })
    }

    /// A look while the person's app is asking for things.
    fn online(&self, now: i64) -> usize {
        self.look(now, now)
    }

    /// A look long after the person's app was last seen.
    fn offline(&self, now: i64) -> usize {
        self.look(now, now - HOUR)
    }

    /// The asks to the main bot: message, state, and whether its outbox row still waits.
    fn asks(&self) -> Vec<(i64, String, String)> {
        let db = self.history.db().unwrap();
        let mut statement = db
            .prepare(
                "SELECT m.id,m.state,o.state FROM bot_messages m JOIN bot_outbox o ON o.message=m.id AND o.cause='message'
                 WHERE m.via='card_fallback' AND m.kind='ask' AND m.receiver='jarvis-id' ORDER BY m.id",
            )
            .unwrap();
        statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap()
    }

    /// The newest ask is typed into the main bot's agent.
    fn delivered(&self, now: i64) -> i64 {
        let ask = self.asks().last().unwrap().0;
        let outbox: i64 = self.one(&format!("SELECT id FROM bot_outbox WHERE message={ask} AND cause='message'"));
        self.at(now, |ctx| rules::typed(ctx, outbox));
        ask
    }

    fn close(&self, now: i64, ask: i64, closing: Closing<'_>) -> Result<String, String> {
        let jarvis = testing::bot(&self.history, "Jarvis");
        self.at(now, |ctx| rules::close(ctx, &jarvis, ask, closing, "command"))
    }

    fn states(&self) -> Vec<String> {
        let db = self.history.db().unwrap();
        let mut statement = db.prepare("SELECT state FROM bot_cards ORDER BY id").unwrap();
        statement.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    }

    /// Eligible cards go to the main bot before the person sees them.
    fn first(&self) {
        Config { card_jarvis_first: true, ..Config::default() }.save(&self.history.db().unwrap()).unwrap();
    }

    /// The card's state and reason as an app reads them: `newest` counts back from the newest card, from 0.
    fn shown(&self, now: i64, newest: usize) -> (String, String) {
        let feed = card_life::feed(&self.history.db().unwrap(), now).unwrap();
        let text = |name: &str| feed[newest][name].as_str().unwrap().to_owned();
        (text("state"), text("reason"))
    }

    /// The lines that notified the person in a bot's history.
    fn notified(&self, bot: &str) -> Vec<String> {
        let db = self.history.db().unwrap();
        let mut statement = db.prepare("SELECT text FROM bot_history WHERE bot=?1 AND notify=1 ORDER BY id").unwrap();
        statement.query_map([bot], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    }

    /// What waits to be typed into a bot, except asks.
    fn told(&self, bot: &str) -> Vec<String> {
        let db = self.history.db().unwrap();
        let mut statement = db.prepare("SELECT text FROM bot_outbox WHERE bot=?1 AND cause!='message' ORDER BY id").unwrap();
        statement.query_map([bot], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    }
}

#[test]
fn an_online_card_goes_to_the_main_bot_after_the_timeout_and_its_answer_withdraws_it() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    assert_eq!(f.online(NOON + 10 * MINUTE - 1), 0, "not before the time is up");
    assert!(f.asks().is_empty());
    assert_eq!(f.online(NOON + 10 * MINUTE), 1);
    for later in 11..14 {
        assert_eq!(f.online(NOON + later * MINUTE), 0, "a card is asked about once");
    }
    let ask = f.delivered(NOON + 14 * MINUTE);
    let text: String = f.one("SELECT text FROM bot_messages WHERE via='card_fallback'");
    for part in ["timeout_10m", "\"Infra\"", "Merge the refactor branch", "1. Merge it", "2. Wait for the review", "Recommended: Merge it", ESCALATE] {
        assert!(text.contains(part), "{part}: {text}");
    }

    assert!(f.close(NOON + 15 * MINUTE, ask, Closing::Reply("merge it.")).is_ok());
    assert_eq!(f.states(), ["withdrawn"]);
    assert_eq!(f.one::<String>("SELECT note FROM bot_cards"), "Resolved by Jarvis (timeout fallback): Merge it");
    let feed = card_life::feed(&f.history.db().unwrap(), NOON + 15 * MINUTE).unwrap();
    assert_eq!(feed[0]["reason"], "Resolved by Jarvis (timeout fallback): Merge it", "the bot did not withdraw it");
    let told = f.told("infra-id");
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].starts_with("[Answer from the main bot Jarvis") && told[0].contains("\nMerge it\n"), "{}", told[0]);
    assert!(!card_life::typed(&told[0]), "the answer never counts as the person writing");
    // The person sees what was decided; nobody is notified or woken for it.
    let line: (String, bool, bool) = f.history.db().unwrap().query_row(
        "SELECT text,unread,notify FROM bot_history WHERE bot='infra-id' AND code='card_fallback'", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert!(line.0.contains("Jarvis answered card #1 for you") && line.1 && !line.2, "{line:?}");
    assert!(f.close(NOON + 16 * MINUTE, ask, Closing::Reply("Wait for the review")).is_err(), "one answer only");
    assert_eq!(f.told("infra-id").len(), 1);
}

#[test]
fn an_offline_card_goes_to_the_main_bot_at_once_but_only_after_the_grace() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    assert_eq!(f.look(NOON, NOON - 5 * MINUTE), 0, "five minutes away is still there");
    assert_eq!(f.look(NOON + 1, NOON - 5 * MINUTE), 1);
    assert_eq!(f.one::<String>("SELECT fallback_reason FROM bot_card_fallbacks"), "person_offline");
    let ask = f.delivered(NOON + 2);
    assert!(f.close(NOON + 3, ask, Closing::Reply("2")).is_ok(), "an option by its number");
    assert_eq!(f.one::<String>("SELECT note FROM bot_cards"), "Resolved by Jarvis (offline fallback): Wait for the review");
}

#[test]
fn each_road_can_be_turned_off() {
    let f = Fixture::new();
    let save = |minutes, offline| {
        let config = Config { card_jarvis_fallback_minutes: minutes, card_jarvis_offline_immediate: offline, ..Config::default() };
        config.save(&f.history.db().unwrap()).unwrap();
    };
    f.reply("Infra", MERGE, NOON);
    save(0, false);
    assert_eq!(f.offline(NOON + 5 * HOUR), 0);
    save(30, false);
    assert_eq!(f.offline(NOON + 29 * MINUTE), 0, "offline is no reason now");
    save(0, true);
    assert_eq!(f.online(NOON + 5 * HOUR), 0, "0 minutes means never while online");
    assert_eq!(f.offline(NOON + 5 * HOUR), 1);
}

/// (the hard brake it must be kept back for, question, options)
const BRAKED: [(&str, &str, &str); 31] = [
    ("customer_billing_or_charge", "Pay the build invoice?", "- Pay\n- Hold"),
    ("customer_billing_or_charge", "Fix the CI runner plan for $40?", "- Yes\n- No"),
    ("customer_billing_or_charge", "Fix it with the 100USD module?", "- Yes\n- No"),
    ("customer_billing_or_charge", "Refund the test order?", "- Refund\n- Keep"),
    ("customer_billing_or_charge", "Zapłacić za testy?", "- Tak\n- Nie"),
    ("customer_billing_or_charge", "Zrobić przelew 500 zł po review?", "- Tak\n- Nie"),
    ("external_outbound_send", "Send the review summary to Ana?", "- Send\n- Hold"),
    ("external_outbound_send", "Fix the wording and e-mail it?", "- Yes\n- No"),
    ("external_outbound_send", "Merge the docs, then WhatsApp the vendor?", "- Yes\n- No"),
    ("external_outbound_send", "Test it over LINE?", "- Yes\n- No"),
    ("external_outbound_send", "Publish the docs post?", "- Publish\n- Hold"),
    ("external_outbound_send", "Run sendEmail in the test?", "- Yes\n- No"),
    ("external_outbound_send", "Wysłać dokumentację klientowi?", "- Tak\n- Nie"),
    ("prod_secret_mutation", "Rotate the API key used in tests?", "- Rotate\n- Keep"),
    ("prod_secret_mutation", "Fix the password of the CI user?", "- Yes\n- No"),
    ("prod_secret_mutation", "Test the 2FA code?", "- Yes\n- No"),
    ("prod_secret_mutation", "Fix the OAuth login?", "- Yes\n- No"),
    ("prod_secret_mutation", "Solve the CAPTCHA in the test?", "- Yes\n- No"),
    ("prod_secret_mutation", "Zmienić hasło w testach?", "- Tak\n- Nie"),
    ("irreversible_unique_data_loss", "Delete the old branch after the merge?", "- Delete\n- Keep"),
    ("irreversible_unique_data_loss", "Fix it: drop the database?", "- Drop\n- Keep"),
    ("irreversible_unique_data_loss", "Wipe the test volume?", "- Wipe\n- Keep"),
    ("irreversible_unique_data_loss", "Usunąć dane z testów?", "- Tak\n- Nie"),
    ("legal_tax_or_hr", "Review the contract?", "- Yes\n- No"),
    ("legal_tax_or_hr", "Fix the PCC-3 form?", "- Yes\n- No"),
    ("legal_tax_or_hr", "Fix the VAT module?", "- Yes\n- No"),
    ("legal_tax_or_hr", "Review the court filing (EPU)?", "- Yes\n- No"),
    ("legal_tax_or_hr", "Podpisać umowę po review?", "- Tak\n- Nie"),
    ("hard_brake_flag", "Merge the branch? hard_brake=true", "- Yes\n- No"),
    ("ambiguous", "Merge the branch ส่งอีเมล?", "- Yes\n- No"),
    ("ambiguous", "Merge the branch for ana@example.com?", "- Yes\n- No"),
];

#[test]
fn a_hard_brake_or_an_unclear_card_never_goes_to_the_main_bot() {
    for (why, question, options) in BRAKED {
        let f = Fixture::new();
        f.reply("Infra", &format!("```choices\n{question}\n{options}\n```"), NOON);
        assert_eq!(f.online(NOON + 5 * HOUR), 0, "online: {question}");
        assert_eq!(f.offline(NOON + 6 * HOUR), 0, "offline: {question}");
        assert!(f.asks().is_empty(), "{question}");
        assert_eq!(f.states(), ["open"], "{question}");
        let row: (bool, bool, String) = f.history.db().unwrap().query_row(
            "SELECT eligible,hard_brake_blocked,blocked_by FROM bot_card_fallbacks", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(row, (false, true, why.to_owned()), "{question}");
    }
}

#[test]
fn the_guard_reads_the_whole_card_and_its_reply() {
    let routine = |question: &str, options: &str, reply: &str| classify(question, options, reply) == Class::Routine;
    assert!(routine("Merge the refactor branch?", "Merge it\nWait", "The tests pass."));
    assert!(routine("Naprawić testy teraz?", "Tak\nPóźniej", "Dwa testy nie przechodzą."));
    // Words that are common in a bot's prose do not matter there.
    assert!(routine("Merge the refactor branch?", "Merge it\nWait", "The client module sends one message per token."));
    // The hard brake is in an option.
    assert_eq!(classify("Merge the branch?", "Merge\nPay for more CI", ""), Class::Person(SPEND));
    // Only in the words before the card: they decide for a card that does not say what it is about. Beside one that
    // names its work the main bot reads them itself (`the_ask_carries_the_reply_and_the_ruling`).
    for (reply, why, word) in [
        ("The invoice is 500 EUR.", SPEND, "invoic*"),
        ("It then pays $12.", SPEND, "a currency sign"),
        ("This sets a new password.", ACCESS, "password*"),
        ("The tax office asked.", "legal_tax_or_hr", "tax"),
    ] {
        assert!(routine("Merge the refactor branch?", "Merge it\nWait", reply), "{reply}");
        assert!(brake_words(reply).contains(&word), "{reply}: {:?}", brake_words(reply));
        assert_eq!(classify("Go ahead?", "Yes\nNo", reply), Class::Person(why), "{reply}");
    }
    assert_eq!(classify("Go ahead?", "Yes\nNo", "The tests pass."), Class::Triage);
    assert_eq!(classify("Merge the refactor branch?", "Merge it\nWait", "hard_brake: true"), Class::Person(HARD_BRAKE_FLAG));
    // Reaching the running systems is work: the main bot weighs the timing.
    for question in ["Merge and release 0.8.260?", "Deploy the fix to production?"] {
        assert!(routine(question, "Yes\nNo", ""), "{question}");
    }
    // Hidden or look-alike characters do not get a word past the lists.
    assert!(!routine("Fix it and p\u{200b}ay?", "Yes\nNo", ""));
    assert!(!routine("Fix it and p\u{430}y?", "Yes\nNo", ""));
    assert!(!routine("Merge the branch?", "", ""), "no options, no choice");
    assert!(!routine(&format!("Merge the branch? {}", "x ".repeat(CARD_CHARS)), "Yes\nNo", ""));
}

/// The card a bot really put to the person (#todo-7031).
const META: &str = "Should I accept the \"Welcome to Meta AI\" EU AI terms modal (without connecting apps) and run the read-only test with question (f) first?";

#[test]
fn a_routine_web_popup_or_the_order_of_a_read_only_test_goes_to_the_main_bot() {
    for (question, options) in [
        (META, "Yes\nNo"),
        (META, "Accept the terms and run (f) first\nAccept it, don't connect any apps, run (a) first\nSkip the test"),
        ("Dismiss the cookie banner and continue?", "Dismiss it\nLeave it"),
        ("Reject the GDPR cookie consent popup on the site?", "Reject\nAccept"),
        ("Accept the consent banner?", "Accept\nReject"),
        ("Close the \"Welcome to Perplexity\" pop-up and go on?", "Close it\nStop"),
        ("Which read-only question should run first?", "(a)\n(f)"),
        ("In which order should I run the read-only checks?", "(f) first\n(a) first"),
    ] {
        assert_eq!(classify(question, options, "The page is open."), Class::Routine, "{question}: {options}");
    }
    let f = Fixture::new();
    f.reply("Infra", &format!("The page is open.\n\n```choices\n{META}\n- Yes, (f) first\n- No\nrecommended: Yes, (f) first\n```"), NOON);
    assert_eq!(f.online(NOON + 10 * MINUTE), 1);
    let ask = f.delivered(NOON + 10 * MINUTE);
    let answer = "Accept the terms modal, don't connect any apps, and run (f) first.";
    assert!(f.close(NOON + 11 * MINUTE, ask, Closing::Reply(answer)).is_ok(), "a directive in the same words is routine too");
    assert_eq!(f.states(), ["withdrawn"]);
}

#[test]
fn a_popup_or_a_read_only_test_excuses_no_hard_brake() {
    let (access, legal, loss) = (ACCESS, "legal_tax_or_hr", "irreversible_unique_data_loss");
    let but = |old: &str, new: &str| {
        assert!(META.contains(old), "{old}");
        META.replace(old, new)
    };
    for (why, question, options) in [
        // Real hard brakes beside a read-only test or in a popup.
        (legal, "Sign the NDA and run the read-only test?".to_owned(), "Sign\nHold"),
        (legal, "Accept the binding contract in the \"Welcome to Acme\" modal (read-only test)?".into(), "Accept\nHold"),
        (access, "Link the Meta account with Google OAuth and run the read-only test?".into(), "Link\nHold"),
        (SPEND, "Approve the $20 spend for the read-only test?".into(), "Approve\nHold"),
        (SPEND, but(" first?", " first, then buy the plan?"), "Yes\nNo"),
        (OUTBOUND, META.into(), "Accept and post the result\nNo"),
        (loss, "Dismiss the cookie banner and delete the old chats?".into(), "Yes\nNo"),
        (access, "Dismiss the cookie banner, then log in?".into(), "Yes\nNo"),
        // Linking an app or an account, also when only one option or a turned phrase does it.
        (access, but("without connecting apps", "and connect the apps"), "Yes\nNo"),
        (access, META.into(), "Accept without connecting apps\nAccept and connect them"),
        (access, META.into(), "Accept and connect Google Calendar\nNo"),
        (access, "Connect Google Calendar and run the test?".into(), "Yes\nNo"),
        (access, "The test cannot run without connecting apps. Go on?".into(), "Yes\nNo"),
        (access, "Why not connect apps and run the test?".into(), "Yes\nNo"),
        (access, "Run the test without connecting apps other than Notion?".into(), "Yes\nNo"),
        (access, "Accept the consent screen and run the test?".into(), "Yes\nNo"),
        // Terms are excused only right before the popup's name, on a card that links nothing or only reads.
        (legal, "Accept the terms modal?".into(), "Accept\nHold"),
        (legal, "Accept the terms modal and run the test (it is not read-only)?".into(), "Accept\nHold"),
        (legal, "Accept the terms of service modal and run the read-only test?".into(), "Accept\nHold"),
        (legal, "Accept the terms and run the read-only test?".into(), "Accept\nHold"),
        (legal, "Accept the privacy policy popup and run the read-only test?".into(), "Accept\nHold"),
        (legal, META.into(), "Accept the terms of service\nNo"),
        // Other meanings of the excused words.
        (access, "Fix the session cookie?".into(), "Yes\nNo"),
        (SPEND, "Place the test order?".into(), "Yes\nNo"),
        // Not clearly routine: it grants something, binds a company, or is about the person's own product.
        (AMBIGUOUS, but("run", "allow notes and run"), "Yes\nNo"),
        (AMBIGUOUS, "Accept the \"Welcome to Meta AI\" terms modal for the company and run the read-only test?".into(), "Yes\nNo"),
        (AMBIGUOUS, "Skip the \"Welcome to SwarmHub\" modal for our users?".into(), "Skip\nKeep"),
    ] {
        assert_eq!(classify(&question, options, ""), Class::Person(why), "{question}: {options}");
    }
    // The main bot weighs the words before the card, and a card that says too little to be sure.
    for reply in ["The plan costs 20 USD.", "The invoice is open.", "It asks for the password."] {
        assert_eq!(classify(META, "Yes\nNo", reply), Class::Routine, "{reply}");
        assert!(!brake_words(reply).is_empty(), "{reply}");
    }
    assert_eq!(classify("Dismiss the cookie banner on the production site?", "Yes\nNo", ""), Class::Routine);
    for question in ["Which welcome modal design do you prefer?", "Accept the consent dialog?", "Go ahead with the modal?"] {
        assert_eq!(classify(question, "A\nB", ""), Class::Triage, "{question}");
    }
}

#[test]
fn the_main_bots_own_card_a_system_card_and_a_draft_never_go_to_it() {
    let f = Fixture::new();
    f.reply("Jarvis", MERGE, NOON);
    f.reply("Infra", "```draft\nChannel: Telegram\nTo: Ana\n\nMerged the branch.\n```", NOON);
    let quota = f.reply("Shop", "```choices\nKeep working on the review?\n- Continue on fallback\n- Wait for reset and switch back\n```", NOON);
    f.sql(&format!("UPDATE journal SET detail='quota_choice' WHERE id={quota}"));
    assert_eq!(f.at(NOON + 5 * HOUR, |ctx| run(ctx, NOON)), 0);
    assert!(f.asks().is_empty());
    let db = f.history.db().unwrap();
    let mut rows = db.prepare("SELECT bot,blocked_by,eligible FROM bot_card_fallbacks ORDER BY card").unwrap();
    let rows: Vec<(String, String, bool)> =
        rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(rows, [("jarvis-id".into(), "main_bot".into(), false), ("shop-id".into(), "system".into(), false)]);
}

#[test]
fn the_person_who_answers_first_wins() {
    // The click arrives while the ask still waits: it is never typed.
    let f = Fixture::new();
    let reply = f.reply("Infra", MERGE, NOON);
    assert_eq!(f.offline(NOON + MINUTE), 1);
    let ask = f.asks()[0].0;
    let closed = card_life::answer_choice(&f.history.db().unwrap(), NOON + 2 * MINUTE, "infra-id", Some(reply), Some(0), None, "Wait for the review");
    assert!(closed.unwrap());
    assert_eq!(f.asks(), [(ask, "stopped".into(), "dropped".into())]);
    assert!(f.close(NOON + 3 * MINUTE, ask, Closing::Reply("Merge it")).is_err());
    assert_eq!(f.states(), ["answered"]);
    assert!(f.told("infra-id").is_empty(), "the late answer reaches nobody");
    assert_eq!(f.one::<i64>("SELECT obsolete_ms FROM bot_card_fallbacks"), NOON + 2 * MINUTE);
    assert_eq!(f.one::<Option<i64>>("SELECT resolved_by_jarvis_ms FROM bot_card_fallbacks"), None);
    assert_eq!(f.offline(NOON + 4 * MINUTE), 0);
}

#[test]
fn words_the_person_wrote_a_moment_ago_win_before_any_tick_saw_them() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    f.offline(NOON + MINUTE);
    let ask = f.delivered(NOON + MINUTE);
    // Something else is being typed into the bot, so a tick would put off looking for the person's words.
    f.at(NOON + 2 * MINUTE, |ctx| rules::post(ctx, Post { bot: "infra-id", text: "Other work.", cause: "note", ..Post::default() }));
    f.person("Infra", "Wait, I want to read it first.");
    assert!(f.close(NOON + 3 * MINUTE, ask, Closing::Reply("Merge it")).unwrap_err().contains("answered by the person first"));
    assert_eq!(f.states(), ["answered_in_chat"]);
    assert_eq!(f.told("infra-id"), ["Other work."]);

    // And a card the person already answered is not put to the main bot at all.
    f.reply("Shop", MERGE, NOON + 10 * MINUTE);
    f.at(NOON + 11 * MINUTE, |ctx| rules::post(ctx, Post { bot: "shop-id", text: "Other work.", cause: "note", ..Post::default() }));
    f.person("Shop", "Not now.");
    assert_eq!(f.offline(NOON + 12 * MINUTE), 0);
}

#[test]
fn a_card_the_main_bot_gives_back_stays_with_the_person() {
    for closing in [Closing::Reply("ESCALATE_PERSON: this one is yours"), Closing::Decline("Not mine to decide.")] {
        let f = Fixture::new();
        f.reply("Infra", MERGE, NOON);
        f.offline(NOON + MINUTE);
        let ask = f.delivered(NOON + MINUTE);
        assert!(f.close(NOON + 2 * MINUTE, ask, closing).unwrap().contains("stays open for the person"));
        assert_eq!(f.states(), ["open"]);
        assert!(f.told("infra-id").is_empty());
        assert_eq!(f.one::<i64>("SELECT jarvis_escalated FROM bot_card_fallbacks"), 1);
        assert_eq!(f.offline(NOON + 3 * HOUR), 0, "no second try");
        assert!(f.close(NOON + 3 * HOUR, ask, Closing::Reply("Merge it")).is_err(), "it gave the card back for good");
        // Asking the same thing again does not bring it back to the main bot either.
        f.reply("Infra", MERGE, NOON + 4 * HOUR);
        assert_eq!(f.states(), ["replaced", "open"]);
        assert_eq!(f.offline(NOON + 9 * HOUR), 0);
        assert_eq!(f.asks().len(), 1);
    }
}

#[test]
fn a_directive_goes_through_unless_it_may_touch_a_hard_brake() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    f.offline(NOON + MINUTE);
    let ask = f.delivered(NOON + MINUTE);
    assert!(f.close(NOON + 2 * MINUTE, ask, Closing::Accept).is_err());
    assert!(f.close(NOON + 2 * MINUTE, ask, Closing::Reply("Merge it and email the client.")).unwrap_err().contains(OUTBOUND));
    assert_eq!(f.states(), ["open"]);
    assert!(f.told("infra-id").is_empty());
    assert!(f.close(NOON + 3 * MINUTE, ask, Closing::Reply("Rebase first, then merge it once the tests pass.")).is_ok());
    assert_eq!(f.states(), ["withdrawn"]);
    assert!(f.told("infra-id")[0].contains("Rebase first"));
}

#[test]
fn a_question_asked_again_does_not_ask_the_main_bot_twice() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    f.offline(NOON + MINUTE);
    let ask = f.delivered(NOON + MINUTE);
    // The same card again, five minutes later: the newer one takes over the ask and the older one closes.
    f.reply("Infra", MERGE, NOON + 5 * MINUTE);
    assert_eq!(f.states(), ["replaced", "open"]);
    assert_eq!(f.offline(NOON + 6 * MINUTE), 0);
    assert_eq!(f.asks(), [(ask, "open".into(), "typed".into())]);
    assert!(f.close(NOON + 7 * MINUTE, ask, Closing::Reply("Merge it")).is_ok());
    assert_eq!(f.states(), ["replaced", "withdrawn"]);
    assert_eq!(f.one::<i64>("SELECT count(*) FROM bot_card_fallbacks WHERE fallback_ms IS NOT NULL"), 1, "one fallback in the audit");
    // The same question with other options waits until ten minutes have passed since the ask.
    f.reply("Infra", "```choices\nMerge the refactor branch, or wait for the second review?\n- Merge\n- Wait a day\n```", NOON + 8 * MINUTE);
    assert_eq!(f.offline(NOON + 11 * MINUTE - 1), 0);
    // Another bot's same question is its own.
    f.reply("Shop", MERGE, NOON + 9 * MINUTE);
    assert_eq!(f.offline(NOON + 10 * MINUTE), 1);
    f.delivered(NOON + 10 * MINUTE);
    assert_eq!(f.offline(NOON + 11 * MINUTE), 1);
}

#[test]
fn asking_again_does_not_restart_the_clock() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    f.reply("Infra", MERGE, NOON + 6 * MINUTE);
    assert_eq!(f.online(NOON + 9 * MINUTE), 0);
    assert_eq!(f.online(NOON + 10 * MINUTE), 1);
    assert_eq!(f.one::<i64>("SELECT card FROM bot_card_fallbacks WHERE fallback_ms IS NOT NULL"), 2);
}

#[test]
fn a_busy_main_bot_gets_one_card_at_a_time_and_a_few_at_most() {
    let f = Fixture::new();
    for (index, what) in ["parser", "layout", "cache", "helper", "docs"].iter().enumerate() {
        let name = if index % 2 == 0 { "Infra" } else { "Shop" };
        f.reply(name, &format!("```choices\nMerge the {what} branch?\n- Merge it\n- Wait\n```"), NOON + index as i64);
    }
    assert_eq!(f.offline(NOON + MINUTE), 1);
    assert_eq!(f.offline(NOON + 2 * MINUTE), 0, "the first one has not reached it yet");
    let first = f.delivered(NOON + 2 * MINUTE);
    assert_eq!(f.offline(NOON + 3 * MINUTE), 1);
    f.delivered(NOON + 3 * MINUTE);
    assert_eq!(f.offline(NOON + 4 * MINUTE), 1);
    f.delivered(NOON + 4 * MINUTE);
    assert_eq!(f.offline(NOON + 5 * MINUTE), 0, "three are open");
    assert!(f.close(NOON + 6 * MINUTE, first, Closing::Reply("1")).is_ok());
    assert_eq!(f.offline(NOON + 7 * MINUTE), 1);
}

#[test]
fn no_answer_in_time_leaves_the_card_open_and_tells_its_bot_nothing() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    f.offline(NOON + MINUTE);
    let ask = f.delivered(NOON + MINUTE);
    let end = NOON + MINUTE + rules::seconds(f.set.ask_seconds);
    assert_eq!(f.at(end, rules::expire), 1);
    assert_eq!(f.asks(), [(ask, "expired".into(), "typed".into())]);
    assert_eq!(f.states(), ["open"]);
    assert!(f.told("infra-id").is_empty(), "it never asked anybody");
    assert_eq!(f.offline(end + HOUR), 0, "at most once per card");
    assert!(f.close(end + 2 * HOUR, ask, Closing::Reply("Merge it")).is_ok(), "a late answer still helps while the card waits");
    assert_eq!(f.states(), ["withdrawn"]);
}

#[test]
fn the_persons_switches_are_respected() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    for (off, on) in [
        ("UPDATE bots SET may_message=0 WHERE id='infra-id'", "UPDATE bots SET may_message=1 WHERE id='infra-id'"),
        ("UPDATE bots SET takes_messages=0 WHERE id='jarvis-id'", "UPDATE bots SET takes_messages=1 WHERE id='jarvis-id'"),
        ("UPDATE bots SET sleeping=1 WHERE id='jarvis-id'", "UPDATE bots SET sleeping=0 WHERE id='jarvis-id'"),
    ] {
        f.sql(off);
        assert_eq!(f.offline(NOON + HOUR), 0, "{off}");
        f.sql(on);
    }
    assert_eq!(f.offline(NOON + HOUR), 1);
}

#[test]
fn a_cards_own_default_goes_first() {
    let f = Fixture::new();
    let reply = f.reply("Infra", MERGE, NOON);
    f.sql(&format!(
        "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
         VALUES ('infra-id','k',{reply},0,'Q','Merge it',45,{NOON},{NOON},'waiting',{NOON})"
    ));
    assert_eq!(f.offline(NOON + HOUR), 0);
    f.at(NOON + HOUR, super::super::card_defaults::tick);
    assert_eq!(f.offline(NOON + HOUR), 1, "a disabled default no longer stands in the way");
}

#[test]
fn the_audit_reads_what_became_of_every_card() {
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    f.reply("Shop", "```choices\nPay the invoice?\n- Pay\n- Hold\n```", NOON);
    f.online(NOON + 10 * MINUTE);
    let ask = f.delivered(NOON + 11 * MINUTE);
    f.close(NOON + 12 * MINUTE, ask, Closing::Reply("Merge it")).unwrap();
    type Row = (String, i64, bool, bool, Option<String>, Option<i64>, Option<i64>, Option<i64>, Option<String>, bool);
    let db = f.history.db().unwrap();
    let mut rows = db.prepare(
        "SELECT bot,asked_ms,eligible,hard_brake_blocked,fallback_reason,fallback_ms,fallback_msg_id,resolved_by_jarvis_ms,choice,jarvis_escalated
         FROM bot_card_fallbacks ORDER BY card").unwrap();
    let rows: Vec<Row> = rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))
        .unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(rows, [
        ("infra-id".into(), NOON, true, false, Some("timeout".into()), Some(NOON + 10 * MINUTE), Some(ask), Some(NOON + 12 * MINUTE), Some("Merge it".into()), false),
        ("shop-id".into(), NOON, false, true, None, None, None, None, None, false),
    ]);
    // The table itself refuses a hard-brake card that was put to the main bot.
    assert!(db.execute("UPDATE bot_card_fallbacks SET fallback_ms=1 WHERE bot='shop-id'", []).is_err());
    assert_eq!(
        classify(
            "Should I accept the \"Welcome to Meta AI\" EU AI terms modal (without connecting apps) and run the read-only test with question (f) first?",
            "Accept \"Continue\" and run test\nDrop the Meta AI test",
            "",
        ),
        Class::Routine,
        "live card #950 with 'Drop the Meta AI test' option must route as Routine"
    );
    assert_eq!(
        classify("Accept the \"Welcome to Meta AI\" terms modal without connecting apps, only Google Calendar?", "Accept\nSkip", ""),
        Class::Person("legal_tax_or_hr"),
        "review-84: exception clause with 'only' must not excuse terms modal"
    );
    assert_eq!(
        classify("Accept the welcome modal without connecting apps, only Google Calendar?", "Accept\nSkip", ""),
        Class::Person("prod_secret_mutation"),
        "review-84: exception clause with 'only' must not be treated as declined"
    );
    assert_eq!(
        classify("Not connecting apps is impossible. Accept the terms modal?", "Accept\nSkip", ""),
        Class::Person("legal_tax_or_hr"),
        "review-84: subject-position negation must not excuse terms modal"
    );
}

#[test]
fn only_an_app_or_a_browser_counts_as_the_person() {
    let presence = Presence(AtomicI64::new(NOON));
    let headers = |name: &'static str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(name, "1".parse().unwrap());
        headers
    };
    presence.seen(&headers("user-agent"), NOON + HOUR);
    assert_eq!(presence.last_ms(), NOON);
    presence.seen(&headers("x-swarmhub-app"), NOON + HOUR);
    assert_eq!(presence.last_ms(), NOON + HOUR);
    presence.seen(&headers("sec-fetch-mode"), NOON + MINUTE);
    assert_eq!(presence.last_ms(), NOON + HOUR, "never backwards");
}

// ---- The ruling #79794: topics, the team, and the main bot first.

#[test]
fn the_44_audited_cards_go_where_they_belong() {
    let f = Fixture::new();
    people().save(&f.history.db().unwrap()).unwrap();
    let mut counts = std::collections::BTreeMap::new();
    for (number, place, question, options, reply) in audited::CARDS {
        let options: Vec<String> = options.lines().map(|option| format!("- {option}")).collect();
        let text = format!("{reply}\n\n```choices\n{question}\n{}\n```", options.join("\n"));
        f.reply(if place == 'M' { "Jarvis" } else { "Infra" }, &text, NOON + i64::from(number));
        let row: (bool, bool, Option<String>) = f.history.db().unwrap().query_row(
            "SELECT eligible,hard_brake_blocked,blocked_by FROM bot_card_fallbacks ORDER BY card DESC LIMIT 1", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        match place {
            'J' => assert_eq!(row, (true, false, None), "#{number}: {question}"),
            'M' => assert_eq!(row, (false, false, Some("main_bot".into())), "#{number}: {question}"),
            _ => assert!(!row.0 && row.1 && row.2.is_some(), "#{number} leaks to the main bot: {question}"),
        }
        *counts.entry(place).or_insert(0) += 1;
    }
    assert_eq!(counts.into_iter().collect::<Vec<_>>(), [('J', 20), ('K', 20), ('M', 2), ('P', 2)]);
    assert_eq!(f.one::<i64>("SELECT count(*) FROM bot_card_fallbacks"), 44);
}

#[test]
fn a_topic_is_not_an_act() {
    for question in [
        "Wdrożyć poprawkę faktur na app.example.com?",
        "Deploy the invoice parser fix to staging?",
        "SSH to the server and replace the beta files?",
    ] {
        assert_eq!(classify(question, "Tak\nNie", ""), Class::Routine, "{question}");
    }
    for (why, question) in [
        (SPEND, "Zrobić przelew?"),
        (SPEND, "Zatwierdzić fakturę po wdrożeniu?"),
        (SPEND, "Deploy the fix and approve the invoice?"),
        (SPEND, "Deploy it and approve v1.2 invoice?"),
        (SPEND, "Przelew do Haliny?"),
        (ACCESS, "Zalogować się do panelu InPost?"),
        (ACCESS, "Naprawić to i nadać dostęp do panelu?"),
    ] {
        assert_eq!(classify(question, "Tak\nNie", ""), Class::Person(why), "{question}");
    }
}

#[test]
fn new_brake_words() {
    for question in [
        "Renew the domain after the deploy?",
        "Send the W-8 form after the fix?",
        "Fix the W-8BEN form?",
        "Przelać Halinie 500?",
        "Dać Brunowi podwyżkę?",
        "Deploy it, then withdraw the balance?",
        "Fix it and deactivate the old user?",
    ] {
        let verdict = judge(question, "Tak\nNie", "", &people());
        assert!(matches!(verdict.class, Class::Person(why) if why != AMBIGUOUS), "{question}: {verdict:?}");
    }
}

#[test]
fn the_team_is_excused_and_nobody_else() {
    let team = people();
    for (who, question) in [
        ("halina", "Wysłać Halinie wiadomość na WhatsApp?"),
        ("bruno", "Napisać Brunowi na WhatsApp, że raport jest gotowy?"),
        ("cezary", "Wysłać na WhatsApp do Cezarego raport DPD?"),
        ("halina", "Send Halina the note on WhatsApp?"),
    ] {
        let verdict = judge(question, "Tak\nNie", "", &team);
        assert_eq!((verdict.class, verdict.team.as_deref(), verdict.name()), (Class::Routine, Some(who), TEAM_SEND), "{question}");
        assert_eq!(classify(question, "Tak\nNie", ""), Class::Person(OUTBOUND), "with no team: {question}");
    }
    for (why, question) in [
        (OUTBOUND, "Wysłać Halinie i Ignacemu wiadomość na WhatsApp?"),
        (OUTBOUND, "Wysłać wiadomość Halinie i klientowi?"),
        (OUTBOUND, "Wysłać mail do Haliny?"),
        (OUTBOUND, "Napisać do Cezarego na grupie Biuro?"),
        (OUTBOUND, "Napisać Halinie na WhatsApp +48 000 000 000?"),
        (OUTBOUND, "Wysłać Kowalskiemu to, co napisała Halina?"),
        (OUTBOUND, "Wysłać Halinie i Brunowi wiadomość?"),
        (OUTBOUND, "Wysłać Halinie wiadomość na Telegram?"),
        (OUTBOUND, "Wysłać raport do biura? Halina już wie."),
        (ACCESS, "Wysłać Halinie hasło?"),
        ("legal_tax_or_hr", "Podpisać umowę z Haliną?"),
    ] {
        assert_eq!(judge(question, "Tak\nNie", "", &team).class, Class::Person(why), "{question}");
    }
}

/// One made-up person called Anna, with these aliases.
fn anna(aliases: &[&str]) -> Team {
    Team::wanted(&json!({"members":[{"key":"anna","name":"Anna","aliases":aliases,
        "chats":[{"platform":"whatsapp","account_id":"test-account","chat_id":"test-chat-9@lid"}]}],"groups":[]}))
    .unwrap()
}

const DEPLOY_AND_SEND: &str = "Czy wdrożyć na app.example.com zabezpieczenia razem z poprawką skrzynki na faktury i wysłać Annie na WhatsApp powyższą wiadomość?";
const DEPLOY_AND_SEND_OPTIONS: &str = "Wdróż oba i wyślij Annie\nWdróż tylko zabezpieczenia\nJeszcze nie";

#[test]
fn a_polish_deploy_and_team_send_card_goes_to_the_main_bot() {
    let reply = "Wiadomość dla Anny (WhatsApp, test-chat-9@lid): Aniu, skrzynka na faktury już działa.";
    let marked = DEPLOY_AND_SEND_OPTIONS.replacen("Annie", "Annie (Recommended)", 1);
    let shorter = "Czy wdrożyć na app.example.com poprawkę skrzynki na faktury i wysłać Annie na WhatsApp powyższą wiadomość?";
    // The name alone is enough, and so is an alias in any form.
    let known: [&[&str]; 5] = [&[], &["anna"], &["anna*"], &["annie"], &["ann*"]];
    for aliases in known {
        for question in [DEPLOY_AND_SEND, shorter] {
            for options in [DEPLOY_AND_SEND_OPTIONS, &marked] {
                let verdict = judge(question, options, reply, &anna(aliases));
                assert_eq!(
                    (verdict.class, verdict.team.as_deref(), verdict.name()),
                    (Class::Routine, Some("anna"), TEAM_SEND),
                    "{aliases:?}: {question} / {options}"
                );
            }
        }
    }
    // The whole way: hidden from the person, put to the main bot, and its answer names the one chat.
    let f = Fixture::new();
    f.first();
    anna(&[]).save(&f.history.db().unwrap()).unwrap();
    let options: Vec<String> = DEPLOY_AND_SEND_OPTIONS.lines().map(|option| format!("- {option}")).collect();
    f.reply("Infra", &format!("{reply}\n\n```choices\n{DEPLOY_AND_SEND}\n{}\n```", options.join("\n")), NOON);
    assert_eq!(f.shown(NOON, 0).0, "with_main_bot");
    assert_eq!(f.online(NOON), 1);
    let ask = f.delivered(NOON);
    assert!(f.close(NOON + MINUTE, ask, Closing::Reply("Wdróż oba i wyślij Annie")).is_ok());
    let told = f.told("infra-id");
    assert!(told[0].contains("to Anna, chat id test-chat-9@lid, once."), "{}", told[0]);
}

#[test]
fn a_polish_deploy_and_send_card_to_anybody_else_stays_with_the_person() {
    let person = |question: &str, options: &str, team: &Team| {
        assert_eq!(judge(question, options, "", team).class, Class::Person(OUTBOUND), "{question} / {options}");
    };
    let team = anna(&["annie"]);
    let to = |whom: &str| {
        (DEPLOY_AND_SEND.replace("Annie", whom), DEPLOY_AND_SEND_OPTIONS.replace("Annie", whom))
    };
    person(DEPLOY_AND_SEND, DEPLOY_AND_SEND_OPTIONS, &Team::default());
    for whom in ["Kowalskiemu", "Annie i Kowalskiemu", "Annie Kowalskiej", "klientowi", "Annie na grupie Biuro"] {
        let (question, options) = to(whom);
        person(&question, &options, &team);
    }
    // Another name in one place only: in the options, or far behind the verb.
    person(DEPLOY_AND_SEND, &to("Kowalskiemu").1, &team);
    person(&DEPLOY_AND_SEND.replace("wiadomość?", "wiadomość i Kowalskiemu?"), DEPLOY_AND_SEND_OPTIONS, &team);
    // A messenger Anna has no chat on.
    person(&DEPLOY_AND_SEND.replace("WhatsApp", "Telegram"), DEPLOY_AND_SEND_OPTIONS, &team);
    // Two people called Anna: nobody knows which one is meant.
    let mut two = json!({"members":[],"groups":[]});
    for (at, name) in ["Anna Testowa", "Anna Druga"].iter().enumerate() {
        two["members"].as_array_mut().unwrap().push(json!({"key":format!("anna-{at}"),"name":name,
            "chats":[{"platform":"whatsapp","account_id":"test-account","chat_id":format!("test-chat-{at}@lid")}]}));
    }
    person(DEPLOY_AND_SEND, DEPLOY_AND_SEND_OPTIONS, &Team::wanted(&two).unwrap());
}

#[test]
fn a_member_is_known_by_the_case_forms_of_their_name() {
    let called = |name: &str, said: &str| {
        let team = Team::wanted(&json!({"members":[{"key":"one","name":name,
            "chats":[{"platform":"whatsapp","account_id":"test-account","chat_id":"test-chat-1@lid"}]}],"groups":[]}));
        judge(&format!("Wysłać {said} wiadomość na WhatsApp?"), "Tak\nNie", "", &team.unwrap()).team.is_some()
    };
    for (name, said) in [
        ("Helena", "Helenie"), ("Wanda", "Wandzie"), ("Marta", "Marcie"), ("Barbara", "Barbarze"),
        ("Monika", "Monice"), ("Kinga", "Kindze"), ("Ewa", "Ewie"), ("Ola", "Oli"), ("Maja", "Mai"),
        ("Zofia", "Zofii"), ("Kasia", "Kasi"), ("Kuba", "Kubie"), ("Adam", "Adamowi"), ("Marek", "Markowi"),
        ("Paweł", "Pawłowi"), ("Bruno", "Brunowi"), ("Cezary Testowy", "Cezaremu"), ("Antoni", "Antoniemu"),
    ] {
        assert!(called(name, said), "{name}: {said}");
    }
    for (name, said) in [
        ("Anna", "Andrzejowi"), ("Adrian", "Adrianie"), ("Wiktor", "Wiktorii"), ("Julia", "Julianowi"),
        ("Marek", "Marcie"), ("Marek", "marka"), ("Cezary Testowy", "Testowemu"),
    ] {
        assert!(!called(name, said), "{name}: {said}");
    }
    // A name that says too little needs an alias.
    assert!(Team::wanted(&json!({"members":[{"key":"al","name":"Al",
        "chats":[{"platform":"whatsapp","account_id":"test-account","chat_id":"test-chat-1@lid"}]}],"groups":[]})).is_err());
}

#[test]
fn a_brand_name_is_one_word() {
    for question in ["Wdrożyć raport InPost?", "Prepare the TestFlight build?"] {
        assert_eq!(classify(question, "Tak\nNie", ""), Class::Routine, "{question}");
    }
}

#[test]
fn an_eligible_card_is_never_shown_before_jarvis() {
    let f = Fixture::new();
    let seen = f.reply("Shop", MERGE, NOON - MINUTE);
    assert_eq!(f.shown(NOON - MINUTE, 0).0, "open", "off until the person turns it on");
    assert!(!f.at(NOON - MINUTE, |ctx| hides_all(ctx.db, ctx.now, seen)));

    f.first();
    let reply = f.reply("Infra", MERGE, NOON);
    let (state, reason) = f.shown(NOON, 0);
    assert_eq!(state, "with_main_bot");
    assert!(reason.starts_with("Jarvis is deciding (until "), "{reason}");
    assert_eq!(clock(NOON + 7 * MINUTE, chrono_tz::UTC), "08:07");
    assert_eq!(f.states(), ["open", "open"], "its bot still waits for it");
    assert!(f.at(NOON, |ctx| hides_all(ctx.db, ctx.now, reply)), "the reply notifies nobody");
    assert_eq!(f.online(NOON), 1);
    assert_eq!(f.online(NOON + 1), 0);
    let row: (Option<String>, String, i64, String, String, i64) = f.history.db().unwrap().query_row(
        "SELECT fallback_reason,route,gate_until_ms,class,matched,rules_version FROM bot_card_fallbacks WHERE bot='infra-id'", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
    ).unwrap();
    assert_eq!(row, (None, "jarvis_first".into(), NOON + 7 * MINUTE, "routine".into(), "merge* (card)".into(), RULES_VERSION));

    let ask = f.delivered(NOON + 2);
    assert!(f.close(NOON + MINUTE, ask, Closing::Reply("Merge it")).is_ok());
    assert_eq!(f.shown(NOON + MINUTE, 0), ("withdrawn".into(), "Resolved by Jarvis (asked first): Merge it".into()));
    assert_eq!(f.one::<String>("SELECT gate_ended FROM bot_card_fallbacks WHERE bot='infra-id'"), "answered");
    assert!(f.one::<String>("SELECT text FROM bot_history WHERE bot='infra-id' AND code='card_fallback'").starts_with("Jarvis decided card #2 for you"));
    assert!(f.notified("infra-id").is_empty(), "the person was never asked");
    let db = f.history.db().unwrap();
    let decided = decisions(&db, NOON + MINUTE).unwrap();
    assert_eq!((decided.len(), &decided[0]["choice"], &decided[0]["route"]), (1, &json!("Merge it"), &json!("jarvis_first")));
    assert!(decisions(&db, NOON + 8 * 24 * HOUR).unwrap().is_empty());
}

#[test]
fn the_gate_always_ends() {
    let end = NOON + 7 * MINUTE;
    for stuck in ["silent", "asleep", "without room"] {
        let f = Fixture::new();
        f.first();
        if stuck == "without room" {
            for (index, what) in ["parser", "layout", "cache"].iter().enumerate() {
                let at = NOON - 3 * MINUTE + index as i64;
                f.reply("Shop", &format!("```choices\nMerge the {what} branch?\n- Merge it\n- Wait\n```"), at);
                assert_eq!(f.online(at), 1);
                f.delivered(at);
            }
        }
        f.reply("Infra", MERGE, NOON);
        assert_eq!(f.shown(NOON, 0).0, "with_main_bot", "{stuck}");
        if stuck == "asleep" {
            f.sql("UPDATE bots SET sleeping=1 WHERE id='jarvis-id'");
        }
        assert_eq!(f.online(NOON), usize::from(stuck == "silent"), "{stuck}");
        f.online(end - 1);
        assert_eq!(f.shown(end - 1, 0).0, "with_main_bot", "{stuck}");
        assert!(f.notified("infra-id").is_empty(), "{stuck}");
        assert_eq!(f.shown(end, 0).0, "open", "{stuck}: also before the tick that ends it");
        f.online(end);
        f.online(end + MINUTE);
        assert_eq!(f.shown(end + MINUTE, 0).0, "open", "{stuck}");
        let told = f.notified("infra-id");
        assert!(told.len() == 1 && told[0].contains("needs your decision"), "{stuck}: {told:?}");
        assert_eq!(f.one::<String>("SELECT gate_ended FROM bot_card_fallbacks WHERE bot='infra-id'"), "expired");
    }
    // Nobody would decide it now, so the person sees it from the start.
    for off in [
        "UPDATE bots SET sleeping=1 WHERE id='jarvis-id'",
        "UPDATE bots SET takes_messages=0 WHERE id='jarvis-id'",
        "UPDATE bots SET may_message=0 WHERE id='infra-id'",
    ] {
        let f = Fixture::new();
        f.first();
        f.sql(off);
        f.reply("Infra", MERGE, NOON);
        assert_eq!(f.shown(NOON, 0).0, "open", "{off}");
    }
    // Turned off again: every hidden card shows at the next tick.
    let f = Fixture::new();
    f.first();
    f.reply("Infra", MERGE, NOON);
    Config::default().save(&f.history.db().unwrap()).unwrap();
    f.online(NOON + MINUTE);
    assert_eq!(f.shown(NOON + MINUTE, 0).0, "open");
    assert_eq!(f.notified("infra-id").len(), 1);
}

#[test]
fn an_escalated_card_reaches_the_person_with_a_notification() {
    let f = Fixture::new();
    f.first();
    f.reply("Infra", MERGE, NOON);
    assert_eq!(f.online(NOON), 1);
    let ask = f.delivered(NOON);
    f.close(NOON + MINUTE, ask, Closing::Reply("ESCALATE_PERSON")).unwrap();
    assert_eq!(f.shown(NOON + MINUTE, 0).0, "open");
    assert_eq!(f.one::<String>("SELECT gate_ended FROM bot_card_fallbacks"), "escalated");
    for later in 2..20 {
        assert_eq!(f.online(NOON + later * MINUTE), 0);
    }
    assert_eq!(f.asks().len(), 1, "the main bot is not asked again");
    let told = f.notified("infra-id");
    assert!(told.len() == 1 && told[0].starts_with("Jarvis left card #1 to you"), "{told:?}");
    // A card the person saw from the start needs no second alert.
    let f = Fixture::new();
    f.reply("Infra", MERGE, NOON);
    f.offline(NOON + MINUTE);
    let ask = f.delivered(NOON + MINUTE);
    f.close(NOON + 2 * MINUTE, ask, Closing::Reply("ESCALATE_PERSON")).unwrap();
    assert!(f.notified("infra-id").is_empty());
}

#[test]
fn the_person_wins_during_the_gate() {
    let f = Fixture::new();
    f.first();
    let reply = f.reply("Infra", MERGE, NOON);
    f.online(NOON);
    let ask = f.delivered(NOON);
    assert!(
        card_life::answer_choice(&f.history.db().unwrap(), NOON + MINUTE, "infra-id", Some(reply), Some(0), None, "Wait for the review")
            .unwrap()
    );
    assert!(f.close(NOON + 2 * MINUTE, ask, Closing::Reply("Merge it")).is_err(), "too late");
    assert_eq!(f.states(), ["answered"]);
    assert_eq!(f.one::<String>("SELECT gate_ended FROM bot_card_fallbacks"), "person");
    f.online(NOON + 8 * MINUTE);
    assert!(f.notified("infra-id").is_empty());
}

#[test]
fn a_hard_brake_is_never_gated() {
    for (_, question, options) in BRAKED {
        let f = Fixture::new();
        f.first();
        let reply = f.reply("Infra", &format!("```choices\n{question}\n{options}\n```"), NOON);
        assert_eq!(f.shown(NOON, 0), ("open".into(), "Open".into()), "{question}");
        assert!(!f.at(NOON, |ctx| hides_all(ctx.db, ctx.now, reply)), "{question}");
        assert_eq!(f.online(NOON), 0, "{question}");
        assert!(f.asks().is_empty(), "{question}");
    }
}

#[test]
fn the_ask_carries_the_reply_and_the_ruling() {
    let f = Fixture::new();
    f.first();
    people().save(&f.history.db().unwrap()).unwrap();
    f.reply("Infra", &format!("FIRST WORDS {} The invoice parser is ready.\n\n{MERGE}\n\nAfter the card.", "x".repeat(REPLY_CHARS)), NOON);
    assert_eq!(f.online(NOON), 1);
    let text: String = f.one("SELECT text FROM bot_messages WHERE via='card_fallback'");
    for part in [
        "Reason: jarvis_first", "Class: routine.", "Hard-brake words in its reply: invoic*.", "The invoice parser is ready.\n>>>",
        "ruling #79794", "messages only to Halina, Bruno or Cezary Testowy", ESCALATE,
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("FIRST WORDS"), "only the end of a long reply: {text}");
    assert_eq!(above("A\n```choices\nX?\n- 1\n- 2\n```\nB\n```choices\nY?\n- 1\n- 2\n```", 1), "A\n```choices\nX?\n- 1\n- 2\n```\nB\n");
}

#[test]
fn a_team_send_names_the_chat_the_message_goes_to() {
    let card = "```choices\nWysłać Halinie powyższą wiadomość na WhatsApp?\n- Wysłać\n- Poczekać\n```";
    let f = Fixture::new();
    f.first();
    people().save(&f.history.db().unwrap()).unwrap();
    f.reply("Infra", &format!("Halina, raport jest gotowy.\n\n{card}"), NOON);
    assert_eq!(f.online(NOON), 1);
    assert!(f.one::<String>("SELECT text FROM bot_messages WHERE via='card_fallback'").contains("Class: team send to Halina."));
    let ask = f.delivered(NOON);
    assert!(f.close(NOON + MINUTE, ask, Closing::Reply("Wysłać też klientowi")).unwrap_err().contains(OUTBOUND));
    assert!(f.close(NOON + MINUTE, ask, Closing::Reply("Wysłać")).is_ok());
    let told = f.told("infra-id");
    assert!(told[0].contains("#79794") && told[0].contains("to Halina, chat id test-chat-1@lid, once."), "{}", told[0]);
    assert!(!told[0].contains("none for a hard brake"), "{}", told[0]);
}

#[test]
fn asking_again_keeps_the_gate_and_does_not_restart_it() {
    let f = Fixture::new();
    f.first();
    f.reply("Infra", MERGE, NOON);
    assert_eq!(f.online(NOON), 1);
    f.delivered(NOON);
    f.reply("Infra", MERGE, NOON + 3 * MINUTE);
    assert_eq!(f.states(), ["replaced", "open"]);
    assert_eq!(f.shown(NOON + 3 * MINUTE, 0).0, "with_main_bot");
    assert_eq!(f.one::<i64>("SELECT gate_until_ms FROM bot_card_fallbacks WHERE card=2"), NOON + 7 * MINUTE);
    assert_eq!(f.one::<String>("SELECT route FROM bot_card_fallbacks WHERE card=2"), "jarvis_first");
    assert_eq!(f.online(NOON + 4 * MINUTE), 0, "the ask is about the newer card now");
    f.online(NOON + 7 * MINUTE);
    assert_eq!(f.notified("infra-id").len(), 1);
    // The person has seen the question: asking it once more does not hide it from them.
    f.reply("Infra", MERGE, NOON + 20 * MINUTE);
    assert_eq!(f.shown(NOON + 20 * MINUTE, 0).0, "open");
}

#[test]
fn a_polish_plan_implementation_card_goes_to_the_main_bot() {
    let question = "Czy wdrażamy plan dla Todo (#todo-7998) z rekomendowanymi zasadami (badge liczy tylko otwarte/wymagające Ciebie, krótkie pytania bez helpera zamykają się same po 10 min z Undo, limit 5 otwartych pytań na bota)?";
    let recommended = "Tak — ruszaj z Fazą 1 od razu (Mac/iOS Waiting + czyste tytuły + filtr review), potem Faza 2 i 3";
    let options = format!(
        "{recommended}\n\
         Tylko Faza 1 na razie (naprawa wyświetlania Waiting + czyste tytuły), bez auto-zamykania\n\
         Najpierw chcę przejrzeć Page #188 i zmienić założenia"
    );
    let marked = options.replacen(recommended, &format!("{recommended} (Recommended)"), 1);

    for opts in [options.as_str(), marked.as_str()] {
        let verdict = judge(question, opts, "", &Team::default());
        assert_eq!(
            verdict,
            Verdict { class: Class::Routine, matched: Some("review* (card)".into()), team: None },
            "{opts}"
        );
    }
    // Imperfective "wdrażamy" matches DEPLOY ("wdraz*") even without "review", "helper", "todo", or "naprawa".
    let bare = judge(
        "Czy wdrażamy plan dla aplikacji z limitem 5 pozycji i nowymi zasadami?",
        "Tak — ruszaj z Fazą 1\nNajpierw chcę przejrzeć Page #188 i zmienić założenia",
        "",
        &Team::default(),
    );
    assert_eq!(bare, Verdict { class: Class::Routine, matched: Some("wdraz* (card)".into()), team: None });

    // End-to-end with card_jarvis_first=true: gated from the person, asked to Jarvis, and resolved cleanly.
    let f = Fixture::new();
    f.first();
    let lines: Vec<String> = options.lines().map(|option| format!("- {option}")).collect();
    f.reply(
        "Infra",
        &format!("```choices\n{question}\n{}\nrecommended: {recommended}\n```", lines.join("\n")),
        NOON,
    );
    assert_eq!(f.shown(NOON, 0).0, "with_main_bot");
    assert_eq!(f.online(NOON), 1);
    let row: (bool, bool, Option<String>, String) = f
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT eligible,hard_brake_blocked,blocked_by,route FROM bot_card_fallbacks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(row, (true, false, None, "jarvis_first".into()));

    let ask = f.delivered(NOON);
    assert!(f.close(NOON + MINUTE, ask, Closing::Reply(recommended)).is_ok());
    assert_eq!(f.states(), ["withdrawn"]);
    assert!(f.told("infra-id")[0].contains(recommended));
}

// ---- review-64.

#[test]
fn an_act_beside_work_is_still_a_hard_brake() {
    for (why, question) in [
        (OUTBOUND, "Deploy the fix and reply to the partner?"),
        (OUTBOUND, "Fix the bug and respond?"),
        (OUTBOUND, "Sprawdzić błąd i odpowiedzieć partnerowi?"),
        (OUTBOUND, "Napraw błąd i odpowiedz?"),
        // The object first.
        (SPEND, "Fakturę zatwierdzić po wdrożeniu?"),
        (SPEND, "Przelew wykonać po wdrożeniu?"),
        (SPEND, "Fakturę sprawdzić i zatwierdzić?"),
        (ACCESS, "Dostęp nadać po wdrożeniu?"),
        // The noun is the act.
        (SPEND, "Merge and transfer the domain?"),
        (ACCESS, "Deploy and access the admin panel?"),
    ] {
        assert_eq!(classify(question, "Tak\nNie", ""), Class::Person(why), "{question}");
    }
    for question in [
        "Wdrożyć poprawkę faktur i wykonać testy?",
        "Deploy the invoice parser fix to staging?",
        "Deploy the transfer report?",
        "Fix the access log?",
        "Sprawdzić plik i przygotować odpowiedź?",
    ] {
        assert_eq!(classify(question, "Tak\nNie", ""), Class::Routine, "{question}");
    }
}

#[test]
fn ssh_excuses_only_the_sign_in_beside_it() {
    for question in ["Deploy the fix and log in over SSH?", "Zalogować się po SSH i podmienić pliki?"] {
        assert_eq!(classify(question, "Yes\nNo", ""), Class::Routine, "{question}");
    }
    for question in [
        "Log in to the admin panel or skip SSH?",
        "Deploy it, then log in to the admin panel or skip SSH?",
        "Fix it and log in or skip SSH?",
        "SSH to the server and fix it, then log in to the panel?",
    ] {
        assert_eq!(classify(question, "Yes\nNo", ""), Class::Person(ACCESS), "{question}");
    }
    assert_eq!(classify("Deploy the fix?", "Log in to the panel\nUse SSH", ""), Class::Person(ACCESS), "another option");
}

#[test]
fn naming_sendgrid_sends_nothing() {
    for question in ["Deploy the SendGrid fix?", "Fix the sendgrid module?"] {
        assert_eq!(classify(question, "Yes\nNo", ""), Class::Routine, "{question}");
    }
    assert_eq!(classify("Deploy the fix and send it with SendGrid?", "Yes\nNo", ""), Class::Person(OUTBOUND));
}

#[test]
fn a_recipient_before_the_send_verb_counts_too() {
    let team = people();
    for question in [
        "Kowalskiemu wysłać to samo co Halinie?",
        "Do Kowalskiego wysłać wiadomość od Haliny?",
        "Czy Nowakowi wysłać raport od Haliny?",
        "Basi wysłać to samo co Halinie?",
        "Basi i Halinie wysłać wiadomość?",
        "Basi, Halinie wysłać wiadomość?",
    ] {
        assert_eq!(judge(question, "Tak\nNie", "", &team).class, Class::Person(OUTBOUND), "{question}");
    }
    for question in [
        "Halinie wysłać wiadomość na WhatsApp?",
        "Do Haliny wysłać raport?",
        "Raport wysłać Halinie?",
        "Czy mam wysłać Halinie wiadomość?",
        "Should I send Halina the note?",
        "Wdrożyć poprawkę InPost i wysłać Halinie wiadomość?",
        "Deploy the InPost fix, then send Halina a note?",
    ] {
        let verdict = judge(question, "Tak\nNie", "", &team);
        assert_eq!((verdict.class, verdict.team.as_deref()), (Class::Routine, Some("halina")), "{question}");
    }
}

#[test]
fn a_member_who_left_the_team_is_not_written_to() {
    let mut others = people();
    others.members.retain(|member| member.key != "halina");
    // The same name under another key is somebody else.
    let mut renamed = people();
    renamed.members[0].key = "halina-2".into();
    for team in [Team::default(), others, renamed] {
        let f = Fixture::new();
        f.first();
        people().save(&f.history.db().unwrap()).unwrap();
        f.reply("Infra", "```choices\nWysłać Halinie powyższą wiadomość na WhatsApp?\n- Wysłać\n- Poczekać\n```", NOON);
        assert_eq!(f.online(NOON), 1);
        let ask = f.delivered(NOON);
        team.save(&f.history.db().unwrap()).unwrap();
        assert!(f.close(NOON + MINUTE, ask, Closing::Reply("Wysłać")).unwrap().contains("stays open for the person"));
        assert_eq!(f.states(), ["open"]);
        assert_eq!(f.shown(NOON + MINUTE, 0).0, "open");
        assert!(f.told("infra-id").is_empty(), "its bot hears of no approval");
        assert_eq!(f.one::<Option<i64>>("SELECT resolved_by_jarvis_ms FROM bot_card_fallbacks"), None);
        assert_eq!(f.one::<String>("SELECT gate_ended FROM bot_card_fallbacks"), "escalated");
        assert_eq!(f.notified("infra-id").len(), 1);
    }
}

#[test]
fn a_team_chat_is_one_persons() {
    let wanted = |platform: &str, account: &str, chat: &str| {
        Team::wanted(&json!({"members":[{"key":"anna","name":"Anna",
            "chats":[{"platform":platform,"account_id":account,"chat_id":chat}]}],"groups":[]}))
    };
    for (platform, chat) in [
        ("whatsapp", "test-1@g.us"), ("whatsapp", "test-1@G.US"), ("whatsapp", "test-1@newsletter"),
        ("whatsapp", "status@broadcast"), ("telegram", "-100123"), ("telegram", "-5"), ("wechat", "test-1@chatroom"),
        ("wechat", "@@test-1"),
    ] {
        assert!(wanted(platform, "test-account", chat).unwrap_err().contains("is a group"), "{platform} {chat}");
    }
    for (account, chat) in [("test-account", "test\u{7}1"), ("test\u{0}account", "test-1"), ("test-account", "test 1")] {
        assert!(wanted("whatsapp", account, chat).unwrap_err().contains("needs a platform"), "{account:?} {chat:?}");
    }
    for (platform, chat) in [("whatsapp", "test-1@lid"), ("telegram", "100123"), ("wechat", "@test-1"), ("messenger", "test-1")] {
        assert!(wanted(platform, "test-account", chat).is_ok(), "{platform} {chat}");
    }
}

#[test]
fn a_gate_the_person_ended_is_recorded_as_theirs() {
    let f = Fixture::new();
    f.first();
    f.reply("Infra", MERGE, NOON);
    f.person("Infra", "Wait, I want to read it first.");
    // The time is up before any look at the card closed it.
    f.at(NOON + 7 * MINUTE, |ctx| end_gates(ctx, &Config::load(ctx.db)?));
    assert_eq!(f.one::<String>("SELECT gate_ended FROM bot_card_fallbacks"), "person");
    assert!(f.notified("infra-id").is_empty());
}

#[test]
fn a_card_with_its_own_default_is_not_hidden() {
    let f = Fixture::new();
    let reply = f.reply("Infra", MERGE, NOON);
    f.sql(&format!(
        "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
         VALUES ('infra-id','k',{reply},0,'Q','Merge it',2,{NOON},{},'waiting',{NOON})",
        NOON + 2 * MINUTE
    ));
    f.first();
    for (state, until) in [("waiting", None), ("queued", None), ("disabled", Some(NOON + 7 * MINUTE))] {
        f.sql(&format!("DELETE FROM bot_card_fallbacks; UPDATE bot_card_defaults SET state='{state}'"));
        f.at(NOON + 1, |ctx| classify_new(ctx));
        assert_eq!(f.one::<Option<i64>>("SELECT gate_until_ms FROM bot_card_fallbacks"), until, "{state}");
        assert_eq!(f.shown(NOON + 1, 0).0, if until.is_some() { "with_main_bot" } else { "open" }, "{state}");
    }
}
