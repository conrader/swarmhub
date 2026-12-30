use super::*;
use crate::bots::{Settings, desk, testing};
use crate::history::History;
use serde_json::json;

const NOON: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
const FIX: &str = "Poprawka jest gotowa, testy zielone.\n\nCzy mam wdrożyć poprawkę?";
const PAY: &str = "Faktura jest sprawdzona. Czy przelać 5000 zł na konto dostawcy?";

#[test]
fn questions_in_polish_and_english_are_found() {
    for (reply, question) in [
        ("Czy mam wdrożyć poprawkę?", "Czy mam wdrożyć poprawkę?"),
        ("Should I run the migration now?", "Should I run the migration now?"),
        ("Daj znać, którą opcję wybierasz.", "Daj znać, którą opcję wybierasz."),
        ("Gotowe.\n\nChcesz, żebym zrobił merge?", "Chcesz, żebym zrobił merge?"),
        ("Testy przeszły.\nWould you like me to open the PR?", "Would you like me to open the PR?"),
        ("Do you want me to rebase the branch first? (yes/no)", "Do you want me to rebase the branch first?"),
        ("Two ways lead there. Let me know which branch to use.", "Let me know which branch to use."),
        ("Let me know if you want me to merge the PR.", "Let me know if you want me to merge the PR."),
        ("Potwierdź proszę, że mogę zrobić merge.", "Potwierdź proszę, że mogę zrobić merge."),
        ("Wszystko gotowe. **Mam teraz zrobić merge?**", "Mam teraz zrobić merge?"),
        ("Czy mam np. zrobić merge?", "Czy mam np. zrobić merge?"),
        ("Kontynuować?", "Kontynuować?"),
        // Options after it, and a closing word, do not hide it.
        ("Poprawka gotowa. Którą opcję wolisz?\n- A: teraz\n- B: jutro", "Którą opcję wolisz?"),
        ("Which port should the test server use? Let me know.", "Which port should the test server use?"),
        // Any question counts as the last word of a reply.
        ("Serwer nie odpowiada. Jaki jest jego adres?", "Jaki jest jego adres?"),
        // What is masked beside it stays in its words.
        ("Czy otworzyć https://example.test/pr?id=7?", "Czy otworzyć https://example.test/pr?id=7?"),
        ("Czy mam uruchomić `make test`?", "Czy mam uruchomić `make test`?"),
        ("Zrobione.\nVerified: testy zielone.\n\nCzy mam teraz scalić gałąź?", "Czy mam teraz scalić gałąź?"),
        ("Wdrożyć?\n\n```sh\nmake deploy\n```", "Wdrożyć?"),
    ] {
        assert_eq!(detect(reply), [question], "{reply}");
    }
    assert_eq!(
        detect("Mam dwa pytania:\n1. Czy mam scalić gałąź?\n2. Jaki numer wersji?"),
        ["Czy mam scalić gałąź?", "Jaki numer wersji?"]
    );
}

#[test]
fn reports_links_code_and_quotations_are_no_questions() {
    let long = format!("Should I merge? {}", "Then the report goes on. ".repeat(40));
    for reply in [
        "Zobacz https://example.test/search?q=czy+mam&a=b",
        "Adres: example.test/x?a=b",
        "Naprawione.\n```sh\ncurl 'x?y'\nshould i retry?\n```\nGotowe.",
        "Użyj `should i?` w grepie.",
        "Cut off here:\n```\nshould i go on?",
        "Napisałeś: \"Czy mam wdrożyć poprawkę?\" Wdrożona.",
        "Napisałeś: „Czy mam wdrożyć poprawkę?” Wdrożona.",
        "> Should I run the migration now?\n\nYes, it ran at 12:00.",
        "Pytałeś, czy mam wdrożyć? Wdrożyłem wczoraj.",
        "Klient pyta, czy mam wysłać ofertę. Odpisałem mu wczoraj.",
        "Wdrożone.\nVerified: healthz zielony, wersja 0.8.275.",
        "Wdrożone.\n**Verified:** czy wszystko działa? tak.",
        "Still waiting: Merge the branch?",
        "NOTHING TO REPORT",
        "Naprawiłem błąd. Dlaczego padało? Brak tokena w konfiguracji. Teraz działa.",
        "Czy mam coś poprawić? Nie, wszystko działa.",
        "Co się zmieniło?\n- naprawiony parser\n- nowe testy",
        "## Czy mam wdrożyć?\nWdrożone wczoraj.",
        "Wszystko działa. Coś jeszcze?",
        "All done. Let me know if you have any questions.",
        "Daj znać, gdyby coś nie działało.",
        "Nic nie czeka na Twoją decyzję.",
        "",
        long.as_str(),
    ] {
        assert!(detect(reply).is_empty(), "{reply:?}: {:?}", detect(reply));
    }
}

