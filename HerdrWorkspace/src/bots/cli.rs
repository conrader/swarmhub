//! `swarmhub-herdr bot …`, `checkin …` and `promise …`, run by a bot's agent in its own terminal. Like `helper`
//! and `project`, a command only asks the running workspace and prints its answer: who may write to whom, what
//! is open and every limit are the workspace's to decide (`rules`, `plans`).

use super::plans::When;
use crate::helpers::{Action, cli as road};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub(crate) const USAGE: &str = "Bots (messages to the other bots of this server; the person can read them in both chats):
  swarmhub-herdr bot list                     who you can write to, and what is open
  swarmhub-herdr bot create NAME --instructions TEXT [--initial-brief TEXT] [--template T] [--model M] [--mission TEXT] [--autonomy careful|balanced|full] [--document-read-only]
      Main bot only: create a new bot immediately (also accepts `-` for JSON on stdin, or `-` for one of --instructions/--initial-brief/--mission).
  swarmhub-herdr bot policy show [BOT]
  swarmhub-herdr bot policy set BOT [--internal-spend-cap USD] [--internal-spend-scope ITEM,...] [--ephemeral-tokens BOOL] [--deploy TARGET,...]
  swarmhub-herdr bot rights show [BOT]        show connected integration accounts and bot grants
  swarmhub-herdr bot rights set <gmail|gdrive|gcal|github|whatsapp|telegram|line|wechat|messenger> BOT ACCESS [--account EMAIL_OR_LOGIN_OR_ID_OR_ALL] [--allow-groups BOOL] [--repos OWNER/NAME,...|all]   main bot only: grant, update or revoke ('none') integration access
  swarmhub-herdr bot settings show [BOT]      show a bot's row settings, agent settings, own/inherited/effective values, helper policy and effective policy
  swarmhub-herdr bot settings models [TEMPLATE]   list valid templates, models, supported effort levels and reviewer bots
  swarmhub-herdr bot settings set BOT [--name NAME] [--template T|inherit] [--model M|inherit] [--instructions TEXT|-] [--projects ID,...|none] [--helper-template T --helper-model M | --helper-template inherit] [--helper-review-template T --helper-review-model M | --helper-review-template inherit] [--command-reviewer off|haiku|sonnet|opus|inherit] [--reviewer-bot BOT|none] [--session-cap-cents N|none] [--autonomy careful|balanced|full|inherit] [--auto-mode BOOL] [--review-every-tool BOOL] [--document-read-only BOOL] [--context-rotation-tokens N|inherit] [--reasoning-effort LEVEL] [--helper-reasoning-effort LEVEL] [--sleeping BOOL] [--takes-messages BOOL] [--may-message BOOL] [--takes-initiative BOOL] [--notifications BOOL] [--fallback BOOL]   patch per-bot settings (main bot only except your own reasoning effort)
      LEVEL = a reasoning effort supported by the selected model, or inherit to reset
  swarmhub-herdr bot renew BOT                main bot only: end a bot's idle session; its next message starts a new one with the saved settings
  swarmhub-herdr bot inbox list [--max-age-hours N] [--bot BOT]               main bot only: list pending Inbox items
  swarmhub-herdr bot inbox approve KIND ID [--revision N] [--account ID] [--reason TEXT]   main bot only: approve a pending Inbox item
  swarmhub-herdr bot inbox dismiss KIND ID [--revision N] [--reason TEXT]     main bot only: dismiss a pending Inbox item
  swarmhub-herdr bot inbox escalate vault_request|vault_proposal ID [--reason TEXT]   main bot only: leave a Vault request to the person now
  swarmhub-herdr bot playbook [--bot BOT|*] list|show SLUG|upsert JSON_OR_-|verify SLUG|disable SLUG|enable SLUG|seed
      Upsert JSON: slug, title, triggers (keywords, regex, error_codes, always), body_md, optional priority and stale_after_d.
      Playbooks default to your bot. Use --bot '*' for fleet-wide playbooks.
      Outside a bot launch, these commands use the workspace access token and port from the environment.
  swarmhub-herdr bot ask NAME TEXT            you need an answer; it comes later as a message to you
  swarmhub-herdr bot tell [--fyi | --wake | --urgent | --alert] [--event-id KEY] NAME TEXT
  swarmhub-herdr bot tell --all [--wake | --urgent | --alert] [--event-id KEY] TEXT   every other bot that takes messages and is awake
      A tell rides the recipient's next natural turn with zero cold wake by default; --wake / --urgent / --alert wakes it now.
      An event ID deduplicates FYI retries for any recipient.
  swarmhub-herdr bot handoff NAME TEXT        it takes the work over and reports back when done
  swarmhub-herdr bot browser give NAME        main bot only (on the person's demand): NAME gets this server's one browser
  swarmhub-herdr bot browser take             main bot only (on the person's demand): the browser comes back to you
  swarmhub-herdr bot reply ID TEXT            answer an ask, or report the result of a hand-off you accepted
  swarmhub-herdr bot breaker status          inspect open work and hourly shadow alert volume
  swarmhub-herdr bot breaker shadow-log [--limit N]   inspect the last 48 hours of shadow audit events
  swarmhub-herdr bot final-status ID TEXT     record one final status for the work of a capped exchange
  swarmhub-herdr bot accept ID                take over the work of a hand-off
  swarmhub-herdr bot decline ID REASON        refuse an ask or a hand-off
  swarmhub-herdr bot card list                your `choices` and `draft` cards that are still open
  swarmhub-herdr bot card withdraw ID REASON  close your card that no longer applies (the person sees why)
  swarmhub-herdr bot card keep ID             keep your card open past 24 hours
  swarmhub-herdr bot job submit KEY -         queue a managed fixture job from JSON on stdin
  swarmhub-herdr bot job review -             record evidence or reserve a fix from JSON on stdin
  swarmhub-herdr bot job review status ID     inspect a review lineage
  swarmhub-herdr bot job review abandon ID REASON   close your review lineage with an audit reason
  swarmhub-herdr bot job list                 list your recent jobs
  swarmhub-herdr bot job status ID            show status and available result references
  swarmhub-herdr bot job cancel ID            record a cancellation request
  swarmhub-herdr bot job result ID REF        read a verified job result
  swarmhub-herdr bot completion inbox [ID]   recover your job completions by JOB:ATTEMPT
  swarmhub-herdr bot completion ack ID       acknowledge and return the durable next-step key
  swarmhub-herdr bot park file ID -         file an immutable manifest JSON as the current owner
  swarmhub-herdr bot mission set --reason TEXT [--objective TEXT|--clear]   set, change or clear your mission; the person is told why
      Main bot also: [--bot NAME] [--wake-mode main_directed|self_timer] [--interval SECONDS] [--wake-open-todos N] [--wake-stale-todos N]
  swarmhub-herdr bot fleet-note set KEY TEXT   main bot: a fact every bot sees on its next turn, once per change
  swarmhub-herdr bot fleet-note clear KEY      main bot: remove a fleet note
  swarmhub-herdr bot fleet-note list           the fleet notes
  swarmhub-herdr bot trigger-quiet [SECONDS [MAX]]   show; main bot: set the chat quiet period (0 off)
  swarmhub-herdr bot trigger-remote ID on|off   its owner or the main bot: let a webhook trigger take signed events at the server's remote address (off by default)
  swarmhub-herdr bot trigger-limits ID [--daily-cap TURNS] [--cooldown SECONDS]   show a trigger's limits; its owner or the main bot: change them (1-500 turns a day, 0-86400 s)
  swarmhub-herdr bot park status ID         inspect your park and its receipt
  swarmhub-herdr bot park judge -           submit a delegated execute signature as JSON
  swarmhub-herdr bot park backstop -        submit a delegated auto_execute signature as JSON
  swarmhub-herdr bot todo add [--eta ETA] [--active] [--parent ID] [--depends-on IDS] [--detail DETAIL] TITLE   add a queued (or --active) todo
  swarmhub-herdr bot todo start [--force] ID          mark a todo in_progress
  swarmhub-herdr bot todo plan -            create a todo plan from JSON on stdin
  swarmhub-herdr bot todo review --reviewer NAME [--detail DETAIL] ID  await verification by another bot, Jarvis, or review helper
  swarmhub-herdr bot todo done ID           mark a todo done
  swarmhub-herdr bot todo fail ID REASON    mark a todo failed with a reason
  swarmhub-herdr bot todo dismiss ID [REASON]  dismiss a todo and say why
  swarmhub-herdr bot todo wait ID --for \"WHAT\" --next DATE[TIME] [--on person|bot|release|todo|date|event]  wait for a person, a date, another todo (start WHAT with #todo-N) or an event; you get it back on the date
  swarmhub-herdr bot todo edit ID [--title T] [--detail D] [--eta E]  change its words; without an option, show the earlier ones
  swarmhub-herdr bot todo list              list your open todos
  swarmhub-herdr bot steps \"SENTENCE\" STEP STEP STEP...   show the person your plan: what they get, then 3-8 steps
  swarmhub-herdr bot steps done|failed|skipped|current N  mark step N (or `-` for JSON on stdin); the next one becomes current
  swarmhub-herdr bot board post --channel CH --sender S --summary TEXT [--account A] [--message-ref REF] [--thread-id TID] [--subject SUBJ] [--link URL] [--urgency normal|urgent] [--suggested BOT,...]  (or `-` for JSON on stdin; one-line summary + link only, never secrets or private message contents)
  swarmhub-herdr bot board list [--state new|claimed|done|no_action|all] [--channel CH] [--bot B] [--query WORDS] [--reserved yes] [--limit N]
  swarmhub-herdr bot board claim ID         atomically claim an open board entry (first claim wins)
  swarmhub-herdr bot board release ID [--reason TEXT]   release your claimed entry back to open
  swarmhub-herdr bot board close ID [--reason TEXT]     close an entry you own (or main bot)
  swarmhub-herdr bot wait register [--sender S] [--company C] [--order-or-thread REF] [--topic T] [--expires-days N]   register an expected message (default 14 days; never include secrets or private contents)
      TEXT `-` reads standard input. Quote a NAME of several words.
Check-ins (the server brings you back to something, also with the app closed):
  swarmhub-herdr checkin in 30m WHAT          once; also: at 17:30 [--timezone=Europe/Warsaw]
  swarmhub-herdr checkin every 2h WHAT        again and again; also: every day at 9:00, every weekday at 9:00
  swarmhub-herdr checkin ci PUBLIC_PR_URL WHAT   once, on a failed GitHub check
  swarmhub-herdr checkin list
  swarmhub-herdr checkin cancel ID
Promises (what you told the person you will do or report later):
  swarmhub-herdr promise add --by 30m WHAT    also: --by 17:30 [--timezone=Europe/Warsaw]
  swarmhub-herdr promise done ID [NOTE]
  swarmhub-herdr promise list";

const OFFLINE: &str = "The SwarmHub workspace server is not running, so nothing was sent or planned. Tell the person what you wanted to do.";
const BLOCKED: &str = "A sandbox stopped this command from reaching the SwarmHub workspace, and it found no .swarmhub-helpers folder it may write to. Nothing was sent or planned. Run the command from the folder this agent was started in.";
const SILENT: &str = "The workspace did not answer in time. Run `swarmhub-herdr bot list` to see what happened before trying again.";
const TOO_LONG: &str = "That is too long. Use up to 4000 characters of plain text; put longer material in a file and name the file.";
pub(crate) const NOT_A_BOT: &str = "This terminal is not the agent of one of the person's bots, so it cannot write to bots, plan check-ins or record promises.";
pub(super) const PATIENCE: Duration = Duration::from_secs(60);
const TEXT_BYTES: usize = 32 * 1024;

pub(crate) const LARGE_PAYLOAD_ADVISORY_CHARS: usize = 2_500;

/// Returns a concise advisory when an inter-bot message (`tell`/`ask`/`handoff`/`reply`) exceeds
/// `LARGE_PAYLOAD_ADVISORY_CHARS` characters, recommending file paths instead of inline large bodies.
pub(crate) fn large_payload_advisory(text: &str) -> Option<String> {
    let chars = text.chars().count();
    (chars > LARGE_PAYLOAD_ADVISORY_CHARS).then(|| {
        format!(
            "Advisory: message body is {chars} chars (>{LARGE_PAYLOAD_ADVISORY_CHARS}). Pass file paths instead of pasting large bodies inline to save tokens."
        )
    })
}

pub(crate) fn payload_advisory_for_ask(ask: &Ask) -> Option<String> {
    match ask {
        Ask::Send { text, .. } | Ask::Reply { text, .. } => large_payload_advisory(text),
        _ => None,
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TellOptions {
    pub informational: bool,
    pub alert: bool,
    pub event_id: Option<String>,
}

impl TellOptions {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if self.informational && self.alert {
            return Err("Choose either --fyi or --wake/--urgent/--alert.".into());
        }
        if let Some(key) = &self.event_id {
            if !self.informational {
                return Err("An event ID requires an informational tell (--fyi).".into());
            }
            if key.is_empty() || key.len() > 128 || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)) {
                return Err("Use 1 to 128 ASCII letters, digits, dots, underscores, colons or hyphens for the event ID.".into());
            }
        }
        Ok(())
    }
}

/// `--repos owner/a,owner/b` or `--repos all`. The server checks that each repository exists.
fn rights_repos(value: &str) -> Result<crate::github_integration::RepoChoice, String> {
    let names: Vec<String> = if value.trim().eq_ignore_ascii_case("all") {
        vec!["*".into()]
    } else {
        value.split(',').map(|name| name.trim().to_owned()).collect()
    };
    if names.iter().any(String::is_empty) {
        return Err("Use --repos OWNER/NAME,OWNER/NAME or --repos all.".into());
    }
    Ok(crate::github_integration::RepoChoice::new(names))
}

/// What a command asks the workspace.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "op", rename_all = "snake_case")]
pub(crate) enum Ask {
    Breaker { command: super::circuit_breaker::Command },
    List,
    Create { request: Box<super::create::CreateRequest> },
    PolicyShow { bot: Option<String> },
    PolicySet { bot: String, edit: crate::bot_agent_settings::PolicyEdit },
    RightsShow { bot: Option<String> },
    RightsSet {
        provider: String,
        bot: String,
        access: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allow_groups: Option<bool>,
        /// GitHub only: `["owner/name", …]`, or `["*"]` for all of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repos: Option<crate::github_integration::RepoChoice>,
    },
    SettingsShow { bot: Option<String> },
    SettingsModels {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        template: Option<String>,
    },
    SettingsSet { bot: String, edit: super::admin::BotSettingsEdit },
    SessionRenew { bot: String },
    InboxList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_age_hours: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bot: Option<String>,
    },
    InboxApprove {
        kind: String,
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    InboxDismiss {
        kind: String,
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Leaves a Vault request to the person. The other kinds are in the person's Inbox from the start.
    InboxEscalate {
        kind: String,
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Playbook { scope: Option<String>, command: super::playbooks::Command },
    DeliveryRead { id: i64 },
    ProjectNote { command: crate::project_notes::Command },
    MemorySearch { command: crate::episodic_memory::SearchCommand },
    Gcal { command: Box<crate::gcal_integration::GcalCommand> },
    Gdrive { command: crate::gdrive_integration::Command },
    Whatsapp { command: crate::whatsapp_integration::Command },
    Telegram { command: crate::telegram_integration::Command },
    Line { command: crate::line_integration::Command },
    Wechat { command: crate::wechat_integration::Command },
    Messenger { command: crate::messenger_integration::Command },
    Github { command: Box<crate::github_integration::Command> },
    CompletionInbox { id: Option<String> },
    CompletionAck { id: String },
    Park { command: Box<crate::parks::Command> },
    Job { command: Box<crate::jobs::Command> },
    JobReview { command: Box<crate::job_reviews::Command> },
    /// `kind` is `ask`, `tell` or `handoff`.
    Send {
        #[serde(default, skip_serializing_if = "TellOptions::is_default")]
        options: TellOptions,
        kind: String,
        to: String,
        text: String,
    },
    FinalStatus { id: i64, text: String },
    /// `bot browser give NAME` (`Some`) or `bot browser take` (`None`): main bot only, on the person's demand.
    Browser { to: Option<String> },
    Reply {
        id: i64,
        text: String,
    },
    Accept {
        id: i64,
    },
    Decline {
        id: i64,
        reason: String,
    },
    Checkin {
        when: When,
        what: String,
    },
    Checkins,
    CancelCheckin {
        id: i64,
    },
    Promise {
        by: When,
        what: String,
    },
    PromiseDone {
        id: i64,
        note: Option<String>,
    },
    Promises,
    MissionStatus,
    MissionBoard,
    MissionReport {
        /// The cycle's report as one JSON object (`missions::Report`).
        report_json: String,
    },
    MissionNote {
        text: String,
    },
    MissionSet {
        /// The direction, empty to clear it; left out when only settings change.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        objective: Option<String>,
        reason: String,
        /// Another bot's name: only the chief of staff sets it.
        bot: Option<String>,
        /// When the mission wakes its bot: only the chief of staff sets it.
        #[serde(default, skip_serializing_if = "super::missions::WakeSettings::is_empty")]
        settings: super::missions::WakeSettings,
    },
    MissionWake {
        /// Worker bot name (or ID): only the chief of staff wakes it.
        bot: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
        /// Stamp 24h cleanup nudge cooldown and direct the bot to audit stalling Todos (#45199/#45429).
        #[serde(default)]
        cleanup: bool,
        /// What it is woken for, by the ids of "Waiting on bots": `msg:812`, `board:41`, `note:77` (#todo-6729).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        about: Vec<String>,
    },
    MissionRate {
        /// Worker bot name (or ID): only the chief of staff rates its previous cycle.
        bot: String,
        /// `productive`, `blocked`, or `no_op`.
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    FleetNoteSet { key: String, text: String },
    FleetNoteClear { key: String },
    FleetNoteList,
    /// `bot trigger-quiet [SECONDS [MAX]]`: show or set the chat quiet period of trigger events.
    TriggerQuiet { seconds: Option<u64>, max_seconds: Option<u64> },
    /// `bot trigger-remote ID on|off`: whether a webhook trigger takes events at the remote address.
    TriggerRemote { id: i64, on: bool },
    /// `bot trigger-limits ID [--daily-cap TURNS] [--cooldown SECONDS]`: show or change a trigger's daily turn cap
    /// and cooldown.
    TriggerLimits {
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daily_action_cap: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cooldown_secs: Option<i64>,
    },
    /// `bot card list|withdraw ID REASON|keep ID`: the bot's own `choices` and `draft` cards (`card_life`).
    CardList,
    CardWithdraw { id: i64, reason: String },
    CardKeep { id: i64 },
    GoalStatus,
    GoalReport {
        iteration: String,
        outcome: String,
        evidence: String,
        measurement_json: Option<String>,
        alternate_action: Option<String>,
    },
    GoalDelegate {
        request: Box<super::subtasks::DelegateRequest>,
    },
    GoalSubtaskReport {
        request: Box<super::subtasks::SubtaskReportRequest>,
    },
    GoalSubtaskReview {
        request: Box<super::subtasks::SubtaskReviewRequest>,
    },
    GoalFactAdd {
        goal_id: Option<i64>,
        kind: String,
        key: Option<String>,
        content: String,
    },
    GoalContextRead {
        goal_id: Option<i64>,
    },
    TriggerList,
    TriggerCreate {
        request: Box<crate::triggers::CreateTrigger>,
    },
    TriggerEvents {
        event_id: i64,
        offset: usize,
    },
    TriggerOutcome {
        event_id: i64,
        status: String,
        summary: String,
    },
    TodoAdd {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        eta: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        active: bool,
        #[serde(default)]
        placement: super::todos::Placement,
    },
    TodoPlan {
        items: Vec<super::todos::PlanItem>,
    },
    TodoStart {
        id: i64,
        #[serde(default)]
        force: bool,
    },
    TodoReview {
        id: i64,
        #[serde(default)]
        reviewer: Option<String>,
        detail: Option<String>,
    },
    TodoDone {
        id: i64,
    },
    TodoFail {
        id: i64,
        reason: String,
    },
    TodoDismiss {
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    TodoWait {
        id: i64,
        what: String,
        next: String,
        /// What kind of thing it waits for (`todo_questions::WAIT_KINDS`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<String>,
    },
    TodoEdit {
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        eta: Option<String>,
    },
    TodoList,
    BoardPost {
        request: Box<super::board::PostRequest>,
    },
    BoardList {
        filter: super::board::ListFilter,
    },
    BoardClaim {
        id: i64,
    },
    BoardRelease {
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    BoardClose {
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<String>,
    },
    BoardSuggest {
        id: i64,
        bots: Vec<String>,
    },
    BoardMode {
        mode: Option<String>,
    },
    BoardCompare {
        hours: u64,
    },
    BoardRouteAdd {
        request: Box<super::board::inbound::RouteRequest>,
    },
    BoardRouteList,
    BoardRouteRemove {
        id: i64,
    },
    WaitRegister {
        request: Box<super::board::WaitRequest>,
    },
    /// The list of steps of the bot's running turn.
    Steps {
        change: Box<crate::turn_steps::Change>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Ask(Ask),
    Help,
}

/// "30m", "90s", "2h", "1d", "45min", "2hours": seconds.
fn duration(word: &str) -> Option<u64> {
    let word = word.to_ascii_lowercase();
    let digits = word.chars().take_while(char::is_ascii_digit).count();
    let count: u64 = word[..digits].parse().ok()?;
    let unit = match &word[digits..] {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
        "d" | "day" | "days" => 86_400,
        _ => return None,
    };
    count
        .checked_mul(unit)
        .filter(|seconds| (1..=366 * 86_400).contains(seconds))
}

/// "17:30", "9:00", "9", "9am", "5pm": hour and minute.
fn clock(word: &str) -> Option<(u8, u8)> {
    let word = word.to_ascii_lowercase();
    let (time, half) = match (word.strip_suffix("am"), word.strip_suffix("pm")) {
        (Some(time), _) => (time, Some(false)),
        (_, Some(time)) => (time, Some(true)),
        _ => (word.as_str(), None),
    };
    let (hour, minute) = time.split_once(':').unwrap_or((time, "0"));
    if hour.is_empty() || hour.len() > 2 || minute.len() > 2 {
        return None;
    }
    let (mut hour, minute): (u8, u8) = (hour.parse().ok()?, minute.parse().ok()?);
    match half {
        Some(_) if !(1..=12).contains(&hour) => return None,
        Some(true) if hour < 12 => hour += 12,
        Some(false) if hour == 12 => hour = 0,
        _ => {}
    }
    (hour < 24 && minute < 60).then_some((hour, minute))
}

fn pinned_zone(word: Option<&&str>) -> Result<(Option<chrono_tz::Tz>, usize), String> {
    let Some(zone) = word.and_then(|word| word.strip_prefix("--timezone=")) else {
        return Ok((None, 0));
    };
    zone.parse()
        .map(|zone| (Some(zone), 1))
        .map_err(|_| "Use an IANA time zone such as --timezone=Europe/Warsaw.".into())
}

/// The words that say when, at the start of `words`, and how many of them there were.
fn when(words: &[&str]) -> Result<(When, usize), String> {
    const SHAPE: &str =
        "Say when: in 30m, at 17:30, every 2h, every day at 9:00 or every weekday at 9:00.";
    // "30 minutes" as two words is one duration.
    let span = |at: usize| -> Option<(u64, usize)> {
        let first = words.get(at)?;
        duration(first).map(|seconds| (seconds, 1)).or_else(|| {
            duration(&format!("{first}{}", words.get(at + 1)?)).map(|seconds| (seconds, 2))
        })
    };
    match words {
        ["ci", url, ..] => Ok((
            When::Ci {
                url: super::ci::pull_request(url)
                    .ok_or("Give a public GitHub pull request URL.")?,
            },
            2,
        )),
        ["in", ..] => {
            let (seconds, used) = span(1).ok_or(SHAPE)?;
            Ok((When::In { seconds }, 1 + used))
        }
        ["at", time, ..] => {
            let (hour, minute) = clock(time).ok_or(SHAPE)?;
            let (timezone, used) = pinned_zone(words.get(2))?;
            Ok((
                When::At {
                    hour,
                    minute,
                    timezone,
                },
                2 + used,
            ))
        }
        ["every", days @ ("day" | "weekday"), "at", time, ..] => {
            let (hour, minute) = clock(time).ok_or(SHAPE)?;
            let weekdays = *days == "weekday";
            let (timezone, used) = pinned_zone(words.get(4))?;
            Ok((
                When::Daily {
                    hour,
                    minute,
                    weekdays,
                    timezone,
                },
                4 + used,
            ))
        }
        ["every", ..] => {
            let (seconds, used) = span(1).ok_or(SHAPE)?;
            Ok((When::Every { seconds }, 1 + used))
        }
        _ => Err(SHAPE.into()),
    }
}

/// Parses a check-in schedule string for MCP callers (e.g. `"in 30m"`, `"every weekday at 9:00"`, `"ci URL"`).
pub(super) fn parse_when_str(input: &str) -> Result<When, String> {
    let words: Vec<&str> = input.split_whitespace().collect();
    let (parsed, used) = when(&words)?;
    if used != words.len() {
        return Err("Give only the schedule expression in `when` (e.g. 'in 30m', 'at 17:30', 'every 2h').".into());
    }
    Ok(parsed)
}

/// Parses a promise deadline string for MCP callers (e.g. `"30m"` or `"17:30"` with optional IANA timezone).
pub(super) fn parse_by_str(by: &str, timezone: Option<&str>) -> Result<When, String> {
    const BY: &str = "Say by when: e.g. '30m', '2h', or '17:30'.";
    let zone = match timezone {
        Some(zone) => Some(
            zone.parse::<chrono_tz::Tz>()
                .map_err(|_| "Use an IANA time zone such as Europe/Warsaw.".to_owned())?,
        ),
        None => None,
    };
    let joined: String = by.split_whitespace().collect();
    duration(&joined)
        .filter(|_| zone.is_none())
        .map(|seconds| When::In { seconds })
        .or_else(|| {
            clock(&joined).map(|(hour, minute)| When::At {
                hour,
                minute,
                timezone: zone,
            })
        })
        .ok_or_else(|| BY.to_owned())
}

fn id(word: Option<&&str>) -> Result<i64, String> {
    word.and_then(|word| word.trim_start_matches('#').parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| "Give the number of the message, as in `bot reply 12 TEXT`.".to_owned())
}

/// One todo id and, in any order, each of `flags` at most once with its value.
fn todo_flags<const N: usize>(
    words: &[&str],
    flags: [&str; N],
    usage: &str,
) -> Result<(i64, [Option<String>; N]), String> {
    let mut id = None;
    let mut values = [const { None }; N];
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if !word.starts_with("--") {
            if id.replace(todo_id(Some(word))?).is_some() {
                return Err(usage.into());
            }
            continue;
        }
        let (flag, value) = match word.split_once('=') {
            Some((flag, value)) => (flag, value),
            None => (*word, *words.next().ok_or(usage)?),
        };
        let at = flags.iter().position(|known| *known == flag).ok_or(usage)?;
        if values[at].replace(value.to_owned()).is_some() {
            return Err(usage.into());
        }
    }
    Ok((id.ok_or(usage)?, values))
}

fn todo_id(word: Option<&&str>) -> Result<i64, String> {
    word.and_then(|word| {
        let stripped = word.trim_start_matches('#');
        let number = if stripped.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("todo-")) {
            &stripped[5..]
        } else {
            stripped
        };
        number.parse::<i64>().ok()
    })
    .filter(|id| *id > 0)
    .ok_or_else(|| "Give the todo id, as in `bot todo done 12` or `bot todo done #todo-12`.".to_owned())
}

/// The arguments after `bot`, `checkin` or `promise`. `stdin` supplies a text given as `-`.
pub(crate) fn job_submit(key: &str, input: &str) -> Result<Ask, String> {
    let input = serde_json::from_str(input).map_err(|_| "Use a managed fixture job JSON document.")?;
    Ok(Ask::Job { command: Box::new(crate::jobs::Command::Submit { key: key.into(), input }) })
}

/// `bot mission set`: the words after an option run to the next option.
fn mission_set(
    words: &[&str],
    text: &mut dyn FnMut(&[&str], &str) -> Result<String, String>,
) -> Result<Ask, String> {
    const USE: &str = "Use bot mission set --reason TEXT [--bot NAME] with --objective TEXT or --clear, or (main bot only) --wake-mode main_directed|self_timer, --interval SECONDS, --wake-open-todos N or --wake-stale-todos N.";
    const OPTIONS: [&str; 8] = [
        "--objective",
        "--clear",
        "--reason",
        "--bot",
        "--wake-mode",
        "--interval",
        "--wake-open-todos",
        "--wake-stale-todos",
    ];
    let mut objective: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut bot: Option<String> = None;
    let mut settings = super::missions::WakeSettings::default();
    let mut left = words;
    while let [option, more @ ..] = left {
        let end = more.iter().position(|word| OPTIONS.contains(word)).unwrap_or(more.len());
        let (value, next) = more.split_at(end);
        let number = || match value {
            [one] => one.parse::<i64>().map_err(|_| USE.to_owned()),
            _ => Err(USE.to_owned()),
        };
        let repeated = match *option {
            "--objective" => objective
                .replace(text(value, "Write the mission after --objective, or use --clear.")?)
                .is_some(),
            "--clear" if value.is_empty() => objective.replace(String::new()).is_some(),
            "--reason" => reason.replace(text(value, "Say why after --reason: the person reads it.")?).is_some(),
            "--bot" => bot.replace(text(value, "Name the bot after --bot.")?).is_some(),
            "--wake-mode" => {
                let [mode] = value else { return Err(USE.into()) };
                let mode = super::missions::WakeMode::parse(mode).ok_or(USE)?;
                settings.wake_mode.replace(mode).is_some()
            }
            "--interval" => settings.interval_seconds.replace(number()?).is_some(),
            "--wake-open-todos" => settings.wake_open_todos.replace(number()?).is_some(),
            "--wake-stale-todos" => settings.wake_stale_todos.replace(number()?).is_some(),
            _ => return Err(USE.into()),
        };
        if repeated {
            return Err(USE.into());
        }
        left = next;
    }
    if objective.is_none() && settings.is_empty() {
        return Err(USE.into());
    }
    Ok(Ask::MissionSet { objective, reason: reason.ok_or(USE)?, bot, settings })
}

fn parse(
    family: &str,
    args: &[String],
    stdin: impl FnOnce() -> Result<String, String>,
) -> Result<Command, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let Some((verb, rest)) = words.split_first() else {
        return Ok(Command::Help);
    };
    if matches!(*verb, "--help" | "-h" | "help") {
        return Ok(Command::Help);
    }
    if (family, *verb) == ("bot", "create") {
        return Ok(Command::Ask(Ask::Create {
            request: Box::new(super::create::parse_cli(rest, stdin)?),
        }));
    }
    let mut stdin = Some(stdin);
    let mut read_stdin = || -> Result<String, String> {
        stdin
            .take()
            .ok_or_else(|| "Standard input was already read.".to_owned())?()
    };
    let mut text = |words: &[&str], what: &str| -> Result<String, String> {
        match words {
            [] => Err(format!("{what}\n{USAGE}")),
            ["-"] => read_stdin(),
            words => Ok(words.join(" ")),
        }
    };
    let alone = |most: usize| {
        if rest.len() > most {
            Err(format!("Too many words for this command.\n{USAGE}"))
        } else {
            Ok(())
        }
    };
    let ask = match (family, *verb) {
        ("bot", "breaker") => {
            use super::circuit_breaker::Command as Breaker;
            let command = match rest {
                ["status"] => Breaker::Status,
                ["shadow-log"] => Breaker::ShadowLog { limit: 50 },
                ["shadow-log", "--limit", n] => Breaker::ShadowLog {
                    limit: n.parse::<u32>().ok().filter(|n| *n > 0)
                        .ok_or("Use a positive integer for --limit.")?,
                },
                _ => return Err("Use bot breaker status or bot breaker shadow-log [--limit N].".into()),
            };
            Ask::Breaker { command }
        }
        ("bot", "policy") => match rest {
            ["show"] => Ask::PolicyShow { bot: None },
            ["show", bot] => Ask::PolicyShow { bot: Some((*bot).into()) },
            ["set", bot, flags @ ..] if !flags.is_empty() && flags.len() % 2 == 0 => {
                let mut edit = crate::bot_agent_settings::PolicyEdit::default();
                let items = |value: &str| if value.is_empty() { Vec::new() } else { value.split(',').map(str::to_owned).collect() };
                for pair in flags.chunks_exact(2) {
                    let [flag, value] = pair else { unreachable!() };
                    match *flag {
                        "--internal-spend-cap" if edit.internal_spend_cap.is_none() => edit.internal_spend_cap = Some((*value).into()),
                        "--internal-spend-scope" if edit.internal_spend_scope.is_none() => edit.internal_spend_scope = Some(items(value)),
                        "--ephemeral-tokens" if edit.ephemeral_tokens.is_none() => {
                            edit.ephemeral_tokens = Some(value.parse::<bool>().map_err(|_| "Use true or false for --ephemeral-tokens.")?);
                        }
                        "--deploy" if edit.deploy.is_none() => edit.deploy = Some(items(value)),
                        _ => return Err(format!("Unknown or repeated policy flag: {flag}.")),
                    }
                }
                Ask::PolicySet { bot: (*bot).into(), edit }
            }
            _ => return Err("Use bot policy show [BOT] or bot policy set BOT FLAGS.".into()),
        },
        ("bot", "rights") => match rest {
            ["show"] => Ask::RightsShow { bot: None },
            ["show", bot] => Ask::RightsShow { bot: Some((*bot).into()) },
            ["set", provider, bot, access, flags @ ..] => {
                let mut account = None;
                let mut allow_groups = None;
                let mut repos = None;
                let mut i = 0;
                while i < flags.len() {
                    if let Some(value) = flags[i].strip_prefix("--account=") {
                        if account.is_some() {
                            return Err("Repeated --account flag.".into());
                        }
                        if value.trim().is_empty() {
                            return Err("Provide a non-empty value for --account.".into());
                        }
                        account = Some(value.to_owned());
                        i += 1;
                    } else if flags[i] == "--account" {
                        if account.is_some() {
                            return Err("Repeated --account flag.".into());
                        }
                        let Some(value) = flags.get(i + 1) else {
                            return Err("Provide a value after --account.".into());
                        };
                        if value.trim().is_empty() {
                            return Err("Provide a non-empty value for --account.".into());
                        }
                        account = Some((*value).to_owned());
                        i += 2;
                    } else if let Some(value) = flags[i].strip_prefix("--allow-groups=") {
                        if allow_groups.is_some() {
                            return Err("Repeated --allow-groups flag.".into());
                        }
                        allow_groups = Some(
                            value
                                .parse::<bool>()
                                .map_err(|_| "Use true or false for --allow-groups.")?,
                        );
                        i += 1;
                    } else if flags[i] == "--allow-groups" {
                        if allow_groups.is_some() {
                            return Err("Repeated --allow-groups flag.".into());
                        }
                        let Some(value) = flags.get(i + 1) else {
                            return Err("Use true or false after --allow-groups.".into());
                        };
                        allow_groups = Some(
                            value
                                .parse::<bool>()
                                .map_err(|_| "Use true or false for --allow-groups.")?,
                        );
                        i += 2;
                    } else if flags[i] == "--repos" || flags[i].starts_with("--repos=") {
                        if repos.is_some() {
                            return Err("Repeated --repos flag.".into());
                        }
                        let (value, used) = match flags[i].strip_prefix("--repos=") {
                            Some(value) => (value, 1),
                            None => (*flags.get(i + 1).ok_or("Provide repositories after --repos.")?, 2),
                        };
                        repos = Some(rights_repos(value)?);
                        i += used;
                    } else {
                        return Err(format!("Unknown rights flag: {}.", flags[i]));
                    }
                }
                Ask::RightsSet {
                    provider: (*provider).into(),
                    bot: (*bot).into(),
                    access: (*access).into(),
                    account,
                    allow_groups,
                    repos,
                }
            }
            _ => {
                return Err(
                    "Use bot rights show [BOT] or bot rights set <gmail|gdrive|gcal|github|whatsapp|telegram|line|wechat|messenger> BOT ACCESS [--account EMAIL_OR_LOGIN_OR_ID_OR_ALL] [--allow-groups BOOL] [--repos OWNER/NAME,...|all]."
                        .into(),
                );
            }
        },
        ("bot", "renew") => match rest {
            [bot] => Ask::SessionRenew { bot: (*bot).into() },
            _ => return Err("Use bot renew BOT.".into()),
        },
        ("bot", "settings") => match rest {
            ["show"] => Ask::SettingsShow { bot: None },
            ["show", bot] => Ask::SettingsShow { bot: Some((*bot).into()) },
            ["models"] => Ask::SettingsModels { template: None },
            ["models", template] => Ask::SettingsModels { template: Some((*template).into()) },
            ["set", bot, flags @ ..] if !flags.is_empty() => {
                let mut edit = super::admin::BotSettingsEdit::default();
                let mut helper_template: Option<String> = None;
                let mut helper_model: Option<String> = None;
                let mut helper_review_template: Option<String> = None;
                let mut helper_review_model: Option<String> = None;
                let mut i = 0;
                while i < flags.len() {
                    let (flag, value, step) = if let Some((f, v)) = flags[i].split_once('=') {
                        (f, v, 1)
                    } else {
                        let Some(v) = flags.get(i + 1) else {
                            return Err(format!("Missing value after {}.", flags[i]));
                        };
                        (flags[i], *v, 2)
                    };
                    let parse_bool = |v: &str, name: &str| {
                        v.parse::<bool>()
                            .map_err(|_| format!("Use true or false for {name}."))
                    };
                    match flag {
                        "--name" if edit.name.is_none() => edit.name = Some(value.to_owned()),
                        "--template" if edit.template.is_none() => {
                            let trimmed = value.trim();
                            let normalized = if trimmed.eq_ignore_ascii_case("inherit")
                                || trimmed.eq_ignore_ascii_case("none")
                            {
                                String::new()
                            } else {
                                value.to_owned()
                            };
                            edit.template = Some(normalized);
                        }
                        "--model" if edit.model.is_none() => {
                            let trimmed = value.trim();
                            let normalized = if trimmed.eq_ignore_ascii_case("inherit")
                                || trimmed.eq_ignore_ascii_case("none")
                            {
                                String::new()
                            } else {
                                value.to_owned()
                            };
                            edit.model = Some(normalized);
                        }
                        "--instructions" if edit.instructions.is_none() => {
                            let content = if value == "-" {
                                text(&["-"], "Provide instructions text.")?
                            } else {
                                value.to_owned()
                            };
                            edit.instructions = Some(content);
                        }
                        "--projects" if edit.projects.is_none() => {
                            let trimmed = value.trim();
                            let list = if trimmed.is_empty()
                                || trimmed.eq_ignore_ascii_case("none")
                                || trimmed.eq_ignore_ascii_case("clear")
                            {
                                Vec::new()
                            } else {
                                trimmed
                                    .split(',')
                                    .map(|part| {
                                        part.trim().parse::<i64>().map_err(|_| {
                                            "Use comma-separated integer project IDs or `none` for --projects.".to_owned()
                                        })
                                    })
                                    .collect::<Result<Vec<_>, _>>()?
                            };
                            edit.projects = Some(list);
                        }
                        "--helper-template" if helper_template.is_none() => {
                            helper_template = Some(value.to_owned());
                        }
                        "--helper-model" if helper_model.is_none() => {
                            helper_model = Some(value.to_owned());
                        }
                        "--helper-review-template" if helper_review_template.is_none() => {
                            helper_review_template = Some(value.to_owned());
                        }
                        "--helper-review-model" if helper_review_model.is_none() => {
                            helper_review_model = Some(value.to_owned());
                        }
                        "--command-reviewer" if edit.command_reviewer.is_none() => {
                            edit.command_reviewer = Some(value.to_owned());
                        }
                        "--reviewer-bot" if edit.reviewer_bot_id.is_none() => {
                            let trimmed = value.trim();
                            if trimmed.is_empty()
                                || trimmed.eq_ignore_ascii_case("none")
                                || trimmed.eq_ignore_ascii_case("off")
                                || trimmed.eq_ignore_ascii_case("inherit")
                            {
                                edit.reviewer_bot_id = Some(None);
                            } else {
                                edit.reviewer_bot_id = Some(Some(trimmed.to_owned()));
                            }
                        }
                        "--session-cap-cents" if edit.session_cap_cents.is_none() => {
                            let trimmed = value.trim();
                            let parsed = if trimmed.eq_ignore_ascii_case("none")
                                || trimmed.eq_ignore_ascii_case("clear")
                                || trimmed.eq_ignore_ascii_case("inherit")
                            {
                                crate::bot_agent_settings::SessionCapValue::Clear
                            } else {
                                let cents = trimmed.parse::<i64>().map_err(|_| {
                                    "Use a positive integer (US cents) or `none` for --session-cap-cents."
                                })?;
                                crate::bot_agent_settings::SessionCapValue::Cents(cents)
                            };
                            edit.session_cap_cents = Some(parsed);
                        }
                        "--autonomy" if edit.autonomy.is_none() => edit.autonomy = Some(value.to_owned()),
                        "--auto-mode" if edit.auto_mode.is_none() => {
                            edit.auto_mode = Some(parse_bool(value, flag)?);
                        }
                        "--review-every-tool" if edit.review_every_tool.is_none() => {
                            edit.review_every_tool = Some(parse_bool(value, flag)?);
                        }
                        "--document-read-only" if edit.document_read_only.is_none() => {
                            edit.document_read_only = Some(parse_bool(value, flag)?);
                        }
                        "--reasoning-effort" if edit.effort.reasoning_effort.is_none() => {
                            edit.effort.reasoning_effort = Some(crate::bot_agent_settings::EffortPatch::level(value)?);
                        }
                        "--helper-reasoning-effort" if edit.effort.helper_reasoning_effort.is_none() => {
                            edit.effort.helper_reasoning_effort = Some(crate::bot_agent_settings::EffortPatch::level(value)?);
                        }
                        "--context-rotation-tokens" if edit.context_rotation_tokens.is_none() => {
                            let parsed = if value.eq_ignore_ascii_case("inherit")
                                || value.eq_ignore_ascii_case("none")
                            {
                                crate::bot_agent_settings::ContextRotationValue::Inherit
                            } else {
                                let tokens = value.parse::<i64>().map_err(|_| {
                                    "Use an integer token limit or `inherit` for --context-rotation-tokens."
                                })?;
                                crate::bot_agent_settings::ContextRotationValue::Tokens(tokens)
                            };
                            edit.context_rotation_tokens = Some(parsed);
                        }
                        "--sleeping" if edit.sleeping.is_none() => {
                            edit.sleeping = Some(parse_bool(value, flag)?);
                        }
                        "--takes-messages" if edit.takes_messages.is_none() => {
                            edit.takes_messages = Some(parse_bool(value, flag)?);
                        }
                        "--may-message" if edit.may_message.is_none() => {
                            edit.may_message = Some(parse_bool(value, flag)?);
                        }
                        "--takes-initiative" if edit.takes_initiative.is_none() => {
                            edit.takes_initiative = Some(parse_bool(value, flag)?);
                        }
                        "--notifications" if edit.notifications.is_none() => {
                            edit.notifications = Some(parse_bool(value, flag)?);
                        }
                        "--fallback" if edit.fallback.is_none() => {
                            edit.fallback = Some(parse_bool(value, flag)?);
                        }
                        _ => return Err(format!("Unknown or repeated settings flag: {flag}.")),
                    }
                    i += step;
                }
                let build_tier_patch = |tmpl: Option<String>, mdl: Option<String>| -> Option<crate::bot_agent_settings::TierPatch> {
                    let is_inherit = |s: &str| {
                        let t = s.trim();
                        t.is_empty() || t.eq_ignore_ascii_case("inherit") || t.eq_ignore_ascii_case("none")
                    };
                    match (tmpl, mdl) {
                        (None, None) => None,
                        (Some(t), None) if is_inherit(&t) => Some(crate::bot_agent_settings::TierPatch::Inherit),
                        (None, Some(m)) if is_inherit(&m) => Some(crate::bot_agent_settings::TierPatch::Inherit),
                        (Some(t), Some(m)) if is_inherit(&t) && is_inherit(&m) => {
                            Some(crate::bot_agent_settings::TierPatch::Inherit)
                        }
                        (Some(t), Some(m)) if !is_inherit(&t) && !is_inherit(&m) => {
                            Some(crate::bot_agent_settings::TierPatch::Set(crate::helpers::policy::Tier {
                                template: t.trim().to_owned(),
                                model: m.trim().to_owned(),
                            }))
                        }
                        (t, m) => Some(crate::bot_agent_settings::TierPatch::Incomplete {
                            template: t.filter(|s| !is_inherit(s)),
                            model: m.filter(|s| !is_inherit(s)),
                        }),
                    }
                };
                edit.helper_choice = build_tier_patch(helper_template, helper_model);
                edit.helper_review_choice = build_tier_patch(helper_review_template, helper_review_model);
                Ask::SettingsSet { bot: (*bot).into(), edit }
            }
            _ => {
                return Err(
                    "Use bot settings show [BOT], bot settings models [TEMPLATE], or bot settings set BOT FLAGS."
                        .into(),
                );
            }
        },
        ("bot", "inbox") => {
            const INBOX_USAGE: &str = "Use bot inbox list [--max-age-hours N] [--bot BOT], bot inbox approve KIND ID [--revision N] [--account ID] [--reason TEXT], bot inbox dismiss KIND ID [--revision N] [--reason TEXT], or bot inbox escalate vault_request|vault_proposal ID [--reason TEXT].";
            match rest {
                ["list", flags @ ..] => {
                    let mut max_age_hours = None;
                    let mut bot = None;
                    let mut i = 0;
                    while i < flags.len() {
                        let (flag, value, step) = if let Some((f, v)) = flags[i].split_once('=') {
                            (f, v, 1)
                        } else {
                            let Some(v) = flags.get(i + 1) else {
                                return Err(format!("Missing value after {}.", flags[i]));
                            };
                            (flags[i], *v, 2)
                        };
                        match flag {
                            "--max-age-hours" if max_age_hours.is_none() => {
                                max_age_hours = Some(value.parse::<u64>().map_err(|_| {
                                    "Use a non-negative integer for --max-age-hours.".to_owned()
                                })?);
                            }
                            "--bot" if bot.is_none() => {
                                if value.trim().is_empty() {
                                    return Err("Provide a non-empty value for --bot.".into());
                                }
                                bot = Some(value.to_owned());
                            }
                            _ => return Err(format!("Unknown or repeated inbox list flag: {flag}.")),
                        }
                        i += step;
                    }
                    Ask::InboxList { max_age_hours, bot }
                }
                ["approve", kind, raw_id, flags @ ..] => {
                    let item_id = id(Some(raw_id))?;
                    let mut revision = None;
                    let mut account_id = None;
                    let mut reason = None;
                    let mut i = 0;
                    while i < flags.len() {
                        let (flag, value, step) = if let Some((f, v)) = flags[i].split_once('=') {
                            (f, v, 1)
                        } else {
                            let Some(v) = flags.get(i + 1) else {
                                return Err(format!("Missing value after {}.", flags[i]));
                            };
                            (flags[i], *v, 2)
                        };
                        match flag {
                            "--revision" if revision.is_none() => {
                                revision = Some(id(Some(&value)).map_err(|_| {
                                    "Use a positive integer for --revision.".to_owned()
                                })?);
                            }
                            "--account" | "--account-id" if account_id.is_none() => {
                                if value.trim().is_empty() {
                                    return Err("Provide a non-empty value for --account.".into());
                                }
                                account_id = Some(value.to_owned());
                            }
                            "--reason" if reason.is_none() => {
                                reason = Some(value.to_owned());
                            }
                            _ => return Err(format!("Unknown or repeated inbox approve flag: {flag}.")),
                        }
                        i += step;
                    }
                    Ask::InboxApprove {
                        kind: (*kind).into(),
                        id: item_id,
                        revision,
                        account_id,
                        reason,
                    }
                }
                ["dismiss", kind, raw_id, flags @ ..] => {
                    let item_id = id(Some(raw_id))?;
                    let mut revision = None;
                    let mut reason = None;
                    let mut i = 0;
                    while i < flags.len() {
                        let (flag, value, step) = if let Some((f, v)) = flags[i].split_once('=') {
                            (f, v, 1)
                        } else {
                            let Some(v) = flags.get(i + 1) else {
                                return Err(format!("Missing value after {}.", flags[i]));
                            };
                            (flags[i], *v, 2)
                        };
                        match flag {
                            "--revision" if revision.is_none() => {
                                revision = Some(id(Some(&value)).map_err(|_| {
                                    "Use a positive integer for --revision.".to_owned()
                                })?);
                            }
                            "--reason" if reason.is_none() => {
                                reason = Some(value.to_owned());
                            }
                            _ => return Err(format!("Unknown or repeated inbox dismiss flag: {flag}.")),
                        }
                        i += step;
                    }
                    Ask::InboxDismiss {
                        kind: (*kind).into(),
                        id: item_id,
                        revision,
                        reason,
                    }
                }
                ["escalate", kind, raw_id, flags @ ..] => {
                    let reason = match flags {
                        [] => None,
                        ["--reason", reason] => Some((*reason).to_owned()),
                        [flag] if flag.starts_with("--reason=") => Some(flag["--reason=".len()..].to_owned()),
                        _ => return Err(INBOX_USAGE.into()),
                    };
                    Ask::InboxEscalate { kind: (*kind).into(), id: id(Some(raw_id))?, reason }
                }
                _ => return Err(INBOX_USAGE.into()),
            }
        }
        ("bot", "playbook") => {
            use super::playbooks::Command as Playbook;
            let (scope, words) = match rest {
                ["--bot", scope, words @ ..] => (Some((*scope).into()), words),
                words => (None, words),
            };
            let command = match words {
                ["list"] => Playbook::List,
                ["show", slug] => Playbook::Show((*slug).into()),
                ["verify", slug] => Playbook::Verify((*slug).into()),
                ["disable", slug] => Playbook::Disable((*slug).into()),
                ["enable", slug] => Playbook::Enable((*slug).into()),
                ["seed"] => Playbook::Seed,
                ["upsert", input] => {
                    let input = text(&[*input], "Provide playbook JSON.")?;
                    Playbook::Upsert(serde_json::from_str(&input).map_err(|error| format!("Invalid playbook JSON: {error}"))?)
                }
                _ => return Err("Use bot playbook [--bot BOT|*] list|show SLUG|upsert JSON_OR_-|verify SLUG|disable SLUG|enable SLUG|seed.".into()),
            };
            Ask::Playbook { scope, command }
        }
        ("bot", "delivery-read") => {
            alone(1)?;
            Ask::DeliveryRead { id: id(rest.first())? }
        }
        ("bot", "list") => {
            alone(0)?;
            Ask::List
        }
        ("bot", "job") => {
            use crate::jobs::Command;
            let command = match rest {
                ["submit", key, "-"] => return Ok(self::Command::Ask(job_submit(key, &text(&["-"], "")?)?)),
                ["--help" | "-h" | "help"] => return Ok(self::Command::Help),
                ["review", "-"] => return Ok(self::Command::Ask(Ask::JobReview {
                    command: serde_json::from_str(&text(&["-"], "")?).map_err(|_| "Use a review command JSON document.")?,
                })),
                ["review", "abandon", lineage, reason] => return Ok(self::Command::Ask(Ask::JobReview {
                    command: Box::new(crate::job_reviews::Command::Abandon { lineage: (*lineage).into(), reason: (*reason).into() }),
                })),
                ["review", "status", lineage] => return Ok(self::Command::Ask(Ask::JobReview {
                    command: Box::new(crate::job_reviews::Command::Status { lineage: (*lineage).into() }),
                })),
                ["list"] => Command::List,
                ["status", id] => Command::Status { id: (*id).into() },
                ["cancel", id] => Command::Cancel { id: (*id).into() },
                ["result", id, reference] => Command::Result { id: (*id).into(), reference: (*reference).into() },
                _ => return Err("Use bot job submit KEY -, list, status ID, cancel ID, result ID REF, review -, review status ID, or review abandon ID REASON.".into()),
            };
            Ask::Job { command: Box::new(command) }
        }
        ("bot", "trigger-quiet") => {
            const QUIET: &str = "Use bot trigger-quiet, bot trigger-quiet SECONDS, or bot trigger-quiet SECONDS MAX.";
            let number = |word: &&str| word.parse::<u64>().map_err(|_| QUIET.to_owned());
            match rest {
                [] => Ask::TriggerQuiet { seconds: None, max_seconds: None },
                [seconds] => Ask::TriggerQuiet { seconds: Some(number(seconds)?), max_seconds: None },
                [seconds, max] => Ask::TriggerQuiet { seconds: Some(number(seconds)?), max_seconds: Some(number(max)?) },
                _ => return Err(QUIET.into()),
            }
        }
        ("bot", "trigger-remote") => match rest {
            [trigger, word @ ("on" | "off")] => Ask::TriggerRemote { id: id(Some(trigger))?, on: *word == "on" },
            _ => return Err("Use bot trigger-remote ID on|off.".into()),
        },
        ("bot", "trigger-limits") => {
            const LIMITS: &str = "Use bot trigger-limits ID [--daily-cap TURNS] [--cooldown SECONDS].";
            let [trigger, words @ ..] = rest else { return Err(LIMITS.into()) };
            let (mut daily_action_cap, mut cooldown_secs) = (None, None);
            let mut words = words;
            while let [option, value, more @ ..] = words {
                let limit = match *option {
                    "--daily-cap" => &mut daily_action_cap,
                    "--cooldown" => &mut cooldown_secs,
                    _ => return Err(LIMITS.into()),
                };
                let value = value.parse::<i64>().map_err(|_| LIMITS.to_owned())?;
                if limit.replace(value).is_some() {
                    return Err(LIMITS.into());
                }
                words = more;
            }
            if !words.is_empty() {
                return Err(LIMITS.into());
            }
            let id = id(Some(trigger)).map_err(|_| LIMITS.to_owned())?;
            Ask::TriggerLimits { id, daily_action_cap, cooldown_secs }
        }
        ("bot", "fleet-note") => match rest {
            ["list"] => Ask::FleetNoteList,
            ["clear", key] => Ask::FleetNoteClear { key: (*key).into() },
            ["set", key, words @ ..] => Ask::FleetNoteSet {
                key: (*key).into(),
                text: text(words, "Write the fleet note.")?,
            },
            _ => return Err("Use bot fleet-note set KEY TEXT, clear KEY or list.".into()),
        },
        ("bot", "mission") => {
            const MISSION_USAGE: &str = "Use bot mission status, board, note TEXT, report [--value productive|blocked|no_op] JSON_OR_-, set OPTIONS, wake NAME [--focus TEXT] [--about msg:ID,board:ID,note:ID] [--cleanup], or rate NAME productive|blocked|no_op [--reason TEXT].";
            match rest {
                ["status"] => Ask::MissionStatus,
                ["board"] => Ask::MissionBoard,
                ["note", words @ ..] => Ask::MissionNote {
                    text: text(words, "Write the mission note.")?,
                },
                ["set", words @ ..] => mission_set(words, &mut text)?,
                ["wake", name, flags @ ..] => {
                    let mut cleanup = false;
                    let mut about: Vec<String> = Vec::new();
                    let mut focus_words: Option<Vec<&str>> = None;
                    let mut i = 0;
                    while i < flags.len() {
                        match flags[i] {
                            "--cleanup" => {
                                cleanup = true;
                                i += 1;
                            }
                            "--about" => {
                                let ids = flags.get(i + 1).filter(|ids| !ids.starts_with("--"));
                                let ids = ids.ok_or("Give the ids after --about, such as msg:812,board:41.")?;
                                about.extend(ids.split(',').filter(|id| !id.is_empty()).map(str::to_owned));
                                i += 2;
                            }
                            "--focus" => {
                                if focus_words.is_some() {
                                    return Err(MISSION_USAGE.into());
                                }
                                let mut collected = Vec::new();
                                i += 1;
                                while i < flags.len() && !matches!(flags[i], "--cleanup" | "--about") {
                                    collected.push(flags[i]);
                                    i += 1;
                                }
                                if collected.is_empty() {
                                    return Err("Write the targeted focus text after --focus.".into());
                                }
                                focus_words = Some(collected);
                            }
                            _ => return Err(MISSION_USAGE.into()),
                        }
                    }
                    let focus = match focus_words {
                        Some(words) => Some(text(&words, "Write the targeted focus text after --focus.")?),
                        None => None,
                    };
                    Ask::MissionWake {
                        bot: (*name).into(),
                        focus,
                        cleanup,
                        about,
                    }
                }
                ["rate", name, value, flags @ ..] => {
                    let value = value.trim().to_ascii_lowercase();
                    if !matches!(value.as_str(), "productive" | "blocked" | "no_op") {
                        return Err("Rating value must be one of: productive, blocked, no_op.".into());
                    }
                    let reason = match flags {
                        [] => None,
                        ["--reason", words @ ..] => {
                            Some(text(words, "Write the reason text after --reason.")?)
                        }
                        _ => return Err(MISSION_USAGE.into()),
                    };
                    Ask::MissionRate {
                        bot: (*name).into(),
                        value,
                        reason,
                    }
                }
                ["report", "--value", value, words @ ..] => {
                    let value = value.trim().to_ascii_lowercase();
                    if !matches!(value.as_str(), "productive" | "blocked" | "no_op") {
                        return Err("`--value` must be one of: productive, blocked, no_op.".into());
                    }
                    let raw = text(words, "Send the mission report JSON (or `-` on stdin).")?;
                    let mut parsed: serde_json::Value = serde_json::from_str(&raw)
                        .map_err(|e| format!("Invalid mission report JSON: {e}"))?;
                    let Some(obj) = parsed.as_object_mut() else {
                        return Err("Mission report must be a JSON object.".into());
                    };
                    obj.insert("value".into(), serde_json::Value::String(value));
                    Ask::MissionReport { report_json: parsed.to_string() }
                }
                ["report", words @ ..] => Ask::MissionReport {
                    report_json: text(words, "Send the mission report JSON (or `-` on stdin).")?,
                },
                _ => return Err(MISSION_USAGE.into()),
            }
        }
        ("bot", "card") => {
            const CARD: &str = "Use bot card list, bot card withdraw ID REASON, or bot card keep ID.";
            let card = |word: &&str| id(Some(word)).map_err(|_| "Give the number of the card, as in `bot card keep 12` (see `bot card list`).".to_owned());
            match rest {
                ["list"] => Ask::CardList,
                ["keep", number] => Ask::CardKeep { id: card(number)? },
                ["withdraw", number, words @ ..] => Ask::CardWithdraw {
                    id: card(number)?,
                    reason: text(words, "Say why the card no longer applies.")?,
                },
                _ => return Err(CARD.into()),
            }
        }
        ("bot", "todo") => {
            const TODO_USAGE: &str = "Use bot todo add [--eta ETA] [--active] [--parent ID] [--depends-on IDS] [--detail DETAIL] TITLE, plan -, start [--force] ID, review --reviewer NAME [--detail DETAIL] ID, done ID, fail ID REASON, dismiss ID [REASON], wait ID --for \"WHAT\" --next DATE[TIME], edit ID [--title T] [--detail D] [--eta E], or list.";
            match rest {
                ["list"] => Ask::TodoList,
                ["plan", "-"] => {
                    #[derive(Deserialize)]
                    #[serde(untagged)]
                    enum Input {
                        Object(super::todos::Plan),
                        Array(Vec<super::todos::PlanItem>),
                    }
                    let input = text(&["-"], "Send a JSON todo plan on stdin.")?;
                    let items = match serde_json::from_str(&input)
                        .map_err(|e| format!("Invalid todo plan: {e}"))?
                    {
                        Input::Object(plan) => plan.items,
                        Input::Array(items) => items,
                    };
                    Ask::TodoPlan { items }
                }
                ["start", number] => Ask::TodoStart {
                    id: todo_id(Some(number))?,
                    force: false,
                },
                ["start", "--force", number] => Ask::TodoStart {
                    id: todo_id(Some(number))?,
                    force: true,
                },
                ["review", number] => Ask::TodoReview {
                    id: todo_id(Some(number))?,
                    reviewer: None,
                    detail: None,
                },
                ["review", "--reviewer", reviewer, number] => Ask::TodoReview {
                    id: todo_id(Some(number))?,
                    reviewer: Some((*reviewer).into()),
                    detail: None,
                },
                ["review", "--detail", detail, number] => Ask::TodoReview {
                    id: todo_id(Some(number))?,
                    reviewer: None,
                    detail: Some((*detail).into()),
                },
                ["review", "--reviewer", reviewer, "--detail", detail, number]
                | ["review", "--detail", detail, "--reviewer", reviewer, number] => Ask::TodoReview {
                    id: todo_id(Some(number))?,
                    reviewer: Some((*reviewer).into()),
                    detail: Some((*detail).into()),
                },
                ["done", number] => Ask::TodoDone {
                    id: todo_id(Some(number))?,
                },
                ["dismiss", number, words @ ..] => Ask::TodoDismiss {
                    id: todo_id(Some(number))?,
                    reason: match words {
                        [] => None,
                        words => Some(text(words, "Say why the todo is dismissed.")?),
                    },
                },
                ["wait", tail @ ..] => {
                    let (id, [what, next, on]) = todo_flags(tail, ["--for", "--next", "--on"], TODO_USAGE)?;
                    Ask::TodoWait {
                        id,
                        what: what.ok_or("Say what the todo waits for with --for \"WHAT\".")?,
                        next: next.ok_or("Give the next check with --next DATE[TIME], as in --next 2031-05-04T09:00.")?,
                        on,
                    }
                }
                ["edit", tail @ ..] => {
                    let (id, [title, detail, eta]) =
                        todo_flags(tail, ["--title", "--detail", "--eta"], TODO_USAGE)?;
                    Ask::TodoEdit { id, title, detail, eta }
                }
                ["fail", number, words @ ..] => Ask::TodoFail {
                    id: todo_id(Some(number))?,
                    reason: text(words, "Say why the todo failed.")?,
                },
                ["add", tail @ ..] => {
                    let mut eta: Option<String> = None;
                    let mut active = false;
                    let mut placement = super::todos::Placement::default();
                    let mut tail = tail;
                    while let Some(first) = tail.first().copied() {
                        if first == "--" {
                            tail = &tail[1..];
                            break;
                        }
                        if first == "--active" {
                            active = true;
                            tail = &tail[1..];
                            continue;
                        }
                        if !first.starts_with("--") {
                            break;
                        }
                        let (flag, value, consumed) = match first.split_once('=') {
                            Some((flag, value)) => (flag, value, 1),
                            None => (first, *tail.get(1).ok_or(TODO_USAGE)?, 2),
                        };
                        match flag {
                            "--eta" if eta.is_none() => eta = Some(value.to_owned()),
                            "--parent" if placement.parent_id.is_none() => {
                                placement.parent_id = Some(todo_id(Some(&value))?)
                            }
                            "--depends-on" => {
                                for id in value.split(',') {
                                    placement.depends_on.push(todo_id(Some(&id.trim()))?);
                                }
                            }
                            "--detail" if placement.detail.is_none() => {
                                placement.detail = Some(value.to_owned())
                            }
                            _ => return Err(TODO_USAGE.into()),
                        }
                        tail = &tail[consumed..];
                    }
                    Ask::TodoAdd {
                        title: text(tail, "Give the todo title.")?,
                        eta,
                        active,
                        placement,
                    }
                }
                _ => return Err(TODO_USAGE.into()),
            }
        }
        ("bot", "steps") => {
            const STEPS_USAGE: &str = "Use bot steps \"SENTENCE\" STEP STEP STEP..., bot steps done|failed|skipped N [N...], bot steps current N, or bot steps - (JSON on stdin).";
            let change = match rest {
                ["-"] => serde_json::from_str(&text(&["-"], "Send the steps as JSON on stdin.")?)
                    .map_err(|e| format!("Invalid steps JSON: {e}"))?,
                [mark @ ("done" | "failed" | "skipped" | "current"), numbers @ ..] => {
                    let numbers = numbers
                        .iter()
                        .map(|n| n.trim_start_matches('#').parse::<usize>().ok().filter(|n| *n > 0))
                        .collect::<Option<Vec<_>>>()
                        .filter(|numbers| !numbers.is_empty())
                        .ok_or(STEPS_USAGE)?;
                    let mut change = crate::turn_steps::Change::default();
                    match (*mark, numbers.as_slice()) {
                        ("done", _) => change.done = numbers,
                        ("failed", _) => change.failed = numbers,
                        ("skipped", _) => change.skipped = numbers,
                        (_, [number]) => change.current = Some(*number),
                        _ => return Err(STEPS_USAGE.into()),
                    }
                    change
                }
                [intro, steps @ ..] if !steps.is_empty() => crate::turn_steps::Change {
                    intro: Some((*intro).to_owned()),
                    steps: Some(steps.iter().map(|step| (*step).to_owned()).collect()),
                    ..Default::default()
                },
                _ => return Err(STEPS_USAGE.into()),
            };
            Ask::Steps { change: Box::new(change) }
        }
        ("bot", "board") => {
            const BOARD_USAGE: &str = "Use bot board post --channel CH --sender S --summary TEXT [--account A] [--message-ref REF] [--thread-id TID] [--subject SUBJ] [--link URL] [--urgency normal|urgent] [--suggested BOT,...] (or post -), list [--state open|claimed|closed|all] [--channel CH] [--limit N], claim ID, release ID [--reason TEXT], close ID [--no-action] [--reason TEXT], suggest ID BOT,..., mode [off|beside|only], compare [HOURS], route list, route remove ID, or route add - (JSON on stdin).";
            let board_id = |word: Option<&&str>| -> Result<i64, String> {
                word.and_then(|w| w.trim_start_matches('#').parse::<i64>().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| "Give a positive board entry id, e.g. `bot board claim 12`.".to_owned())
            };
            match rest {
                ["post", "-"] => {
                    let raw = text(&["-"], "Send a JSON board post request on stdin.")?;
                    let request: super::board::PostRequest = serde_json::from_str(&raw)
                        .map_err(|e| format!("Invalid board post JSON: {e}"))?;
                    Ask::BoardPost { request: Box::new(request) }
                }
                ["post", tail @ ..] => {
                    let mut channel = None;
                    let mut account = String::new();
                    let mut message_ref = String::new();
                    let mut thread_id = String::new();
                    let mut sender = None;
                    let mut subject = String::new();
                    let mut summary = None;
                    let mut link = String::new();
                    let mut urgency = "normal".to_owned();
                    let mut suggested_bots: Vec<String> = Vec::new();
                    let mut i = 0;
                    while i < tail.len() {
                        let flag = tail[i];
                        let (key, val, step) = match flag.split_once('=') {
                            Some((k, v)) => (k, v, 1),
                            None => (flag, *tail.get(i + 1).ok_or(BOARD_USAGE)?, 2),
                        };
                        match key {
                            "--channel" if channel.is_none() => channel = Some(val.to_owned()),
                            "--account" => account = val.to_owned(),
                            "--message-ref" => message_ref = val.to_owned(),
                            "--thread-id" => thread_id = val.to_owned(),
                            "--sender" if sender.is_none() => sender = Some(val.to_owned()),
                            "--subject" => subject = val.to_owned(),
                            "--summary" if summary.is_none() => summary = Some(val.to_owned()),
                            "--link" => link = val.to_owned(),
                            "--urgency" => urgency = val.to_owned(),
                            "--suggested" => {
                                for bot_name in val.split(',') {
                                    let b = bot_name.trim();
                                    if !b.is_empty() {
                                        suggested_bots.push(b.to_owned());
                                    }
                                }
                            }
                            _ => return Err(BOARD_USAGE.into()),
                        }
                        i += step;
                    }
                    Ask::BoardPost {
                        request: Box::new(super::board::PostRequest {
                            channel: channel.ok_or("Provide --channel.")?,
                            account,
                            message_ref,
                            thread_id,
                            sender: sender.ok_or("Provide --sender.")?,
                            subject,
                            summary: summary.ok_or("Provide --summary.")?,
                            link,
                            urgency,
                            suggested_bots,
                            private: false,
                        }),
                    }
                }
                ["list", tail @ ..] => {
                    let mut filter = super::board::ListFilter::default();
                    let mut i = 0;
                    while i < tail.len() {
                        let flag = tail[i];
                        let (key, val, step) = match flag.split_once('=') {
                            Some((k, v)) => (k, v, 1),
                            None => (flag, *tail.get(i + 1).ok_or(BOARD_USAGE)?, 2),
                        };
                        match key {
                            "--state" if filter.state.is_none() => filter.state = Some(val.to_owned()),
                            "--channel" if filter.channel.is_none() => filter.channel = Some(val.to_owned()),
                            "--bot" if filter.bot.is_none() => filter.bot = Some(val.to_owned()),
                            "--query" if filter.query.is_none() => filter.query = Some(val.to_owned()),
                            "--reserved" => filter.reserved = val == "yes",
                            "--limit" if filter.limit.is_none() => {
                                let n = val.parse::<usize>().ok().filter(|n| *n > 0)
                                    .ok_or("--limit must be a positive integer.")?;
                                filter.limit = Some(n);
                            }
                            _ => return Err(BOARD_USAGE.into()),
                        }
                        i += step;
                    }
                    Ask::BoardList { filter }
                }
                ["claim", number] => Ask::BoardClaim { id: board_id(Some(number))? },
                ["release", number, tail @ ..] => {
                    let reason = match tail {
                        [] => None,
                        ["--reason", words @ ..] => Some(text(words, "Write the reason after --reason.")?),
                        _ => return Err(BOARD_USAGE.into()),
                    };
                    Ask::BoardRelease { id: board_id(Some(number))?, reason }
                }
                ["mode"] => Ask::BoardMode { mode: None },
                ["mode", mode] => Ask::BoardMode { mode: Some((*mode).to_owned()) },
                ["compare"] => Ask::BoardCompare { hours: 24 },
                ["compare", hours] => Ask::BoardCompare {
                    hours: hours.parse().ok().filter(|n| *n > 0).ok_or(BOARD_USAGE)?,
                },
                ["suggest", number, bots] => Ask::BoardSuggest {
                    id: board_id(Some(number))?,
                    bots: bots.split(',').map(str::trim).filter(|b| !b.is_empty()).map(str::to_owned).collect(),
                },
                ["route", "list"] => Ask::BoardRouteList,
                ["route", "remove", number] => Ask::BoardRouteRemove { id: board_id(Some(number))? },
                ["route", "add", "-"] => {
                    let raw = text(&["-"], "Send a JSON route on stdin.")?;
                    Ask::BoardRouteAdd {
                        request: Box::new(serde_json::from_str(&raw).map_err(|e| format!("Invalid route JSON: {e}"))?),
                    }
                }
                ["close", number, tail @ ..] => {
                    let (outcome, tail) = match tail {
                        ["--no-action", tail @ ..] => (Some("no_action".to_owned()), tail),
                        tail => (None, tail),
                    };
                    let reason = match tail {
                        [] => None,
                        ["--reason", words @ ..] => Some(text(words, "Write the reason after --reason.")?),
                        _ => return Err(BOARD_USAGE.into()),
                    };
                    Ask::BoardClose { id: board_id(Some(number))?, reason, outcome }
                }
                _ => return Err(BOARD_USAGE.into()),
            }
        }
        ("bot", "wait") => {
            const WAIT_USAGE: &str = "Use bot wait register [--sender S] [--company C] [--order-or-thread REF] [--topic T] [--expires-days N] (or register -).";
            match rest {
                ["register", "-"] => {
                    let raw = text(&["-"], "Send a JSON wait request on stdin.")?;
                    let request: super::board::WaitRequest = serde_json::from_str(&raw)
                        .map_err(|e| format!("Invalid wait JSON: {e}"))?;
                    Ask::WaitRegister { request: Box::new(request) }
                }
                ["register", tail @ ..] => {
                    let mut req = super::board::WaitRequest::default();
                    let mut i = 0;
                    while i < tail.len() {
                        let flag = tail[i];
                        let (key, val, step) = match flag.split_once('=') {
                            Some((k, v)) => (k, v, 1),
                            None => (flag, *tail.get(i + 1).ok_or(WAIT_USAGE)?, 2),
                        };
                        match key {
                            "--sender" => req.sender = val.to_owned(),
                            "--company" => req.company = val.to_owned(),
                            "--order-or-thread" => req.order_or_thread = val.to_owned(),
                            "--topic" => req.topic = val.to_owned(),
                            "--expires-days" if req.expires_in_days.is_none() => {
                                let d = val.parse::<u64>().ok().filter(|n| *n > 0)
                                    .ok_or("--expires-days must be a positive integer.")?;
                                req.expires_in_days = Some(d);
                            }
                            _ => return Err(WAIT_USAGE.into()),
                        }
                        i += step;
                    }
                    Ask::WaitRegister { request: Box::new(req) }
                }
                _ => return Err(WAIT_USAGE.into()),
            }
        }
        ("bot", "completion") => {
            let event_id = |id: &str| {
                super::completions::valid_id(id)
                    .then(|| id.to_owned())
                    .ok_or_else(|| "Use a completion ID in JOB:ATTEMPT form.".to_owned())
            };
            match rest {
                ["inbox"] => Ask::CompletionInbox { id: None },
                ["inbox", id] => Ask::CompletionInbox { id: Some(event_id(id)?) },
                ["ack", id] => Ask::CompletionAck { id: event_id(id)? },
                _ => return Err("Use bot completion inbox [ID] or bot completion ack ID.".into()),
            }
        }
        ("bot", "park") => {
            use crate::{fleet_policy::principals::{Signed, Target}, parks::{Command, ParkRef}};
            let command = match rest {
                ["file", id, "-"] => Command::File {
                    id: (*id).into(),
                    manifest: serde_json::from_str(&text(&["-"], "")?).map_err(|_| "Use a park manifest JSON.")?,
                },
                ["status", id] => Command::Status { id: (*id).into() },
                [verb @ ("judge" | "backstop"), "-"] => {
                    let signed: Signed = serde_json::from_str(&text(&["-"], "")?).map_err(|_| "Use a signed park decision JSON.")?;
                    let Target::Park { park, .. } = &signed.envelope.target else {
                        return Err("The signed decision must name a park.".into());
                    };
                    let park = ParkRef { id: park.id.clone(), manifest_digest: park.manifest_digest.clone() };
                    if *verb == "judge" { Command::Judge { park, signed } }
                    else { Command::Backstop { park, signed } }
                }
                _ => return Err("Use bot park file ID -, status ID, judge -, or backstop -.".into()),
            };
            Ask::Park { command: Box::new(command) }
        }
        ("bot", kind @ ("ask" | "tell" | "handoff" | "hand-off")) => {
            let mut options = TellOptions::default();
            let mut rest = rest;
            let mut everyone = false;
            while kind == "tell" && rest.first().is_some_and(|s| s.starts_with("--")) {
                match rest {
                    ["--fyi", tail @ ..] => { options.informational = true; rest = tail; }
                    ["--alert" | "--wake" | "--urgent", tail @ ..] => { options.alert = true; rest = tail; }
                    ["--all", tail @ ..] => { everyone = true; rest = tail; }
                    ["--event-id", key, tail @ ..] if options.event_id.is_none() => {
                        options.event_id = Some((*key).into());
                        rest = tail;
                    }
                    ["--", tail @ ..] => { rest = tail; break; }
                    _ => return Err(format!("Invalid tell options.\n{USAGE}")),
                }
            }
            options.validate()?;
            let to = if everyone {
                "*"
            } else {
                rest.first().ok_or_else(|| format!("Name the bot to write to.\n{USAGE}"))?
            };
            let words = if everyone { rest } else { &rest[1..] };
            Ask::Send {
                options,
                kind: kind.replace('-', ""),
                to: to.to_owned(),
                text: text(words, "Write what to send.")?,
            }
        }
        ("bot", "browser") => match rest {
            ["give", name] => Ask::Browser { to: Some((*name).to_owned()) },
            ["take"] => Ask::Browser { to: None },
            _ => return Err("Use bot browser give NAME or bot browser take. Quote a NAME of several words.".into()),
        },
        ("bot", "reply" | "report" | "answer") => Ask::Reply {
            id: id(rest.first())?,
            text: text(&rest[1..], "Write the answer.")?,
        },
        ("bot", "final-status") => Ask::FinalStatus {
            id: id(rest.first()).map_err(|_| "Give a message number from the capped exchange.")?,
            text: text(&rest[1..], "Summarize the outcome and anything still open.")?,
        },
        ("bot", "accept") => {
            alone(1)?;
            Ask::Accept {
                id: id(rest.first())?,
            }
        }
        ("bot", "decline" | "refuse") => Ask::Decline {
            id: id(rest.first())?,
            reason: text(&rest[1..], "Say why you decline.")?,
        },
        ("checkin", "list") => {
            alone(0)?;
            Ask::Checkins
        }
        ("checkin", "cancel") => {
            alone(1)?;
            Ask::CancelCheckin {
                id: id(rest.first())?,
            }
        }
        ("checkin", "ci" | "in" | "at" | "every") => {
            let (when, used) = when(&words)?;
            Ask::Checkin {
                when,
                what: text(&words[used..], "Say what to come back to.")?,
            }
        }
        ("promise", "list") => {
            alone(0)?;
            Ask::Promises
        }
        ("promise", "done") => Ask::PromiseDone {
            id: id(rest.first())?,
            note: (rest.len() > 1).then(|| rest[1..].join(" ")),
        },
        ("promise", "add") => {
            const BY: &str = "Say by when: promise add --by 30m WHAT, or --by 17:30.";
            // `--by 30m`, `--by=17:30`, and `--by 30 minutes`.
            let at = rest
                .iter()
                .position(|word| *word == "--by" || word.starts_with("--by="))
                .ok_or(BY)?;
            let (mut value, mut used): (Vec<&str>, usize) = match rest[at].strip_prefix("--by=") {
                Some(value) => (vec![value], 1),
                None => (vec![*rest.get(at + 1).ok_or(BY)?], 2),
            };
            if value[0].bytes().all(|byte| byte.is_ascii_digit())
                && let Some(unit) = rest.get(at + used)
                && duration(&format!("{}{unit}", value[0])).is_some()
            {
                value.push(*unit);
                used += 1;
            }
            let (timezone, zone_used) = pinned_zone(rest.get(at + used))?;
            let joined = value.concat();
            let by = duration(&joined)
                .filter(|_| timezone.is_none())
                .map(|seconds| When::In { seconds })
                .or_else(|| {
                    clock(&joined).map(|(hour, minute)| When::At {
                        hour,
                        minute,
                        timezone,
                    })
                })
                .ok_or(BY)?;
            let what: Vec<&str> = rest[..at]
                .iter()
                .chain(&rest[at + used + zone_used..])
                .copied()
                .collect();
            Ask::Promise {
                by,
                what: text(&what, "Say what you promise.")?,
            }
        }
        (_, other) => {
            return Err(format!(
                "Unknown {family} command {:?}.\n{USAGE}",
                other.chars().take(40).collect::<String>()
            ));
        }
    };
    Ok(Command::Ask(ask))
}

/// The road to the workspace speaks of helpers when it fails (`helpers::cli`). The same failures, said for bots.
pub(crate) fn worded(error: String) -> String {
    let error = error.replacen(crate::helpers::UNREGISTERED, NOT_A_BOT, 1);
    match error.as_str() {
        road::OFFLINE => OFFLINE.into(),
        road::BLOCKED => BLOCKED.into(),
        road::SILENT => SILENT.into(),
        road::TOO_LONG => TOO_LONG.into(),
        _ => error,
    }
}

/// The main bot's decision on a Vault request, which goes over the Vault's own socket with this session's signed
/// credential. `None`: something else.
pub(crate) fn vault_decision(ask: &Ask) -> Option<Result<String, String>> {
    use crate::vault::Verdict;
    let (verdict, kind, id, reason) = match ask {
        Ask::InboxApprove { kind, id, reason, .. } => (Verdict::Approve, kind, id, reason),
        Ask::InboxDismiss { kind, id, reason, .. } => (Verdict::Dismiss, kind, id, reason),
        Ask::InboxEscalate { kind, id, reason } => (Verdict::Escalate, kind, id, reason),
        _ => return None,
    };
    let kind = super::inbox::normalize_kind(kind);
    crate::vault::is_request_kind(&kind)
        .then(|| crate::vault::decide_request(verdict, &kind, *id, reason.as_deref()))
}

/// `family` is `bot`, `checkin` or `promise`.
fn person_guidance(ask: &Ask) -> Option<Result<String, String>> {
    let breaker = matches!(ask, Ask::Breaker { .. });
    if std::env::var_os("SWARMHUB_LAUNCH_KEY").is_some() && breaker {
        return Some(Err("Breaker inspection requires the operator's workspace credentials.".into()));
    }
    if std::env::var_os("SWARMHUB_LAUNCH_KEY").is_some()
        || !matches!(
            ask,
            Ask::PolicyShow { .. }
                | Ask::PolicySet { .. }
                | Ask::RightsShow { .. }
                | Ask::RightsSet { .. }
                | Ask::SettingsShow { .. }
                | Ask::SettingsModels { .. }
                | Ask::SettingsSet { .. }
                | Ask::Playbook { .. }
                | Ask::Breaker { .. }
        )
    {
        return None;
    }
    let token = match std::env::var(crate::TOKEN_ENV) {
        Ok(token) => token,
        Err(_) if breaker => return Some(Err(format!("Set {} to the operator's workspace token.", crate::TOKEN_ENV))),
        Err(_) => return None,
    };
    Some((|| {
        let port = std::env::var("SWARMHUB_PORT").unwrap_or_else(|_| "8787".into())
            .parse::<u16>().map_err(|_| "SWARMHUB_PORT must be a port number.")?;
        let origin = format!("http://127.0.0.1:{port}");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()
            .map_err(|_| "Could not start the workspace client.")?;
        runtime.block_on(async {
            let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10)).build().map_err(|_| "Could not start the workspace client.")?;
            let response = client.post(format!("{origin}/api/bot-guidance"))
                .header(reqwest::header::ORIGIN, &origin)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .bearer_auth(token)
                .body(serde_json::to_string(ask).expect("guidance command serializes"))
                .send().await
                .map_err(|_| "Could not reach the workspace.")?;
            if !response.status().is_success() {
                return Err(format!("Workspace returned HTTP {}.", response.status()));
            }
            let bytes = response.bytes().await.map_err(|_| "Could not read the workspace response.")?;
            serde_json::from_slice::<Result<String, String>>(&bytes).map_err(|_| "Could not read the workspace response.")?
        })
    })())
}

pub(crate) fn run(family: &str) -> ! {
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(2)
        .map(|arg| arg.into_string())
        .collect();
    let command = args
        .map_err(|_| "Use UTF-8 text for this command.".to_owned())
        .and_then(|args| {
            parse(family, &args, || {
                crate::agent::read_input(TEXT_BYTES)
                    .map_err(|_| "Could not read the text on standard input.".into())
            })
        });
    let ask = match command {
        Ok(Command::Help) => {
            println!("{USAGE}");
            std::process::exit(0)
        }
        Ok(Command::Ask(ask)) => ask,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2)
        }
    };
    if let Some(result) = vault_decision(&ask).or_else(|| person_guidance(&ask)) {
        match result {
            Ok(text) => { println!("{text}"); std::process::exit(0); }
            Err(error) => { eprintln!("{error}"); std::process::exit(1); }
        }
    }
    let advisory = payload_advisory_for_ask(&ask);
    match road::ask(Action::Bot(ask), PATIENCE) {
        Ok(said) => {
            if let Some(hint) = advisory {
                eprintln!("{hint}");
            }
            println!("{}", said.text);
            std::process::exit(0)
        }
        Err(error) => {
            eprintln!("{}", worded(error));
            std::process::exit(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(family: &str, line: &str) -> Result<Command, String> {
        let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
        parse(family, &args, || Ok("from stdin".into()))
    }

    fn ask(family: &str, line: &str) -> Ask {
        match parsed(family, line) {
            Ok(Command::Ask(ask)) => ask,
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn circuit_breaker_cli_parses_inspection_and_positive_limits() {
        use super::super::circuit_breaker::Command as Breaker;
        assert_eq!(ask("bot", "breaker status"), Ask::Breaker { command: Breaker::Status });
        assert_eq!(ask("bot", "breaker shadow-log"), Ask::Breaker { command: Breaker::ShadowLog { limit: 50 } });
        assert_eq!(ask("bot", "breaker shadow-log --limit 7"), Ask::Breaker { command: Breaker::ShadowLog { limit: 7 } });
        assert!(parsed("bot", "breaker shadow-log --limit 0").is_err());
        assert!(parsed("bot", "breaker status --limit 2").is_err());
    }

    #[test]
    fn guidance_cli_round_trip() {
        assert_eq!(ask("bot", "policy show"), Ask::PolicyShow { bot: None });
        let policy = ask("bot", "policy set RunStage --internal-spend-cap 1.00 --ephemeral-tokens true --deploy ovh,mini-m4");
        let playbook = ask("bot", "playbook --bot * verify browser-box-sign-in");
        assert!(matches!(playbook, Ask::Playbook { scope: Some(ref scope), .. } if scope == "*"));
        let upsert_always = parse(
            "bot",
            &[
                "playbook".into(),
                "upsert".into(),
                r#"{"slug":"standing","title":"Standing","triggers":{"always":true},"body_md":"Steps"}"#.into(),
            ],
            || unreachable!(),
        ).unwrap();
        let Command::Ask(upsert_always) = upsert_always else { panic!("expected ask") };
        for command in [policy, playbook, upsert_always] {
            assert_eq!(serde_json::from_str::<Ask>(&serde_json::to_string(&command).unwrap()).unwrap(), command);
        }
        assert!(parsed("bot", "policy set RunStage --hard-brakes none").is_err());
        assert!(parsed("bot", "policy set RunStage --ephemeral-tokens maybe").is_err());
    }

    #[test]
    fn gapplan_03_unit_reads_owner_completion_commands() {
        assert_eq!(ask("bot", "completion inbox"), Ask::CompletionInbox { id: None });
        assert_eq!(ask("bot", "completion inbox job-abcd:2"),
            Ask::CompletionInbox { id: Some("job-abcd:2".into()) });
        assert_eq!(ask("bot", "completion ack job-abcd:2"),
            Ask::CompletionAck { id: "job-abcd:2".into() });
        for line in ["completion ack", "completion ack job:0", "completion ack ../job:1",
                     "completion inbox job:1 extra"] {
            assert!(parsed("bot", line).is_err(), "{line}");
        }
    }

    #[test]
    fn final_status_cli_requires_a_message_and_an_explicit_summary() {
        assert_eq!(ask("bot", "final-status #8 -"), Ask::FinalStatus {
            id: 8, text: "from stdin".into(),
        });
        for line in ["final-status", "final-status 0 summary", "final-status 8"] {
            assert!(parsed("bot", line).is_err(), "{line}");
        }
        for extra in ["work", "from", "to"] {
            let mut request = serde_json::json!({"op":"final_status","id":8,"text":"done"});
            request[extra] = "another".into();
            assert!(serde_json::from_value::<Ask>(request).is_err());
        }
    }

    #[test]
    fn tell_flags() {
        let Ask::Send { options, .. } = ask("bot", "tell --event-id build:1 --fyi B ready") else { panic!() };
        assert!(options.informational && !options.alert);
        assert_eq!(options.event_id.as_deref(), Some("build:1"));
        assert!(matches!(ask("bot", "tell --alert B help"), Ask::Send { options, .. } if options.alert));
        assert!(matches!(ask("bot", "tell --all standup moved"), Ask::Send { to, text, .. } if to == "*" && text == "standup moved"));
        for line in ["tell --alert --fyi B x", "tell --event-id key B x",
                     "tell --fyi --event-id bad/key B x", "tell --fyi --event-id"] {
            assert!(parsed("bot", line).is_err());
        }
    }

    #[test]
    fn reads_the_card_commands() {
        assert_eq!(ask("bot", "card list"), Ask::CardList);
        assert_eq!(ask("bot", "card keep #12"), Ask::CardKeep { id: 12 });
        assert_eq!(ask("bot", "card withdraw 12 0.8.154 shipped"), Ask::CardWithdraw { id: 12, reason: "0.8.154 shipped".into() });
        for line in ["card", "card withdraw 12", "card keep", "card keep x", "card list 3", "card drop 12"] {
            assert!(parsed("bot", line).is_err(), "{line}");
        }
        assert!(USAGE.contains("bot card withdraw ID REASON") && USAGE.contains("bot card keep ID"));
    }

    #[test]
    fn reads_who_gets_the_browser() {
        assert_eq!(ask("bot", "browser give Shop"), Ask::Browser { to: Some("Shop".into()) });
        assert_eq!(ask("bot", "browser take"), Ask::Browser { to: None });
        for line in ["browser", "browser give", "browser take Shop", "browser give A B"] {
            assert!(parsed("bot", line).is_err(), "{line}");
        }
        assert!(USAGE.contains("bot browser give NAME") && USAGE.contains("bot browser take"));
    }

    #[test]
    fn reads_bot_create_command() {
        let args = [
            "create",
            "JetClerk",
            "--instructions",
            "Track flights.",
            "--autonomy",
            "full",
            "--document-read-only",
        ]
        .map(str::to_owned);
        let Command::Ask(Ask::Create { request }) =
            parse("bot", &args, || unreachable!()).unwrap()
        else {
            panic!("expected Ask::Create");
        };
        assert_eq!(request.name, "JetClerk");
        assert_eq!(request.instructions, "Track flights.");
        assert_eq!(request.autonomy, Some(crate::bot_agent_settings::Autonomy::Full));
        assert!(request.document_read_only);
        assert!(USAGE.contains("bot create NAME --instructions TEXT"));
    }

    #[test]
    fn reads_the_messages_between_bots() {
        assert_eq!(ask("bot", "list"), Ask::List);
        assert_eq!(
            ask("bot", "ask Infra Which port does staging use?"),
            Ask::Send {
                options: Default::default(),
                kind: "ask".into(),
                to: "Infra".into(),
                text: "Which port does staging use?".into()
            }
        );
        // A name of several words is one argument, as a shell passes a quoted one.
        let args = ["tell", "Infra Bot", "Standup moved."].map(str::to_owned);
        assert_eq!(
            parse("bot", &args, || unreachable!()),
            Ok(Command::Ask(Ask::Send {
                options: Default::default(),
                kind: "tell".into(),
                to: "Infra Bot".into(),
                text: "Standup moved.".into()
            }))
        );
        for line in ["handoff Infra -", "hand-off Infra -"] {
            assert_eq!(
                ask("bot", line),
                Ask::Send {
                    options: Default::default(),
                    kind: "handoff".into(),
                    to: "Infra".into(),
                    text: "from stdin".into()
                }
            );
        }
        assert_eq!(
            ask("bot", "reply #12 It is 5432."),
            Ask::Reply {
                id: 12,
                text: "It is 5432.".into()
            }
        );
        assert_eq!(ask("bot", "accept 14"), Ask::Accept { id: 14 });
        assert_eq!(
            ask("bot", "decline 14 Not my area."),
            Ask::Decline {
                id: 14,
                reason: "Not my area.".into()
            }
        );
        for refused in [
            "ask",
            "ask Infra",
            "reply",
            "reply twelve Yes",
            "reply 12",
            "accept",
            "accept 14 gladly",
            "decline 14",
            "list all",
            "message Infra Hi",
        ] {
            assert!(parsed("bot", refused).is_err(), "{refused}");
        }
        assert_eq!(parse("bot", &[], || unreachable!()), Ok(Command::Help));
        let quiet = |words: &[&str]| parse("bot", &words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>(), || unreachable!());
        assert_eq!(quiet(&["trigger-quiet"]), Ok(Command::Ask(Ask::TriggerQuiet { seconds: None, max_seconds: None })));
        assert_eq!(quiet(&["trigger-quiet", "300"]), Ok(Command::Ask(Ask::TriggerQuiet { seconds: Some(300), max_seconds: None })));
        assert_eq!(quiet(&["trigger-quiet", "60", "900"]), Ok(Command::Ask(Ask::TriggerQuiet { seconds: Some(60), max_seconds: Some(900) })));
        assert!(quiet(&["trigger-quiet", "two"]).is_err());
        assert_eq!(ask("bot", "trigger-remote 7 on"), Ask::TriggerRemote { id: 7, on: true });
        assert_eq!(ask("bot", "trigger-remote #7 off"), Ask::TriggerRemote { id: 7, on: false });
        for refused in ["trigger-remote", "trigger-remote 7", "trigger-remote 7 yes", "trigger-remote x on", "trigger-remote 7 on now"] {
            assert!(parsed("bot", refused).is_err(), "{refused}");
        }
        let limits = |daily_action_cap, cooldown_secs| Ask::TriggerLimits { id: 38, daily_action_cap, cooldown_secs };
        assert_eq!(ask("bot", "trigger-limits 38"), limits(None, None));
        assert_eq!(ask("bot", "trigger-limits #38 --daily-cap 60"), limits(Some(60), None));
        assert_eq!(ask("bot", "trigger-limits 38 --cooldown 0 --daily-cap 60"), limits(Some(60), Some(0)));
        // Out of bounds is the workspace's to refuse, with the reason; what is no number is refused here.
        assert_eq!(ask("bot", "trigger-limits 38 --daily-cap -1"), limits(Some(-1), None));
        for refused in [
            "trigger-limits", "trigger-limits x", "trigger-limits 38 60", "trigger-limits 38 --daily-cap",
            "trigger-limits 38 --daily-cap many", "trigger-limits 38 --daily-cap 1.5", "trigger-limits 38 --poll 60",
            "trigger-limits 38 --daily-cap 60 --daily-cap 70", "trigger-limits --daily-cap 60",
        ] {
            assert!(parsed("bot", refused).is_err(), "{refused}");
        }
        assert_eq!(parsed("bot", "--help"), Ok(Command::Help));
        // The command has no place for a sender: who asks is the launch that runs it.
        assert!(
            serde_json::from_str::<Ask>(
                r#"{"op":"send","kind":"ask","to":"A","text":"x","from":"B"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn reads_when_a_check_in_fires() {
        let checkin = |line: &str| match ask("checkin", line) {
            Ask::Checkin { when, what } => (when, what),
            other => panic!("{line}: {other:?}"),
        };
        assert_eq!(
            checkin("in 30m Check the deploy."),
            (When::In { seconds: 1_800 }, "Check the deploy.".into())
        );
        assert_eq!(
            checkin("in 30 minutes Check the deploy."),
            (When::In { seconds: 1_800 }, "Check the deploy.".into())
        );
        assert_eq!(
            checkin("at 17:30 Look at the queue"),
            (
                When::At {
                    hour: 17,
                    minute: 30,
                    timezone: None
                },
                "Look at the queue".into()
            )
        );
        assert_eq!(
            checkin("at 17:30 --timezone=Asia/Bangkok Look at the queue"),
            (
                When::At {
                    hour: 17,
                    minute: 30,
                    timezone: Some(chrono_tz::Asia::Bangkok)
                },
                "Look at the queue".into()
            )
        );
        assert_eq!(
            checkin("every 2h Look at the queue"),
            (When::Every { seconds: 7_200 }, "Look at the queue".into())
        );
        assert_eq!(
            checkin("every weekday at 9 Read the overnight alerts"),
            (
                When::Daily {
                    hour: 9,
                    minute: 0,
                    weekdays: true,
                    timezone: None
                },
                "Read the overnight alerts".into()
            )
        );
        assert_eq!(
            checkin("every day at 9:15pm -"),
            (
                When::Daily {
                    hour: 21,
                    minute: 15,
                    weekdays: false,
                    timezone: None
                },
                "from stdin".into()
            )
        );
        assert_eq!(ask("checkin", "list"), Ask::Checkins);
        assert_eq!(ask("checkin", "cancel #3"), Ask::CancelCheckin { id: 3 });
        for refused in [
            "in soon Check",
            "in 30m",
            "at 25:00 Check",
            "at 17:30 --timezone=Mars/Olympus Check",
            "at noon Check",
            "every Check it",
            "every weekday Check",
            "cancel",
            "tomorrow Check",
        ] {
            assert!(parsed("checkin", refused).is_err(), "{refused}");
        }
        assert_eq!(
            [
                duration("90s"),
                duration("2hours"),
                duration("1d"),
                duration("0m"),
                duration("m")
            ],
            [Some(90), Some(7_200), Some(86_400), None, None]
        );
        assert_eq!(
            [
                clock("9"),
                clock("12am"),
                clock("12pm"),
                clock("5pm"),
                clock("23:59"),
                clock("24:00"),
                clock("13pm"),
                clock("9:60")
            ],
            [
                Some((9, 0)),
                Some((0, 0)),
                Some((12, 0)),
                Some((17, 0)),
                Some((23, 59)),
                None,
                None,
                None
            ]
        );
    }

    #[test]
    fn reads_promises() {
        assert_eq!(
            ask("promise", "add --by 30m Send the weekly report"),
            Ask::Promise {
                by: When::In { seconds: 1_800 },
                what: "Send the weekly report".into()
            }
        );
        assert_eq!(
            ask("promise", "add Send the report --by=17:30"),
            Ask::Promise {
                by: When::At {
                    hour: 17,
                    minute: 30,
                    timezone: None
                },
                what: "Send the report".into()
            }
        );
        assert_eq!(
            ask("promise", "add --by 2 hours Send the report"),
            Ask::Promise {
                by: When::In { seconds: 7_200 },
                what: "Send the report".into()
            }
        );
        assert_eq!(
            ask("promise", "done 3"),
            Ask::PromiseDone { id: 3, note: None }
        );
        assert_eq!(
            ask("promise", "done 3 Sent to the list."),
            Ask::PromiseDone {
                id: 3,
                note: Some("Sent to the list.".into())
            }
        );
        assert_eq!(
            ask(
                "promise",
                "add Send the report --by=17:30 --timezone=Asia/Bangkok"
            ),
            Ask::Promise {
                by: When::At {
                    hour: 17,
                    minute: 30,
                    timezone: Some(chrono_tz::Asia::Bangkok)
                },
                what: "Send the report".into(),
            }
        );
        assert_eq!(ask("promise", "list"), Ask::Promises);
        for refused in [
            "add Send it",
            "add --by soon Send it",
            "add --by 30m",
            "done",
            "keep 3",
        ] {
            assert!(parsed("promise", refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn parses_waterfall_todo_cli_flags_and_both_stdin_shapes() {
        let flags = [
            "todo",
            "add",
            "--parent",
            "2",
            "--depends-on",
            "3,4",
            "--detail",
            "Director notes",
            "Child",
        ].map(str::to_owned);
        let Command::Ask(Ask::TodoAdd {
            title, placement, ..
        }) = parse("bot", &flags, || unreachable!()).unwrap()
        else {
            panic!("expected add");
        };
        assert_eq!(title, "Child");
        assert_eq!(placement.parent_id, Some(2));
        assert_eq!(placement.depends_on, [3, 4]);
        assert_eq!(placement.detail.as_deref(), Some("Director notes"));
        assert_eq!(
            ask("bot", "todo start --force 4"),
            Ask::TodoStart { id: 4, force: true }
        );
        assert_eq!(
            ask("bot", "todo review --reviewer Jarvis --detail check 4"),
            Ask::TodoReview {
                id: 4,
                reviewer: Some("Jarvis".into()),
                detail: Some("check".into()),
            }
        );
        assert_eq!(
            ask("bot", "todo review --detail approved? 4"),
            Ask::TodoReview {
                id: 4,
                reviewer: None,
                detail: Some("approved?".into())
            }
        );
        for input in [r#"[{"title":"Scene"}]"#, r#"{"items":[{"title":"Scene"}]}"#] {
            let args = ["todo", "plan", "-"].map(str::to_owned);
            let Command::Ask(Ask::TodoPlan { items }) =
                parse("bot", &args, || Ok(input.into())).unwrap()
            else {
                panic!("expected plan");
            };
            assert_eq!(items[0].title, "Scene");
        }
    }

    #[test]
    fn reads_bot_todo_commands() {
        assert_eq!(
            ask("bot", "todo add Ship zero-token queue"),
            Ask::TodoAdd {
                title: "Ship zero-token queue".into(),
                eta: None,
                active: false,
                placement: Default::default(),
            }
        );
        assert_eq!(
            ask("bot", "todo add --eta 10m --active Run mini-m4 build"),
            Ask::TodoAdd {
                title: "Run mini-m4 build".into(),
                eta: Some("10m".into()),
                active: true,
                placement: Default::default(),
            }
        );
        assert_eq!(
            ask("bot", "todo add --eta=~20m -"),
            Ask::TodoAdd {
                title: "from stdin".into(),
                eta: Some("~20m".into()),
                active: false,
                placement: Default::default(),
            }
        );
        assert_eq!(
            ask("bot", "todo start 4"),
            Ask::TodoStart {
                id: 4,
                force: false
            }
        );
        assert_eq!(ask("bot", "todo done #todo-4"), Ask::TodoDone { id: 4 });
        assert_eq!(ask("bot", "todo dismiss #4"), Ask::TodoDismiss { id: 4, reason: None });
        assert_eq!(
            ask("bot", "todo dismiss 4 The person dropped it"),
            Ask::TodoDismiss { id: 4, reason: Some("The person dropped it".into()) }
        );
        let words = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        let waits = Ask::TodoWait { id: 4, what: "Alice's answer".into(), next: "2031-05-04T09:00".into(), on: None };
        for given in [
            &["todo", "wait", "#todo-4", "--for", "Alice's answer", "--next", "2031-05-04T09:00"][..],
            &["todo", "wait", "--next=2031-05-04T09:00", "--for=Alice's answer", "4"][..],
        ] {
            let Command::Ask(got) = parse("bot", &words(given), || unreachable!()).unwrap() else { panic!("not an ask") };
            assert_eq!(got, waits);
        }
        let given = words(&["todo", "edit", "4", "--title", "New words", "--eta", ""]);
        let Command::Ask(got) = parse("bot", &given, || unreachable!()).unwrap() else { panic!("not an ask") };
        assert_eq!(
            got,
            Ask::TodoEdit { id: 4, title: Some("New words".into()), detail: None, eta: Some(String::new()) }
        );
        // Both are required: a wait without a reason or a next check is refused.
        for missing in [&["todo", "wait", "4", "--for", "Alice"][..], &["todo", "wait", "4", "--next", "2031-05-04"][..]] {
            assert!(parse("bot", &words(missing), || unreachable!()).unwrap_err().contains("--"));
        }
        assert_eq!(
            ask("bot", "todo fail todo-9 Timed out after 30m"),
            Ask::TodoFail {
                id: 9,
                reason: "Timed out after 30m".into(),
            }
        );
        assert_eq!(ask("bot", "todo list"), Ask::TodoList);
        for refused in [
            "todo",
            "todo add",
            "todo add --eta",
            "todo add --unknown title",
            "todo start",
            "todo start 0",
            "todo done abc",
            "todo fail 3",
            "todo wait",
            "todo wait 4 5 --for x --next 2031-05-04",
            "todo edit --title x",
            "todo edit 4 --title",
            "todo edit 4 --owner x",
            "todo list extra",
        ] {
            assert!(parsed("bot", refused).is_err(), "{refused}");
        }
        assert!(USAGE.contains("bot todo add") && USAGE.contains("bot todo list"));
    }

    #[test]
    fn says_what_went_wrong_in_its_own_words() {
        assert_eq!(worded(road::OFFLINE.into()), OFFLINE);
        assert_eq!(worded(crate::helpers::UNREGISTERED.into()), NOT_A_BOT);
        assert_eq!(
            worded("A refusal of the workspace.".into()),
            "A refusal of the workspace."
        );
    }

    #[test]
    fn tell_supports_wake_and_urgent_flags_and_payload_advisory_above_2500_chars() {
        let Ask::Send { options: plain, .. } = ask("bot", "tell B hello") else { panic!() };
        assert!(!plain.alert && !plain.informational);

        let Ask::Send { options: wake, .. } = ask("bot", "tell --wake B wakeup") else { panic!() };
        assert!(wake.alert && !wake.informational);

        let Ask::Send { options: urgent, .. } = ask("bot", "tell --urgent B urgent") else { panic!() };
        assert!(urgent.alert && !urgent.informational);

        assert!(parsed("bot", "tell --fyi --wake B x").is_err());
        assert!(parsed("bot", "tell --fyi --urgent B x").is_err());

        // <= 2,500 chars: no advisory.
        let at_limit = "a".repeat(LARGE_PAYLOAD_ADVISORY_CHARS);
        assert!(large_payload_advisory(&at_limit).is_none());
        // > 2,500 chars: concise advisory recommending file paths on tell/ask/handoff/reply.
        let over_limit = "a".repeat(LARGE_PAYLOAD_ADVISORY_CHARS + 1);
        for msg in [
            Ask::Send { options: Default::default(), kind: "tell".into(), to: "B".into(), text: over_limit.clone() },
            Ask::Send { options: Default::default(), kind: "ask".into(), to: "B".into(), text: over_limit.clone() },
            Ask::Send { options: Default::default(), kind: "handoff".into(), to: "B".into(), text: over_limit.clone() },
            Ask::Reply { id: 42, text: over_limit },
        ] {
            let hint = payload_advisory_for_ask(&msg).expect("expected payload advisory");
            assert!(hint.contains("file paths") && hint.contains("2500"), "{hint}");
        }
        assert!(payload_advisory_for_ask(&Ask::List).is_none());
    }

    #[test]
    fn mission_cli_parses_wake_and_report_value() {
        assert!(matches!(ask("bot", "mission status"), Ask::MissionStatus));
        assert!(matches!(ask("bot", "mission board"), Ask::MissionBoard));
        let Ask::MissionWake { bot, focus, cleanup, .. } = ask("bot", "mission wake NetROAS --focus Audit spend") else {
            panic!("expected MissionWake");
        };
        assert_eq!(bot, "NetROAS");
        assert_eq!(focus.as_deref(), Some("Audit spend"));
        assert!(!cleanup);

        let Ask::MissionWake { bot, focus, cleanup, .. } = ask("bot", "mission wake Growth") else {
            panic!("expected MissionWake without focus");
        };
        assert_eq!(bot, "Growth");
        assert_eq!(focus, None);
        assert!(!cleanup);

        let Ask::MissionWake { bot, focus, cleanup, .. } = ask("bot", "mission wake NetROAS --cleanup") else {
            panic!("expected MissionWake with --cleanup");
        };
        assert_eq!(bot, "NetROAS");
        assert_eq!(focus, None);
        assert!(cleanup);

        let Ask::MissionWake { bot, focus, cleanup, .. } =
            ask("bot", "mission wake NetROAS --focus Audit stale todos --cleanup")
        else {
            panic!("expected MissionWake with --focus and trailing --cleanup");
        };
        assert_eq!(bot, "NetROAS");
        assert_eq!(focus.as_deref(), Some("Audit stale todos"));
        assert!(cleanup);

        let Ask::MissionWake { bot, focus, cleanup, .. } =
            ask("bot", "mission wake NetROAS --cleanup --focus Clean queue")
        else {
            panic!("expected MissionWake with leading --cleanup and --focus");
        };
        assert_eq!(bot, "NetROAS");
        assert_eq!(focus.as_deref(), Some("Clean queue"));
        assert!(cleanup);

        let Ask::MissionWake { focus, cleanup, about, .. } =
            ask("bot", "mission wake Growth --focus Settle these --about msg:812,board:41 --cleanup --about note:7")
        else {
            panic!("expected MissionWake with --about");
        };
        assert_eq!((focus.as_deref(), cleanup), (Some("Settle these"), true));
        assert_eq!(about, ["msg:812", "board:41", "note:7"]);
        assert!(parsed("bot", "mission wake Growth --about").is_err());
        assert!(parsed("bot", "mission wake Growth --about --cleanup").is_err());

        let Ask::MissionReport { report_json } =
            ask("bot", r#"mission report --value no_op {"cycle":"abc","outcome":"no_progress","did":"Checked"}"#)
        else {
            panic!("expected MissionReport");
        };
        let parsed_report: serde_json::Value = serde_json::from_str(&report_json).unwrap();
        assert_eq!(parsed_report["value"], "no_op");
        assert!(parsed("bot", r#"mission report --value invalid {"cycle":"a","outcome":"progress","did":"x"}"#).is_err());
        assert!(parsed("bot", "mission wake").is_err());
        assert!(parsed("bot", "mission wake NetROAS --focus").is_err());
        assert!(parsed("bot", "mission wake NetROAS --focus --cleanup").is_err());

        let Ask::MissionRate { bot, value, reason } =
            ask("bot", "mission rate NetROAS no_op --reason Redundant re-check")
        else {
            panic!("expected MissionRate with --reason");
        };
        assert_eq!((bot.as_str(), value.as_str(), reason.as_deref()), ("NetROAS", "no_op", Some("Redundant re-check")));

        let Ask::MissionRate { bot, value, reason } = ask("bot", "mission rate Growth productive") else {
            panic!("expected MissionRate without reason");
        };
        assert_eq!((bot.as_str(), value.as_str(), reason.as_deref()), ("Growth", "productive", None));
        assert!(parsed("bot", "mission rate Growth bogus").is_err());
        assert!(parsed("bot", "mission rate Growth no_op --reason").is_err());
    }

    #[test]
    fn mission_set_cli_takes_the_direction_and_the_wake_settings_and_saves_them() {
        use crate::bots::{Settings, desk, missions, testing};
        use crate::bots::missions::{WakeMode, WakeSettings};

        let parts = |line: &str| match ask("bot", line) {
            Ask::MissionSet { objective, reason, bot, settings } => (objective, reason, bot, settings),
            other => panic!("{line}: {other:?}"),
        };
        assert_eq!(
            parts("mission set --objective Sell the app --reason Stars do not pay --bot Growth"),
            (Some("Sell the app".into()), "Stars do not pay".into(), Some("Growth".into()), WakeSettings::default())
        );
        assert_eq!(parts("mission set --clear --reason Done"), (Some(String::new()), "Done".into(), None, WakeSettings::default()));
        assert_eq!(
            parts("mission set --bot Growth --wake-mode self_timer --interval 1800 --wake-open-todos 3 --wake-stale-todos 0 --reason Launch week"),
            (
                None,
                "Launch week".into(),
                Some("Growth".into()),
                WakeSettings {
                    interval_seconds: Some(1_800),
                    wake_mode: Some(WakeMode::SelfTimer),
                    wake_open_todos: Some(3),
                    wake_stale_todos: Some(0),
                }
            )
        );
        for wrong in [
            "mission set",
            "mission set --reason Nothing to change",
            "mission set --objective Sell",
            "mission set --objective --reason Empty",
            "mission set --objective Sell --clear --reason Both",
            "mission set --clear now --reason Words",
            "mission set --interval soon --reason Word",
            "mission set --interval 900 1800 --reason Two",
            "mission set --interval 900 --interval 1800 --reason Twice",
            "mission set --wake-open-todos --reason Missing",
            "mission set --wake-mode sometimes --reason Unknown",
            "mission set --budget 5 --reason Money",
        ] {
            assert!(parsed("bot", wrong).is_err(), "{wrong}");
        }

        // A command of a build that did not know the settings is still read.
        let old = serde_json::json!({"op": "mission_set", "objective": "Sell", "reason": "Why", "bot": null});
        assert_eq!(
            serde_json::from_value::<Ask>(old.clone()).unwrap(),
            Ask::MissionSet { objective: Some("Sell".into()), reason: "Why".into(), bot: None, settings: WakeSettings::default() }
        );
        assert_eq!(serde_json::to_value(ask("bot", "mission set --objective Sell --reason Why")).unwrap(), old);

        // Through the workspace: a worker is refused, the main bot's change is saved.
        let (_scratch, history) = testing::journal(&["Jarvis", "Growth"]);
        let (jarvis, growth) = (testing::session(&history, "Jarvis", "t7"), testing::session(&history, "Growth", "t8"));
        let set = Settings::default();
        let run = |key: &str, line: &str| {
            testing::at(&history, 1_794_830_400_000, &set, |ctx| desk::perform_for_test(ctx, key, ask("bot", line)))
        };
        let mission = || missions::latest(&history.db().unwrap(), &testing::id_of("Growth"), 0).unwrap().unwrap();
        run(&jarvis, "mission set --bot Growth --objective Make the app known --reason First direction").unwrap();
        assert!(run(&growth, "mission set --interval 900 --reason Faster").unwrap_err().starts_with("Only the chief of staff"));
        assert_eq!((mission().interval_seconds, mission().wake_mode), (missions::DEFAULT_INTERVAL, WakeMode::MainDirected));
        run(&jarvis, "mission set --bot Growth --interval 1800 --wake-mode self_timer --reason Launch week").unwrap();
        assert_eq!((mission().interval_seconds, mission().wake_mode), (1_800, WakeMode::SelfTimer));
        run(&jarvis, "mission wake Growth --cleanup").unwrap();
        assert_eq!((mission().wake_open_todos, mission().wake_stale_todos), (Some(0), Some(0)));
        run(&jarvis, "mission set --bot Growth --wake-open-todos 3 --wake-stale-todos 2 --reason Closed before the wake").unwrap();
        assert_eq!((mission().wake_open_todos, mission().wake_stale_todos), (Some(3), Some(2)));
        assert_eq!(mission().objective, "Make the app known");
    }

    #[test]
    fn codex_effort_cli_round_trips_partial_updates_and_resets() {
        use crate::bots::{admin, testing, write};
        use serde_json::{Value, json};
        let (_dir, history) = testing::journal(&["Main", "Worker"]);
        let worker = testing::bot(&history, "Worker");
        let run = |line: &str| {
            let cmd = ask("bot", line);
            let wire = serde_json::to_value(&cmd).unwrap();
            let decoded = serde_json::from_value::<Ask>(wire).unwrap();
            assert_eq!(decoded, cmd);
            let result = write(&history, |ctx| match decoded {
                Ask::SettingsSet { bot, edit } => admin::settings_set(ctx, Some(&worker), &bot, edit, &[]),
                Ask::SettingsShow { bot } => admin::settings_show(ctx, Some(&worker), bot.as_deref(), &[]),
                _ => panic!(),
            }).unwrap().unwrap();
            serde_json::from_str::<Value>(&result).unwrap()["agent_settings"].clone()
        };
        run("settings set Worker --reasoning-effort=persistent --helper-reasoning-effort next-gen");
        let view = run("settings show");
        assert_eq!(view["reasoning_effort"], "persistent");
        assert_eq!(view["helper_reasoning_effort"], "next-gen");
        let view = run("settings set Worker --reasoning-effort inherit");
        assert_eq!(view.get("reasoning_effort"), Some(&json!(null)));
        assert_eq!(view["helper_reasoning_effort"], "next-gen");
        let view = run("settings set Worker --reasoning-effort none --helper-reasoning-effort default");
        assert_eq!(view["reasoning_effort"], "none");
        assert_eq!(view.get("helper_reasoning_effort"), Some(&json!(null)));
        for flags in ["--reasoning-effort=", "--helper-reasoning-effort hi=bad",
            "--reasoning-effort low --reasoning-effort high", "--reasoning-effort -c"]
        {
            assert!(parsed("bot", &format!("settings set Worker {flags}")).is_err());
        }
        assert!(serde_json::from_value::<admin::BotSettingsEdit>(json!({"typo":"high"})).is_err());
    }

    #[test]
    fn parses_bot_rights_and_bot_settings_cli_commands() {
        assert_eq!(ask("bot", "rights show"), Ask::RightsShow { bot: None });
        assert_eq!(ask("bot", "rights show Shop"), Ask::RightsShow { bot: Some("Shop".into()) });
        assert_eq!(
            ask("bot", "rights set gmail Shop read_draft --account work@example.com"),
            Ask::RightsSet {
                provider: "gmail".into(),
                bot: "Shop".into(),
                access: "read_draft".into(),
                account: Some("work@example.com".into()),
                allow_groups: None,
                repos: None,
            }
        );
        assert_eq!(
            ask("bot", "rights set whatsapp Shop read --account=all --allow-groups true"),
            Ask::RightsSet {
                provider: "whatsapp".into(),
                bot: "Shop".into(),
                access: "read".into(),
                account: Some("all".into()),
                allow_groups: Some(true),
                repos: None,
            }
        );
        assert_eq!(
            ask("bot", "rights set telegram Shop read_draft --account tg1 --allow-groups false"),
            Ask::RightsSet {
                provider: "telegram".into(),
                bot: "Shop".into(),
                access: "read_draft".into(),
                account: Some("tg1".into()),
                allow_groups: Some(false),
                repos: None,
            }
        );
        assert_eq!(
            ask("bot", "rights set line Shop read_draft --account ln1 --allow-groups false"),
            Ask::RightsSet {
                provider: "line".into(),
                bot: "Shop".into(),
                access: "read_draft".into(),
                account: Some("ln1".into()),
                allow_groups: Some(false),
                repos: None,
            }
        );
        assert_eq!(
            ask("bot", "rights set wechat Shop read_draft --account wc1 --allow-groups false"),
            Ask::RightsSet {
                provider: "wechat".into(),
                bot: "Shop".into(),
                access: "read_draft".into(),
                account: Some("wc1".into()),
                allow_groups: Some(false),
                repos: None,
            }
        );
        for (flags, names) in [
            ("--repos acme/api,acme/web", vec!["acme/api", "acme/web"]),
            ("--repos=all", vec!["*"]),
        ] {
            assert_eq!(
                ask("bot", &format!("rights set github Shop comment --account octo {flags}")),
                Ask::RightsSet {
                    provider: "github".into(),
                    bot: "Shop".into(),
                    access: "comment".into(),
                    account: Some("octo".into()),
                    allow_groups: None,
                    repos: Some(crate::github_integration::RepoChoice::new(
                        names.into_iter().map(str::to_owned).collect(),
                    )),
                }
            );
        }
        for flags in ["--repos", "--repos=", "--repos acme/api,", "--repos=all --repos=all"] {
            assert!(parsed("bot", &format!("rights set github Shop read {flags}")).is_err(), "{flags}");
        }
        assert!(parsed("bot", "rights set gmail Shop").is_err());
        assert!(parsed("bot", "rights set gmail Shop read --account").is_err());
        assert!(parsed("bot", "rights set gmail Shop read --bogus x").is_err());
        assert!(parsed("bot", "rights set whatsapp Shop read --allow-groups maybe").is_err());

        assert_eq!(ask("bot", "settings show"), Ask::SettingsShow { bot: None });
        assert_eq!(ask("bot", "settings show Shop"), Ask::SettingsShow { bot: Some("Shop".into()) });
        assert_eq!(
            ask(
                "bot",
                "settings set Shop --template swarmhub-codex --model custom-model --autonomy full --auto-mode true --review-every-tool false --document-read-only true --context-rotation-tokens 64000 --sleeping true --takes-messages false --may-message true --takes-initiative false --notifications true --fallback false"
            ),
            Ask::SettingsSet {
                bot: "Shop".into(),
                edit: super::super::admin::BotSettingsEdit {
                    effort: Default::default(),
                    template: Some("swarmhub-codex".into()),
                    model: Some("custom-model".into()),
                    instructions: None,
                    autonomy: Some("full".into()),
                    auto_mode: Some(true),
                    review_every_tool: Some(false),
                    document_read_only: Some(true),
                    context_rotation_tokens: Some(
                        crate::bot_agent_settings::ContextRotationValue::Tokens(64_000)
                    ),
                    sleeping: Some(true),
                    takes_messages: Some(false),
                    may_message: Some(true),
                    takes_initiative: Some(false),
                    notifications: Some(true),
                    fallback: Some(false),
                    ..Default::default()
                },
            }
        );
        assert_eq!(
            ask("bot", "settings set Shop --context-rotation-tokens=inherit"),
            Ask::SettingsSet {
                bot: "Shop".into(),
                edit: super::super::admin::BotSettingsEdit {
                    context_rotation_tokens: Some(
                        crate::bot_agent_settings::ContextRotationValue::Inherit
                    ),
                    ..Default::default()
                },
            }
        );
        assert_eq!(
            ask("bot", "settings set Shop --instructions=Be-concise"),
            Ask::SettingsSet {
                bot: "Shop".into(),
                edit: super::super::admin::BotSettingsEdit {
                    instructions: Some("Be-concise".into()),
                    ..Default::default()
                },
            }
        );
        let stdin_args: Vec<String> = ["settings", "set", "Shop", "--instructions", "-"]
            .into_iter()
            .map(String::from)
            .collect();
        let Command::Ask(stdin_ask) = parse("bot", &stdin_args, || Ok("Line 1\nLine 2".into())).unwrap() else {
            panic!("expected Ask");
        };
        assert_eq!(
            stdin_ask,
            Ask::SettingsSet {
                bot: "Shop".into(),
                edit: super::super::admin::BotSettingsEdit {
                    instructions: Some("Line 1\nLine 2".into()),
                    ..Default::default()
                },
            }
        );
        assert!(parsed("bot", "settings set Shop").is_err());
        assert_eq!(ask("bot", "renew Shop"), Ask::SessionRenew { bot: "Shop".into() });
        assert!(parsed("bot", "renew").is_err() && parsed("bot", "renew Shop now").is_err());
        assert!(parsed("bot", "settings set Shop --sleeping yes").is_err());
        assert!(parsed("bot", "settings set Shop --model a --model b").is_err());
        assert!(parsed("bot", "settings set Shop --unknown x").is_err());
        // Excluded settings must not be accepted as CLI flags.
        for forbidden in [
            "--main true",
            "--hard-brakes x",
            "--internal-spend-cap 10",
            "--transport codex_rpc",
            "--session-backend holder",
        ] {
            assert!(
                parsed("bot", &format!("settings set Shop {forbidden}")).is_err(),
                "expected `{forbidden}` to be rejected"
            );
        }
        // Models listing command + all new flags + resets to inherited values.
        assert_eq!(ask("bot", "settings models"), Ask::SettingsModels { template: None });
        assert_eq!(
            ask("bot", "settings models codex"),
            Ask::SettingsModels { template: Some("codex".into()) }
        );
        assert_eq!(
            ask(
                "bot",
                "settings set Shop --name NewShop --projects 1,2 --helper-template codex --helper-model gpt-5.4 --helper-review-template claude --helper-review-model haiku --command-reviewer sonnet --session-cap-cents 250"
            ),
            Ask::SettingsSet {
                bot: "Shop".into(),
                edit: super::super::admin::BotSettingsEdit {
                    name: Some("NewShop".into()),
                    projects: Some(vec![1, 2]),
                    helper_choice: Some(crate::bot_agent_settings::TierPatch::Set(
                        crate::helpers::policy::Tier {
                            template: "codex".into(),
                            model: "gpt-5.4".into(),
                        },
                    )),
                    helper_review_choice: Some(crate::bot_agent_settings::TierPatch::Set(
                        crate::helpers::policy::Tier {
                            template: "claude".into(),
                            model: "haiku".into(),
                        },
                    )),
                    command_reviewer: Some("sonnet".into()),
                    session_cap_cents: Some(crate::bot_agent_settings::SessionCapValue::Cents(250)),
                    ..Default::default()
                },
            }
        );
        assert_eq!(
            ask(
                "bot",
                "settings set Shop --template inherit --model inherit --projects none --helper-template inherit --helper-review-template inherit --command-reviewer inherit --reviewer-bot none --session-cap-cents none"
            ),
            Ask::SettingsSet {
                bot: "Shop".into(),
                edit: super::super::admin::BotSettingsEdit {
                    template: Some(String::new()),
                    model: Some(String::new()),
                    projects: Some(Vec::new()),
                    helper_choice: Some(crate::bot_agent_settings::TierPatch::Inherit),
                    helper_review_choice: Some(crate::bot_agent_settings::TierPatch::Inherit),
                    command_reviewer: Some("inherit".into()),
                    reviewer_bot_id: Some(None),
                    session_cap_cents: Some(crate::bot_agent_settings::SessionCapValue::Clear),
                    ..Default::default()
                },
            }
        );
        assert_eq!(
            ask("bot", "settings set Shop --helper-template codex"),
            Ask::SettingsSet {
                bot: "Shop".into(),
                edit: super::super::admin::BotSettingsEdit {
                    helper_choice: Some(crate::bot_agent_settings::TierPatch::Incomplete {
                        template: Some("codex".into()),
                        model: None,
                    }),
                    ..Default::default()
                },
            }
        );
    }

    #[test]
    fn reads_bot_inbox_commands() {
        assert_eq!(
            ask("bot", "inbox list"),
            Ask::InboxList {
                max_age_hours: None,
                bot: None,
            }
        );
        assert_eq!(
            ask("bot", "inbox list --max-age-hours 24 --bot Shop"),
            Ask::InboxList {
                max_age_hours: Some(24),
                bot: Some("Shop".into()),
            }
        );
        assert_eq!(
            ask(
                "bot",
                "inbox approve email_draft 12 --revision 2 --account ops@example.com --reason approved"
            ),
            Ask::InboxApprove {
                kind: "email_draft".into(),
                id: 12,
                revision: Some(2),
                account_id: Some("ops@example.com".into()),
                reason: Some("approved".into()),
            }
        );
        assert_eq!(
            ask("bot", "inbox dismiss bot_card 9 --reason stale"),
            Ask::InboxDismiss {
                kind: "bot_card".into(),
                id: 9,
                revision: None,
                reason: Some("stale".into()),
            }
        );
        for (line, reason) in [
            ("inbox escalate vault_request 7", None),
            ("inbox escalate vault_request 7 --reason unsure", Some("unsure".to_owned())),
            ("inbox escalate vault_request 7 --reason=unsure", Some("unsure".to_owned())),
        ] {
            assert_eq!(ask("bot", line), Ask::InboxEscalate { kind: "vault_request".into(), id: 7, reason });
        }
        assert!(parsed("bot", "inbox escalate vault_request").is_err());
        assert!(parsed("bot", "inbox escalate vault_request 0").is_err());
        assert!(parsed("bot", "inbox escalate vault_request 7 --revision 2").is_err());
        // Only Vault requests take the road with the signed session.
        assert!(vault_decision(&ask("bot", "inbox approve email_draft 12")).is_none());
        assert!(vault_decision(&ask("bot", "inbox list")).is_none());
        assert!(parsed("bot", "inbox list --max-age-hours nope").is_err());
        assert!(parsed("bot", "inbox approve email_draft 0").is_err());
        assert!(parsed("bot", "inbox dismiss").is_err());
    }

    #[test]
    fn reads_bot_steps_commands() {
        use crate::turn_steps::Change;
        let steps = |change| Ask::Steps { change: Box::new(change) };
        assert_eq!(ask("bot", "steps done 2 3"), steps(Change { done: vec![2, 3], ..Default::default() }));
        assert_eq!(ask("bot", "steps failed #2"), steps(Change { failed: vec![2], ..Default::default() }));
        assert_eq!(ask("bot", "steps current 4"), steps(Change { current: Some(4), ..Default::default() }));
        assert_eq!(
            ask("bot", "steps Plan one two three"),
            steps(Change {
                intro: Some("Plan".into()),
                steps: Some(vec!["one".into(), "two".into(), "three".into()]),
                ..Default::default()
            })
        );
        for wrong in ["steps", "steps done", "steps done 0", "steps current 1 2", "steps Plan"] {
            assert!(parsed("bot", wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn reads_bot_board_and_wait_commands() {
        assert_eq!(
            ask(
                "bot",
                "board post --channel email --sender Acme --summary Unrouted_invoice --urgency urgent --suggested Alpha,Beta"
            ),
            Ask::BoardPost {
                request: Box::new(super::super::board::PostRequest {
                    channel: "email".into(),
                    account: String::new(),
                    message_ref: String::new(),
                    thread_id: String::new(),
                    sender: "Acme".into(),
                    subject: String::new(),
                    summary: "Unrouted_invoice".into(),
                    link: String::new(),
                    urgency: "urgent".into(),
                    suggested_bots: vec!["Alpha".into(), "Beta".into()],
                    private: false,
                })
            }
        );
        assert_eq!(
            ask("bot", "board list --state open --channel email --limit 25"),
            Ask::BoardList {
                filter: super::super::board::ListFilter {
                    state: Some("open".into()),
                    channel: Some("email".into()),
                    bot: None,
                    limit: Some(25),
                    query: None,
                    reserved: false,
                }
            }
        );
        assert_eq!(ask("bot", "board claim #7"), Ask::BoardClaim { id: 7 });
        assert_eq!(
            ask("bot", "board release 7 --reason wrong bot"),
            Ask::BoardRelease { id: 7, reason: Some("wrong bot".into()) }
        );
        assert_eq!(
            ask("bot", "board close 7 --reason handled"),
            Ask::BoardClose { id: 7, reason: Some("handled".into()), outcome: None }
        );
        assert_eq!(
            ask("bot", "wait register --company Acme --order-or-thread ORD-9 --expires-days 7"),
            Ask::WaitRegister {
                request: Box::new(super::super::board::WaitRequest {
                    sender: String::new(),
                    company: "Acme".into(),
                    order_or_thread: "ORD-9".into(),
                    topic: String::new(),
                    expires_in_days: Some(7),
                })
            }
        );
        assert!(parsed("bot", "board claim 0").is_err());
        assert!(parsed("bot", "board post --channel email").is_err());
        assert!(parsed("bot", "wait register --expires-days nope").is_err());
    }
}