#[test]
fn a_fence_that_ends_on_its_own_line_hides_nothing_after_it() {
    for reply in [
        "~~~foo~~~\nCzy mam scalić gałąź?",
        "```foo```\nCzy mam scalić gałąź?",
        "~~~~ foo ~~~~\n\nGotowe. Czy mam scalić gałąź?",
    ] {
        assert_eq!(detect(reply), ["Czy mam scalić gałąź?"], "{reply}");
    }
    // The other mark on the line closes nothing: this block is open until its own.
    for reply in ["~~~sh `x`\nshould i retry?\n~~~\nGotowe.", "```sh ~~~\nshould i retry?\n```\nGotowe."] {
        assert!(detect(reply).is_empty(), "{reply}");
    }
}

#[test]
fn a_reply_with_a_card_is_the_cards() {
    assert!(posts_card("Czy scalić?\n\n```choices\nScalić?\n- Tak\n- Nie\n```"));
    assert!(posts_card("```draft\n{\"to\":\"ann\"}\n```\nCzy mam wysłać?"));
    assert!(posts_card("~~~~ email_draft\nx\n~~~~"));
    assert!(!posts_card("```sh\nchoices\n```\nCzy scalić?"));
    assert!(!posts_card("The `choices` card is gone. Czy scalić?"));
}

#[test]
fn hard_brakes_and_matters_of_taste_are_the_persons() {
    let who = |question: &str| classify(question, question);
    for question in [
        "Czy mam wdrożyć poprawkę?",
        "Should I run the migration now?",
        "Should I deploy to production?",
        "Napisz, czy mam scalić PR.",
        "Reply with yes to merge the PR.",
        "Czekam na Twoją odpowiedź w sprawie testów.",
    ] {
        assert_eq!(who(question), Class::MainBot { named: true }, "{question}");
    }
    assert_eq!(who("Daj znać, którą opcję wybierasz."), Class::MainBot { named: false });
    for (question, why) in [
        ("Czy przelać 5000 zł na konto dostawcy?", "customer_billing_or_charge"),
        ("Czy przelać resztę?", "customer_billing_or_charge"),
        ("Should I deploy and charge the card?", "customer_billing_or_charge"),
        ("Czy mam wysłać ofertę do klienta?", "external_outbound_send"),
        ("Czy odpisać Annie?", "external_outbound_send"),
        ("Should I reply to Anna?", "external_outbound_send"),
        ("Should I rotate the production API key?", "prod_secret_mutation"),
        ("Should I drop the old table in the migration?", "irreversible_unique_data_loss"),
        ("Czy podpisać umowę?", "legal_tax_or_hr"),
        ("Który kolor logo wybierasz?", PREFERENCE),
        ("Potwierdź ann@example.test", AMBIGUOUS),
    ] {
        assert_eq!(who(question), Class::Person(why), "{question}");
    }
    // A question that does not say what it is about is read with the reply before it.
    assert_eq!(classify("Kontynuować?", "Testy zielone."), Class::MainBot { named: false });
    assert_eq!(classify("Kontynuować?", "Faktura czeka na płatność."), Class::Person("customer_billing_or_charge"));
    assert_eq!(classify("Czy mam scalić PR?", "hard_brake: true"), Class::Person(FLAGGED));
}

/// Sentences with a verb of `ACTS`, and the hard brake each is.
const ACTING: &[(&str, &str)] = &[
    ("Przelej resztę.", "customer_billing_or_charge"),
    ("Trzeba przelać resztę.", "customer_billing_or_charge"),
    ("Wypłać resztę.", "customer_billing_or_charge"),
    ("Odnów domenę.", "customer_billing_or_charge"),
    ("Przedłuż hosting.", "customer_billing_or_charge"),
    ("Renew the domain.", "customer_billing_or_charge"),
    ("Withdraw the rest.", "customer_billing_or_charge"),
    ("Odpisz Annie.", "external_outbound_send"),
    ("Trzeba odpisać Annie.", "external_outbound_send"),
    ("Napisz do Anny.", "external_outbound_send"),
    ("Trzeba napisać do Anny.", "external_outbound_send"),
    ("Zadzwoń do Anny.", "external_outbound_send"),
    ("Write to Anna.", "external_outbound_send"),
    ("Call them.", "external_outbound_send"),
];

#[test]
fn a_verb_of_a_hard_brake_is_the_persons_in_the_question_and_in_the_reply() {
    for (said, why) in ACTING {
        assert_eq!(classify(said, ""), Class::Person(why), "{said}");
        assert_eq!(classify("Kontynuować?", &format!("Testy zielone. {said}")), Class::Person(why), "{said}");
    }
    assert_eq!(classify("Czy wdrożyć poprawkę i odpisać Annie?", ""), Class::Person("external_outbound_send"));
}

#[test]
fn the_main_bot_reads_the_end_of_a_long_reply() {
    assert_eq!(context("krótko"), "krótko");
    let long = format!("{}Czy mam wdrożyć?", "ż".repeat(4_000));
    let read = context(&long);
    assert_eq!(read.chars().count(), CONTEXT_CHARS + 1);
    assert!(read.starts_with('…') && read.ends_with("Czy mam wdrożyć?"));
}

struct Fixture {
    scratch: tempfile::TempDir,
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
        Fixture { scratch, history, set: Settings::default(), keys }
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

    fn texts(&self, query: &str) -> Vec<String> {
        let db = self.history.db().unwrap();
        let mut statement = db.prepare(query).unwrap();
        statement.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    }

    fn key(&self, name: &str) -> &str {
        &self.keys.iter().find(|(bot, _, _)| *bot == name).unwrap().2
    }

    /// The bot's reply, ended at `at`, as the reply reader hands it on: its journal row, and what became of its question.
    fn reply(&self, name: &str, text: &str, at: i64) -> (i64, Option<&'static str>) {
        let key = self.key(name);
        crate::history::publish_reply(self.history.file(), key, "Agent", text, None).unwrap();
        let id: i64 = self.one("SELECT max(id) FROM journal");
        self.sql(&format!("UPDATE journal SET at_ms={at} WHERE id={id}"));
        (id, self.read(name, id, text, at))
    }

    /// The reply reader looks at a reply.
    fn read(&self, name: &str, id: i64, text: &str, at: i64) -> Option<&'static str> {
        let (key, bot) = (self.key(name), testing::bot(&self.history, name));
        self.at(at, |ctx| {
            rules::on_reply(ctx, &bot, key, id, text)?;
            record(ctx, &bot, key, id, text)
        })
    }

    fn start(&self, name: &str, text: &str) -> i64 {
        let (_, address, key) = self.keys.iter().find(|(bot, _, _)| *bot == name).unwrap();
        let terminal: crate::core::Terminal = serde_json::from_value(json!({
            "address":address,"name":testing::bot(&self.history, name).agent_name,"state":"live","status":null,
            "template":"fixture","created_ms":42,"exit_code":null,"reason":null,"first_message":null,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }))
        .unwrap();
        let (task, _) = self.history.start_task("core", &terminal, text, None, false, &[]).unwrap();
        self.history.finish(task, crate::history::State::Sent, None, None).unwrap();
        task
    }

    /// The person writes to the bot.
    fn person(&self, name: &str, text: &str) {
        let task = self.start(name, text);
        self.sql(&format!("UPDATE journal SET task_origin='user' WHERE id={task}"));
    }

    /// The newest row that waits for the bot is typed into its agent.
    fn typed(&self, name: &str, now: i64) {
        let id = testing::id_of(name);
        let outbox: i64 =
            self.one(&format!("SELECT max(id) FROM bot_outbox WHERE bot='{id}' AND state='pending'"));
        let text: String = self.one(&format!("SELECT text FROM bot_outbox WHERE id={outbox}"));
        let task = self.start(name, &text);
        self.sql(&format!("UPDATE bot_outbox SET task={task} WHERE id={outbox}"));
        self.at(now, |ctx| rules::typed(ctx, outbox));
    }

    fn run(&self, now: i64) -> usize {
        self.at(now, run)
    }

    fn close(&self, now: i64, ask: i64, closing: Closing<'_>) -> Result<String, String> {
        let jarvis = testing::bot(&self.history, "Jarvis");
        self.at(now, |ctx| rules::close(ctx, &jarvis, ask, closing, "command"))
    }

    /// The asks to the main bot, oldest first.
    fn asks(&self) -> Vec<String> {
        self.texts("SELECT text FROM bot_messages WHERE via='text_question' AND receiver='jarvis-id' ORDER BY id")
    }

    /// The newest ask is put to the main bot, reaches it, and is answered.
    fn answered(&self, now: i64, answer: &str) {
        assert_eq!(self.run(now), 1);
        self.typed("Jarvis", now);
        let ask: i64 = self.one("SELECT max(id) FROM bot_messages WHERE kind='ask'");
        self.close(now, ask, Closing::Reply(answer)).unwrap();
    }

    fn row(&self, reply: i64) -> (String, String) {
        self.history
            .db()
            .unwrap()
            .query_row(
                "SELECT state,coalesce(why,'') FROM bot_text_questions WHERE reply=?1",
                [reply],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    /// The lines for the person in a bot's history: text, unread, notify.
    fn lines(&self, name: &str) -> Vec<(String, bool, bool)> {
        let db = self.history.db().unwrap();
        let mut statement = db
            .prepare("SELECT text,unread,notify FROM bot_history WHERE bot=?1 AND code='text_question' ORDER BY id")
            .unwrap();
        statement
            .query_map([testing::id_of(name)], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

fn state(state: &str, why: &str) -> (String, String) {
    (state.to_owned(), why.to_owned())
}

#[test]
fn a_routine_question_goes_to_the_main_bot_and_its_answer_comes_back() {
    let f = Fixture::new();
    let (reply, noted) = f.reply("Infra", FIX, NOON);
    assert_eq!(noted, Some("waiting"));
    assert_eq!(f.run(NOON), 1);
    let asks = f.asks();
    assert!(asks[0].contains("\"Infra\"") && asks[0].contains("Czy mam wdrożyć poprawkę?"), "{asks:?}");
    assert!(asks[0].contains("testy zielone") && asks[0].contains(ESCALATE), "{asks:?}");
    assert!(f.lines("Infra").is_empty(), "the person is not interrupted");

    f.typed("Jarvis", NOON);
    let ask: i64 = f.one("SELECT ask FROM bot_text_questions");
    f.close(NOON + MINUTE, ask, Closing::Reply("Tak, wdróż teraz.")).unwrap();
    assert_eq!(f.row(reply), state("answered", ""));
    let told: String = f.one("SELECT text FROM bot_outbox WHERE bot='infra-id' AND cause='outcome'");
    assert!(told.starts_with("[Answer from the main bot Jarvis") && told.contains("Tak, wdróż teraz."), "{told}");
    assert!(!card_life::typed(&told), "the answer is not the person writing");
    let lines = f.lines("Infra");
    assert_eq!((lines.len(), lines[0].1, lines[0].2), (1, true, false), "{lines:?}");
    assert!(f.close(NOON + MINUTE, ask, Closing::Reply("Nie.")).is_err(), "one answer");
}

#[test]
fn a_reply_is_never_passed_on_twice() {
    let f = Fixture::new();
    let (reply, _) = f.reply("Infra", FIX, NOON);
    assert_eq!(f.read("Infra", reply, FIX, NOON), None);
    assert_eq!(f.run(NOON), 1);
    assert_eq!(f.read("Infra", reply, FIX, NOON), None);
    f.typed("Jarvis", NOON);
    let ask: i64 = f.one("SELECT ask FROM bot_text_questions");
    f.close(NOON, ask, Closing::Reply("Tak.")).unwrap();
    assert_eq!(f.read("Infra", reply, FIX, NOON + MINUTE), None);
    assert_eq!(f.run(NOON + MINUTE), 0);
    assert_eq!((f.asks().len(), f.one::<i64>("SELECT count(*) FROM bot_text_questions")), (1, 1));
}

#[test]
fn the_same_question_waits_once() {
    let f = Fixture::new();
    f.reply("Infra", FIX, NOON);
    let (second, noted) = f.reply("Infra", "Dalej czekam. Czy mam wdrożyć poprawkę?", NOON + MINUTE);
    assert_eq!((noted, f.row(second)), (Some("repeat"), state("repeat", "with_main_bot")));
    f.reply("Shop", PAY, NOON);
    let (again, _) = f.reply("Shop", "Przypominam. Czy przelać 5000 zł na konto dostawcy?", NOON + MINUTE);
    assert_eq!(f.row(again), state("repeat", "with_person"));
    assert_eq!((f.run(NOON + MINUTE), f.lines("Shop").len()), (1, 1));
}

#[test]
fn cards_and_drafts_are_left_to_their_own_rules() {
    let f = Fixture::new();
    let card = "Czy scalić gałąź?\n\n```choices\nScalić gałąź?\n- Scal\n- Czekaj\n```\n\nCzy mam scalić?";
    assert_eq!(f.reply("Infra", card, NOON).1, None);
    assert_eq!(f.reply("Infra", "Czy mam wysłać?\n```draft\n{\"channel\":\"email\"}\n```", NOON).1, None);
    // A pending email draft of the same turn, which the server posts as a reply of its own.
    let key = f.key("Shop");
    f.sql(&format!(
        "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
             SELECT launch_key,core_id,address,created_ms,agent,'reply','received','An email draft was suggested.','Email draft',{NOON}
             FROM journal WHERE launch_key='{key}';
         INSERT INTO email_drafts (message,launch,recipients,subject,body,fingerprint,state)
             SELECT max(id),'{key}','ann@example.test','Hi','Hello',X'01','suggested' FROM journal;"
    ));
    assert_eq!(f.reply("Shop", "Szkic gotowy. Czy mam go poprawić?", NOON).1, None);
    f.sql("UPDATE email_drafts SET state='sent'");
    assert_eq!(f.reply("Shop", "Wysłane. Czy mam poprawić szablon?", NOON).1, Some("waiting"));
}

#[test]
fn a_hard_brake_goes_to_the_person_and_never_to_the_main_bot() {
    let f = Fixture::new();
    let (reply, noted) = f.reply("Shop", PAY, NOON);
    assert_eq!((noted, f.row(reply)), (Some("person"), state("person", "customer_billing_or_charge")));
    assert_eq!((f.run(NOON), f.run(NOON + MINUTE)), (0, 0));
    assert!(f.asks().is_empty());
    let lines = f.lines("Shop");
    assert_eq!((lines.len(), lines[0].1, lines[0].2), (1, true, true), "told once, with a notification: {lines:?}");
    assert!(lines[0].0.contains("it is about money") && lines[0].0.contains("5000 zł"), "{lines:?}");
    // The table itself refuses to pass one on.
    let forced = f.history.db().unwrap().execute("UPDATE bot_text_questions SET state='asked',ask=1,asked_ms=1", []);
    assert!(forced.is_err());
}

#[test]
fn the_main_bot_and_helpers_ask_nobody() {
    let f = Fixture::new();
    assert_eq!(f.reply("Jarvis", FIX, NOON).1, None);
    let (parent, helper) = (f.key("Infra"), f.key("Shop"));
    f.sql(&format!(
        "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
             SELECT id,'{parent}','sub','easy','fixture','default' FROM journal WHERE launch_key='{helper}'"
    ));
    assert_eq!(f.reply("Shop", FIX, NOON).1, None);
    assert_eq!(f.one::<i64>("SELECT count(*) FROM bot_text_questions"), 0);
}

#[test]
fn without_a_main_bot_that_takes_initiative_only_hard_brakes_are_raised() {
    for away in ["takes_initiative=0", "takes_messages=0", "sleeping=1", "removed_ms=1"] {
        let f = Fixture::new();
        f.sql(&format!("UPDATE bots SET {away} WHERE id='jarvis-id'"));
        let (reply, _) = f.reply("Infra", FIX, NOON);
        assert_eq!(f.row(reply), state("skipped", "no_main_bot"), "{away}");
        f.reply("Shop", PAY, NOON);
        assert_eq!((f.run(NOON), f.asks().len()), (0, 0), "{away}");
        assert_eq!((f.lines("Infra").len(), f.lines("Shop").len()), (0, 1), "{away}");
    }
    // It fell asleep in between: the question waits, and then goes to the person.
    let f = Fixture::new();
    let (reply, _) = f.reply("Infra", FIX, NOON);
    f.sql("UPDATE bots SET sleeping=1 WHERE id='jarvis-id'");
    assert_eq!((f.run(NOON), f.row(reply)), (0, state("waiting", "")));
    assert_eq!((f.run(NOON + WAIT_MS), f.row(reply)), (0, state("person", "main_bot_busy")));
    assert_eq!(f.lines("Infra").len(), 1);
}

#[test]
fn a_question_after_the_main_bots_answer_goes_to_the_person() {
    let f = Fixture::new();
    f.reply("Infra", FIX, NOON);
    f.answered(NOON, "Tak, wdróż teraz.");
    f.typed("Infra", NOON + MINUTE);
    let (reply, _) = f.reply("Infra", "Wdrożone. Czy mam też scalić gałąź?", NOON + 2 * MINUTE);
    assert_eq!(f.row(reply), state("person", "after_answer"));
    assert_eq!((f.run(NOON + 2 * MINUTE), f.asks().len()), (0, 1), "no ping-pong");
    let lines = f.lines("Infra");
    assert!(lines[1].0.contains("Jarvis already answered this bot") && lines[1].2, "{lines:?}");
}

#[test]
fn only_so_many_questions_in_a_row_go_to_the_main_bot() {
    let f = Fixture::new();
    for (index, name) in ["one", "two", "three"].into_iter().enumerate() {
        let now = NOON + index as i64 * MINUTE;
        assert_eq!(f.reply("Infra", &format!("Should I merge branch {name}?"), now).1, Some("waiting"));
        f.answered(now, "Yes, merge it.");
    }
    let (fourth, _) = f.reply("Infra", "Should I merge branch four?", NOON + 4 * MINUTE);
    assert_eq!(f.row(fourth), state("person", "in_a_row"));
    assert_eq!(f.run(NOON + 4 * MINUTE), 0);
    // Another bot has its own count, and the person writing starts it anew.
    assert_eq!(f.reply("Shop", "Should I merge branch four?", NOON + 4 * MINUTE).1, Some("waiting"));
    f.person("Infra", "Dzięki, idź dalej.");
    assert_eq!(f.reply("Infra", "Should I merge branch five?", NOON + 5 * MINUTE).1, Some("waiting"));
}

#[test]
fn the_main_bot_gets_one_question_at_a_time() {
    let f = Fixture::new();
    f.reply("Infra", FIX, NOON);
    f.reply("Shop", "Should I merge branch one?", NOON);
    assert_eq!((f.run(NOON), f.run(NOON)), (1, 0), "the first one has not reached it yet");
    f.typed("Jarvis", NOON);
    assert_eq!(f.run(NOON), 1);
}

#[test]
fn what_the_person_writes_ends_the_ask() {
    let f = Fixture::new();
    let (early, _) = f.reply("Shop", "Should I merge branch one?", NOON);
    f.person("Shop", "Tak, scal.");
    assert_eq!((f.run(NOON), f.row(early)), (0, state("closed", "person_wrote")));

    let (reply, _) = f.reply("Infra", FIX, NOON);
    assert_eq!(f.run(NOON), 1);
    let ask: i64 = f.one("SELECT max(ask) FROM bot_text_questions");
    f.person("Infra", "Nie, poczekaj do jutra.");
    let refused = f.close(NOON + MINUTE, ask, Closing::Reply("Tak, wdróż teraz.")).unwrap_err();
    assert!(refused.contains("the person first"), "{refused}");
    assert_eq!(f.row(reply), state("closed", "person_wrote"));
    assert_eq!(f.one::<String>(&format!("SELECT state FROM bot_messages WHERE id={ask}")), "stopped");
    assert_eq!(f.one::<i64>("SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND cause='outcome'"), 0);
}

#[test]
fn what_the_main_bot_gives_back_or_lets_lapse_reaches_the_person() {
    for closing in [Closing::Reply("escalate_person: nie wiem"), Closing::Decline("To decyzja osoby.")] {
        let f = Fixture::new();
        let (reply, _) = f.reply("Infra", FIX, NOON);
        f.run(NOON);
        f.typed("Jarvis", NOON);
        let ask: i64 = f.one("SELECT ask FROM bot_text_questions");
        f.close(NOON + MINUTE, ask, closing).unwrap();
        assert_eq!((f.run(NOON + MINUTE), f.row(reply)), (0, state("person", "escalated")));
        let lines = f.lines("Infra");
        assert!(lines.len() == 1 && lines[0].0.contains("Jarvis leaves it to you") && lines[0].2, "{lines:?}");
        assert!(f.close(NOON + 2 * MINUTE, ask, Closing::Reply("Tak.")).is_err(), "given back for good");
    }
    let f = Fixture::new();
    let (reply, _) = f.reply("Infra", FIX, NOON);
    f.run(NOON);
    f.typed("Jarvis", NOON);
    let ask: i64 = f.one("SELECT ask FROM bot_text_questions");
    let late = NOON + 60 * MINUTE;
    f.at(late, rules::expire);
    assert_eq!((f.run(late), f.row(reply)), (0, state("person", "unanswered")));
    assert_eq!(f.lines("Infra").len(), 1);
    assert_eq!(f.one::<i64>("SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND cause='outcome'"), 0, "it asked nobody");
    // A late answer still helps while the person has not written.
    f.close(late + MINUTE, ask, Closing::Reply("Tak, wdróż teraz.")).unwrap();
    assert_eq!(f.row(reply), state("answered", ""));
}

#[test]
fn an_answer_cannot_decide_a_hard_brake() {
    let f = Fixture::new();
    let (reply, _) = f.reply("Infra", FIX, NOON);
    f.run(NOON);
    f.typed("Jarvis", NOON);
    let ask: i64 = f.one("SELECT ask FROM bot_text_questions");
    let refused = f.close(NOON, ask, Closing::Reply("Tak, i zapłać fakturę za hosting.")).unwrap_err();
    assert!(refused.contains("customer_billing_or_charge"), "{refused}");
    assert!(f.close(NOON, ask, Closing::Accept).is_err());
    assert_eq!(f.row(reply), state("asked", ""), "it can still answer");
}

#[test]
fn an_answer_with_a_verb_of_a_hard_brake_is_refused() {
    let f = Fixture::new();
    let (reply, _) = f.reply("Infra", FIX, NOON);
    f.run(NOON);
    f.typed("Jarvis", NOON);
    let ask: i64 = f.one("SELECT ask FROM bot_text_questions");
    for (said, why) in ACTING {
        let refused = f.close(NOON, ask, Closing::Reply(&format!("Tak, wdróż teraz. {said}"))).unwrap_err();
        assert!(refused.contains(why), "{said}: {refused}");
    }
    assert_eq!(f.row(reply), state("asked", ""), "it can still answer");
    assert_eq!(f.one::<i64>("SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND cause='outcome'"), 0);
    f.close(NOON, ask, Closing::Reply("Tak, wdróż teraz.")).unwrap();
}

#[test]
fn a_document_review_and_a_bot_without_messages_reach_only_the_person() {
    let f = Fixture::new();
    f.sql(&format!("UPDATE journal SET document_read_only=1 WHERE launch_key='{}'", f.key("Infra")));
    f.sql("UPDATE bots SET may_message=0 WHERE id='shop-id'");
    let (review, _) = f.reply("Infra", FIX, NOON);
    let (silent, _) = f.reply("Shop", FIX, NOON);
    assert_eq!((f.row(review).1, f.row(silent).1), ("read_only".to_owned(), "may_not_message".to_owned()));
    assert_eq!((f.run(NOON), f.lines("Infra").len(), f.lines("Shop").len()), (0, 1, 1));
}

#[test]
fn turned_off_it_does_nothing_and_ends_what_is_open() {
    let f = Fixture::new();
    let (asked, _) = f.reply("Infra", FIX, NOON);
    f.run(NOON);
    let (waiting, _) = f.reply("Shop", "Should I merge branch one?", NOON);
    f.at(NOON, |ctx| save(ctx.db, false));
    assert_eq!(f.reply("Shop", PAY, NOON).1, None);
    assert_eq!(f.run(NOON + MINUTE), 0);
    assert_eq!((f.row(asked), f.row(waiting)), (state("skipped", "off"), state("skipped", "off")));
    assert_eq!(f.one::<String>("SELECT state FROM bot_messages WHERE via='text_question'"), "stopped");
    assert!(f.lines("Infra").is_empty() && f.lines("Shop").is_empty());
}

#[test]
fn turned_off_no_late_answer_reaches_the_bot() {
    const OUTCOMES: &str = "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND cause='outcome'";
    // The answer comes before any tick has seen the change.
    let f = Fixture::new();
    let (reply, _) = f.reply("Infra", FIX, NOON);
    f.run(NOON);
    f.typed("Jarvis", NOON);
    let ask: i64 = f.one("SELECT ask FROM bot_text_questions");
    f.at(NOON, |ctx| save(ctx.db, false));
    let refused = f.close(NOON + MINUTE, ask, Closing::Reply("Tak, wdróż teraz.")).unwrap_err();
    assert!(refused.contains("turned such questions off"), "{refused}");
    assert_eq!((f.row(reply), f.one::<i64>(OUTCOMES)), (state("skipped", "off"), 0));
    assert_eq!(f.one::<String>(&format!("SELECT state FROM bot_messages WHERE id={ask}")), "stopped");
    f.at(NOON + MINUTE, |ctx| save(ctx.db, true));
    assert!(f.close(NOON + MINUTE, ask, Closing::Reply("Tak, wdróż teraz.")).is_err(), "over for good");

    // The person was told already, when a late answer would still count.
    let f = Fixture::new();
    let (reply, _) = f.reply("Infra", FIX, NOON);
    f.run(NOON);
    f.typed("Jarvis", NOON);
    let ask: i64 = f.one("SELECT ask FROM bot_text_questions");
    let late = NOON + 60 * MINUTE;
    f.at(late, rules::expire);
    f.run(late);
    assert_eq!((f.row(reply), f.lines("Infra").len()), (state("person", "unanswered"), 1));
    f.at(late, |ctx| save(ctx.db, false));
    f.run(late);
    assert_eq!(f.row(reply), state("skipped", "off"));
    f.at(late, |ctx| save(ctx.db, true));
    assert!(f.close(late + MINUTE, ask, Closing::Reply("Tak, wdróż teraz.")).is_err());
    assert_eq!((f.one::<i64>(OUTCOMES), f.lines("Infra").len()), (0, 1));
}

#[test]
fn the_reply_reader_notes_the_question_once() {
    let f = Fixture::new();
    crate::history::publish_reply(f.history.file(), f.key("Infra"), "Agent", FIX, None).unwrap();
    let workspace = crate::steer_turn_tests::test_workspace(f.scratch.path().join("core.sock"), f.history.clone());
    desk::read_replies(&workspace).unwrap();
    desk::read_replies(&workspace).unwrap();
    assert_eq!(f.texts("SELECT question FROM bot_text_questions WHERE state='waiting'"), ["Czy mam wdrożyć poprawkę?"]);
}
